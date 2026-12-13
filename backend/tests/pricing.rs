use sepia_gateway::{NewProvider, ProviderProtocol, Store, UpsertClientKey};

#[tokio::test]
async fn client_keys_reject_invalid_or_elapsed_expirations_when_created() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("expiry.db"))
        .await
        .unwrap();
    for expires_at in [
        Some("not-a-date".to_string()),
        Some("2000-01-01T00:00:00.000Z".to_string()),
    ] {
        assert!(
            store
                .create_client_key(UpsertClientKey {
                    name: "expired".into(),
                    models: vec!["*".into()],
                    token_limit: 0,
                    max_amount_micros: 0,
                    rpm: 0,
                    tpm: 0,
                    expires_at,
                    secret: None,
                })
                .await
                .is_err()
        );
    }
    assert!(store.client_keys().await.unwrap().is_empty());
}

#[tokio::test]
async fn amount_budget_reserves_and_charges_actual_model_usage() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("money.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "priced".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["priced-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "priced-model", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "budget".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 5,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let reservation = store
        .reserve_quota(key.id, "priced-model", 2)
        .await
        .unwrap();
    assert!(
        store
            .reserve_quota(key.id, "priced-model", 2)
            .await
            .is_err()
    );
    store.settle_quota_amount(&reservation, 1, 3).await.unwrap();
    assert_eq!(store.amount_used(key.id).await.unwrap(), 3);
    let unpriced = store
        .create_client_key(UpsertClientKey {
            name: "unpriced".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 1,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    assert!(
        store
            .reserve_quota(unpriced.id, "missing-model", 1)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn model_cost_bills_cached_tokens_at_the_cache_read_price() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("cache-cost.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "cached".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["cached-model".into(), "plain-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    // $1/M input, $2/M output, $0.10/M cache read.
    store
        .set_model_price(
            provider.id,
            "cached-model",
            1_000_000,
            2_000_000,
            100_000,
            0,
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "plain-model", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    // Issue #6 acceptance: 10,000 input incl. 8,000 cached, 0 output →
    // 2,000×$1/M + 8,000×$0.10/M = $0.0028 = 2,800 micros.
    assert_eq!(
        store
            .model_cost("cached-model", 10_000, 0, 8_000, 0, true)
            .await
            .unwrap(),
        2_800
    );
    // Output bills normally on top: +500×$2/M = 1,000 micros.
    assert_eq!(
        store
            .model_cost("cached-model", 10_000, 500, 8_000, 0, true)
            .await
            .unwrap(),
        3_800
    );
    // Anthropic-style split usage: input excludes cache reads, so the
    // 2,000 uncached tokens bill at the normal price without subtraction.
    assert_eq!(
        store
            .model_cost("cached-model", 2_000, 0, 8_000, 0, false)
            .await
            .unwrap(),
        2_800
    );
    // No cache price configured → cached tokens fall back to input price.
    assert_eq!(
        store
            .model_cost("plain-model", 10_000, 0, 8_000, 0, true)
            .await
            .unwrap(),
        10_000
    );
    // No cached tokens → unchanged normal billing.
    assert_eq!(
        store
            .model_cost("cached-model", 10_000, 500, 0, 0, true)
            .await
            .unwrap(),
        11_000
    );
    // Cached count above total input clamps instead of going negative.
    assert_eq!(
        store
            .model_cost("cached-model", 1_000, 0, 5_000, 0, true)
            .await
            .unwrap(),
        500
    );
    // Negative cache prices are rejected at save time.
    assert!(
        store
            .set_model_price(provider.id, "cached-model", 1_000_000, 2_000_000, -1, 0)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cache_only_channel_prices_never_bill_uncached_or_output_tokens() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("cache-only.db"))
        .await
        .unwrap();
    store
        .create_provider(
            NewProvider {
                name: "cache-only".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["ghost-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    // Metadata sync fills unset cache prices independently of the dual-price
    // gate: a context-only LiteLLM row can leave input=0/output=0/cache>0.
    store
        .replace_model_metadata(
            "test",
            &[(
                "ghost-model".to_string(),
                sepia_gateway::metadata::ModelMeta {
                    source_id: "ghost-model".into(),
                    base_model: "ghost-model".into(),
                    display_name: String::new(),
                    description: String::new(),
                    context_length: 32_000,
                    input_modalities: vec!["text".into()],
                    output_modalities: vec!["text".into()],
                    capabilities: vec![],
                    input_price_nanos: None,
                    output_price_nanos: None,
                    cache_read_price_nanos: Some(100),
                    cache_write_price_nanos: None,
                },
            )],
        )
        .await
        .unwrap();
    // The catalog keeps showing the channel as unpriced…
    assert!(
        store
            .model_prices()
            .await
            .unwrap()
            .iter()
            .all(|(_, model, _, _, _, _)| model != "ghost-model")
    );
    // …and billing must not pick the cache-only row to bill uncached/output
    // tokens at zero.
    assert_eq!(
        store
            .model_cost("ghost-model", 10_000, 500, 8_000, 0, true)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn channel_price_autofill_never_bills_free_variants_at_paid_prices() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("free-autofill.db"))
        .await
        .unwrap();
    store
        .create_provider(
            NewProvider {
                name: "dual".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["gpt-x".into(), "gpt-x:free".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    // The catalog only carries the paid entry; the free channel must stay
    // unset instead of inheriting the paid base model's prices.
    store
        .replace_model_metadata(
            "test",
            &[(
                "gpt-x".to_string(),
                sepia_gateway::metadata::ModelMeta {
                    source_id: "gpt-x".into(),
                    base_model: "gpt-x".into(),
                    display_name: String::new(),
                    description: String::new(),
                    context_length: 128_000,
                    input_modalities: vec!["text".into()],
                    output_modalities: vec!["text".into()],
                    capabilities: vec![],
                    input_price_nanos: Some(1_000),
                    output_price_nanos: Some(2_000),
                    cache_read_price_nanos: Some(100),
                    cache_write_price_nanos: None,
                },
            )],
        )
        .await
        .unwrap();
    let prices = store.model_prices().await.unwrap();
    let paid = prices
        .iter()
        .find(|(_, model, ..)| model == "gpt-x")
        .unwrap();
    assert_eq!(paid.2, 1_000_000);
    assert_eq!(paid.3, 2_000_000);
    assert!(prices.iter().all(|(_, model, ..)| model != "gpt-x:free"));
    assert_eq!(
        store
            .model_cost("gpt-x:free", 10_000, 500, 0, 0, true)
            .await
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn cache_write_tokens_bill_at_the_cache_write_price() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("cache-write-cost.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "write-priced".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: "http://localhost/v1".into(),
                models: vec!["write-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    // $1/M input, $2/M output, $0.10/M cache read, $1.25/M cache write.
    store
        .set_model_price(
            provider.id,
            "write-model",
            1_000_000,
            2_000_000,
            100_000,
            1_250_000,
        )
        .await
        .unwrap();
    // Anthropic split usage: 2,000 uncached input + 8,000 cache reads +
    // 4,000 cache writes + 500 output →
    // 2,000×$1/M + 8,000×$0.10/M + 4,000×$1.25/M + 500×$2/M = 8,800 micros.
    assert_eq!(
        store
            .model_cost("write-model", 2_000, 500, 8_000, 4_000, false)
            .await
            .unwrap(),
        8_800
    );
    // Inclusive protocols subtract cache writes from the input total too.
    assert_eq!(
        store
            .model_cost("write-model", 14_000, 500, 8_000, 4_000, true)
            .await
            .unwrap(),
        8_800
    );
    // Unset cache-write price falls back to the normal input price.
    store
        .set_model_price(provider.id, "write-model", 1_000_000, 2_000_000, 100_000, 0)
        .await
        .unwrap();
    assert_eq!(
        store
            .model_cost("write-model", 2_000, 0, 0, 4_000, false)
            .await
            .unwrap(),
        6_000
    );
    // Negative cache-write prices are rejected at save time.
    assert!(
        store
            .set_model_price(provider.id, "write-model", 1_000_000, 2_000_000, 0, -1)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn sync_prices_each_raw_channel_and_resolves_normalized_names_without_crossing_tiers() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("normalized.db"))
        .await
        .unwrap();
    store
        .set_setting(
            "model_normalize_explicit_mappings",
            &serde_json::json!([{"variant": "alias-2.5", "canonical": "model-x"}]),
        )
        .await
        .unwrap();
    let keys = sepia_gateway::KeyStore::testing();
    let provider = |name: &str, models: &[&str]| NewProvider {
        name: name.into(),
        protocol: ProviderProtocol::OpenAI,
        endpoint: format!("http://{name}.example/v1"),
        models: models.iter().map(|model| model.to_string()).collect(),
        plugin_id: None,
        mode: "single".into(),
        rewrite: Default::default(),
    };
    let a = store
        .create_provider(provider("a", &["model-x"]), "a-key", &[], &keys)
        .await
        .unwrap();
    store
        .set_model_price(a.id, "model-x", 7_000_000, 9_000_000, 400_000, 800_000)
        .await
        .unwrap();
    let b = store
        .create_provider(
            provider(
                "b",
                &[
                    "model-x",
                    "dmxapi-model-x-cc",
                    "vendor/[渠道]alias-2-5-vip",
                    "dmxapi-model-x-20251201",
                    "model-x:free",
                    "model-x-free-cc",
                    "model-x(free)",
                    "model-x:batch",
                    "model-x-50off",
                    "model-x-mini",
                ],
            ),
            "b-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let c = store
        .create_provider(provider("c", &["model-x"]), "c-key", &[], &keys)
        .await
        .unwrap();
    let references = sepia_gateway::metadata::parse_models_dev(&serde_json::json!({
        "vendor": {"models": {
            "model-x": {"id":"model-x", "cost":{"input":1.25,"output":5,"cache_read":0.125,"cache_write":1.5}},
            "dated": {"id":"model-x-20251201", "cost":{"input":3,"output":6}}
        }}
    }));
    let filled = store
        .replace_model_metadata("test", &references)
        .await
        .unwrap();
    let rows = store.channel_price_rows().await.unwrap();
    let prices = |id, name: &str| {
        let row = rows
            .iter()
            .find(|row| row.0 == id && row.1 == name)
            .unwrap();
        (row.2, row.3, row.4, row.5)
    };
    assert_eq!(
        prices(a.id, "model-x"),
        (7_000_000, 9_000_000, 400_000, 800_000)
    );
    for name in ["model-x", "dmxapi-model-x-cc", "vendor/[渠道]alias-2-5-vip"] {
        assert_eq!(
            prices(b.id, name),
            (1_250_000, 5_000_000, 125_000, 1_500_000),
            "{name}"
        );
    }
    assert_eq!(
        prices(b.id, "dmxapi-model-x-20251201"),
        (3_000_000, 6_000_000, 0, 0)
    );
    for name in [
        "model-x:free",
        "model-x-free-cc",
        "model-x(free)",
        "model-x:batch",
        "model-x-50off",
        "model-x-mini",
    ] {
        assert_eq!(prices(b.id, name), (0, 0, 0, 0), "{name}");
    }
    assert_eq!(prices(c.id, "model-x"), prices(b.id, "model-x"));
    assert_eq!(filled, 5);
    assert_eq!(
        store
            .replace_model_metadata("test", &references)
            .await
            .unwrap(),
        0
    );
    let late = store
        .create_provider(provider("late", &["alias-2.5"]), "late-key", &[], &keys)
        .await
        .unwrap();
    store
        .patch_provider(
            late.id,
            sepia_gateway::updates::ProviderPatch {
                models: Some(&["alias-2.5".into(), "[官B]model-x-cc".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let priced = store.model_prices().await.unwrap();
    assert_eq!(
        priced
            .iter()
            .filter(|row| row.0 == late.id && row.2 == 1_250_000)
            .count(),
        2
    );
}

#[tokio::test]
async fn provider_save_backfills_reference_prices_without_waiting_for_a_sync() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("save-backfill.db"))
        .await
        .unwrap();
    let keys = sepia_gateway::KeyStore::testing();
    let reference = |id: &str| {
        (
            id.to_string(),
            sepia_gateway::metadata::ModelMeta {
                source_id: id.into(),
                base_model: id.into(),
                display_name: String::new(),
                description: String::new(),
                context_length: 128_000,
                input_modalities: vec!["text".into()],
                output_modalities: vec!["text".into()],
                capabilities: vec![],
                input_price_nanos: Some(1_000),
                output_price_nanos: Some(3_000),
                cache_read_price_nanos: Some(30),
                cache_write_price_nanos: Some(1_250),
            },
        )
    };
    // The catalog was synced before the provider existed.
    store
        .replace_model_metadata("test", &[reference("ergo-1.0"), reference("gpt-x")])
        .await
        .unwrap();
    // Creating the provider after the sync must backfill from the stored
    // catalog immediately — no second sync required.
    let provider = store
        .create_provider(
            NewProvider {
                name: "late".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["ergo-1.0".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let prices = store.model_prices().await.unwrap();
    let row = prices
        .iter()
        .find(|(_, model, ..)| model == "ergo-1.0")
        .unwrap();
    assert_eq!(
        (row.2, row.3, row.4, row.5),
        (1_000_000, 3_000_000, 30_000, 1_250_000)
    );
    // A configured price survives a later provider save — including cache
    // columns the operator explicitly cleared to 0; only a NEWLY added model
    // in the same save takes the reference prices.
    store
        .set_model_price(provider.id, "ergo-1.0", 5_000_000, 9_000_000, 0, 0)
        .await
        .unwrap();
    store
        .patch_provider(
            provider.id,
            sepia_gateway::updates::ProviderPatch {
                models: Some(&["ergo-1.0".to_string(), "gpt-x".to_string()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let prices = store.model_prices().await.unwrap();
    let ergo = prices
        .iter()
        .find(|(_, model, ..)| model == "ergo-1.0")
        .unwrap();
    assert_eq!((ergo.2, ergo.3), (5_000_000, 9_000_000));
    // The explicit set cleared the cache columns; the save must NOT re-fill
    // them on an existing channel.
    assert_eq!((ergo.4, ergo.5), (0, 0));
    let gpt = prices
        .iter()
        .find(|(_, model, ..)| model == "gpt-x")
        .unwrap();
    assert_eq!(
        (gpt.2, gpt.3, gpt.4, gpt.5),
        (1_000_000, 3_000_000, 30_000, 1_250_000)
    );
}

#[tokio::test]
async fn embedding_reference_prices_fill_input_only_and_stay_out_of_billing() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("embed-fill.db"))
        .await
        .unwrap();
    // LiteLLM-shaped embedding reference: input price only, no output price.
    let embed = (
        "text-embedding-3-small".to_string(),
        sepia_gateway::metadata::ModelMeta {
            source_id: "text-embedding-3-small".into(),
            base_model: "text-embedding-3-small".into(),
            display_name: String::new(),
            description: String::new(),
            context_length: 8_191,
            input_modalities: vec!["text".into()],
            output_modalities: vec!["text".into()],
            capabilities: vec![],
            input_price_nanos: Some(20),
            output_price_nanos: None,
            cache_read_price_nanos: None,
            cache_write_price_nanos: None,
        },
    );
    let filled = store
        .replace_model_metadata("test", std::slice::from_ref(&embed))
        .await
        .unwrap();
    assert_eq!(filled, 0);
    let provider = store
        .create_provider(
            NewProvider {
                name: "embed".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["text-embedding-3-small".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &sepia_gateway::KeyStore::testing(),
        )
        .await
        .unwrap();
    // The save backfills the input price alone; output stays 0.
    let rows = store.channel_price_rows().await.unwrap();
    let row = rows
        .iter()
        .find(|(pid, model, ..)| *pid == provider.id && model == "text-embedding-3-small")
        .unwrap();
    assert_eq!((row.2, row.3), (20_000, 0));
    // A later sync keeps the fill idempotent and does not invent an output price.
    let filled = store
        .replace_model_metadata("test", std::slice::from_ref(&embed))
        .await
        .unwrap();
    assert_eq!(filled, 0);
    let rows = store.channel_price_rows().await.unwrap();
    let row = rows
        .iter()
        .find(|(pid, model, ..)| *pid == provider.id && model == "text-embedding-3-small")
        .unwrap();
    assert_eq!((row.2, row.3), (20_000, 0));
    // Billing and the priced-channel gate stay dual-price: an input-only
    // display fill never bills tokens at a zero output price.
    assert!(
        store
            .model_prices()
            .await
            .unwrap()
            .iter()
            .all(|(_, model, ..)| model != "text-embedding-3-small")
    );
    assert_eq!(
        store
            .model_cost("text-embedding-3-small", 10_000, 0, 0, 0, true)
            .await
            .unwrap(),
        0
    );
}
