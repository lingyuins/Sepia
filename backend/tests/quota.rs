use sepia_gateway::{KeyStore, ProviderProtocol, Store, UpsertClientKey};

#[tokio::test]
async fn quota_reservation_is_atomic_and_settles_usage() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("quota.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "limited".into(),
            models: vec!["allowed-*".into()],
            token_limit: 10,
            max_amount_micros: 0,
            rpm: 1,
            tpm: 10,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    assert!(
        store
            .authorize_model(key.id, "allowed-model")
            .await
            .unwrap()
    );
    assert!(
        !store
            .authorize_model(key.id, "forbidden-model")
            .await
            .unwrap()
    );
    let reservation = store
        .reserve_quota(key.id, "allowed-model", 10)
        .await
        .unwrap();
    assert!(
        store
            .reserve_quota(key.id, "allowed-model", 1)
            .await
            .is_err()
    );
    store.settle_quota(&reservation, 8).await.unwrap();
    assert!(
        store
            .reserve_quota(key.id, "allowed-model", 2)
            .await
            .is_err()
    );
    let token_key = store
        .create_client_key(UpsertClientKey {
            name: "tokens".into(),
            models: vec!["*".into()],
            token_limit: 10,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let reservation = store
        .reserve_quota(token_key.id, "allowed-model", 10)
        .await
        .unwrap();
    store.settle_quota(&reservation, 8).await.unwrap();
    assert!(
        store
            .reserve_quota(token_key.id, "allowed-model", 2)
            .await
            .is_ok()
    );
    let key_store = KeyStore::testing();
    assert!(
        key_store
            .decrypt(
                &key_store.encrypt("secret").unwrap().0,
                &key_store.encrypt("secret").unwrap().1
            )
            .is_err()
    );
}

#[tokio::test]
async fn missing_reservation_reports_false_instead_of_erroring() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("missing-reservation.db"))
        .await
        .unwrap();
    assert!(!store.settle_quota("gone", 0).await.unwrap());
    assert!(!store.settle_quota_amount("gone", 5, 7).await.unwrap());
}

#[tokio::test]
async fn guard_settles_real_outcome_after_key_delete_but_fails_lost_reservations() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("guard-delete.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "doomed".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let events = sepia_gateway::events::Events::new();
    // Deleting the key clears its open reservation and detaches the request.
    let request_id = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "gpt-x")
        .await
        .unwrap();
    let reservation = store.reserve_quota(key.id, "gpt-x", 100).await.unwrap();
    assert!(store.delete_client_key(key.id).await.unwrap());
    let guard = sepia_gateway::lifecycle::RequestGuard::new(
        store.clone(),
        request_id.clone(),
        reservation,
        events.clone(),
    );
    // The upstream already succeeded: keep the real outcome, tokens and cost.
    guard
        .complete("success", 100, 20, Some(2_800))
        .await
        .unwrap();
    let record = store.requests().await.unwrap().remove(0);
    assert_eq!(record.status, "success");
    assert_eq!(record.input_tokens, 100);
    assert_eq!(record.output_tokens, 20);
    assert_eq!(record.cost_micros, 2_800);
    assert!(record.key.is_none());
    // A key that still exists must never silently skip quota settlement.
    let live_key = store
        .create_client_key(UpsertClientKey {
            name: "live".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let request_id = store
        .begin_request(live_key.id, ProviderProtocol::OpenAI, "gpt-x")
        .await
        .unwrap();
    let guard = sepia_gateway::lifecycle::RequestGuard::new(
        store.clone(),
        request_id,
        "lost-reservation".into(),
        events,
    );
    assert_eq!(
        guard
            .complete("success", 100, 20, Some(2_800))
            .await
            .unwrap_err(),
        "reservation not found"
    );
    assert_eq!(store.requests().await.unwrap().remove(0).status, "pending");
}

#[tokio::test]
async fn amount_quota_reservation_requires_the_dual_price_gate() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("amount-gate.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "budget".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 1_000_000,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "embed".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["embed-m".into(), "priced-m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    // Input-only reference fill (embedding display price): NOT a priced
    // channel under the dual-price gate, so an amount-limited key must be
    // rejected exactly like a fully unpriced model — never admitted and then
    // settled at zero cost forever.
    let pool = sqlx::sqlite::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("amount-gate.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE provider_models SET input_price_micros = 20000 WHERE provider_id = ? AND model = 'embed-m'")
        .bind(provider.id)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        store
            .reserve_quota(key.id, "embed-m", 1024)
            .await
            .unwrap_err(),
        "amount quota requires model pricing"
    );
    assert_eq!(
        store
            .reserve_quota(key.id, "unpriced-m", 1024)
            .await
            .unwrap_err(),
        "amount quota requires model pricing"
    );
    // A fully priced channel still reserves normally.
    store
        .set_model_price(provider.id, "priced-m", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    let reservation = store.reserve_quota(key.id, "priced-m", 1024).await.unwrap();
    store.settle_quota(&reservation, 1024).await.unwrap();
}

#[tokio::test]
async fn sub_micro_priced_reservations_round_up_instead_of_appearing_unpriced() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("small-price.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "low-price".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["small".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "small", 100_000, 200_000, 0, 0)
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "one-micro".into(),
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
    let reservation = store.reserve_quota(key.id, "small", 1).await.unwrap();
    assert_eq!(store.amount_used(key.id).await.unwrap(), 1);
    assert_eq!(
        store.reserve_quota(key.id, "small", 1).await.unwrap_err(),
        "amount quota exceeded"
    );
    let cost = store.model_cost("small", 1, 0, 0, 0, true).await.unwrap();
    assert_eq!(cost, 0);
    store
        .settle_quota_amount(&reservation, 1, cost)
        .await
        .unwrap();
    assert_eq!(store.amount_used(key.id).await.unwrap(), 0);
    assert!(store.reserve_quota(key.id, "small", 1).await.is_ok());
}

#[tokio::test]
async fn startup_recovery_refunds_orphaned_reservations_but_keeps_settled_usage() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("recover-quota.db");
    let store = Store::connect(&path).await.unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "priced".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "m", 1_000_000, 1_000_000, 0, 0)
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "recover".into(),
            models: vec!["*".into()],
            token_limit: 5,
            max_amount_micros: 5,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let settled = store.reserve_quota(key.id, "m", 2).await.unwrap();
    store.settle_quota_amount(&settled, 2, 2).await.unwrap();
    // A crash may happen between committing a reservation and attaching a
    // guard, so recovery cannot rely on an associated in-flight request row.
    let orphan = store.reserve_quota(key.id, "m", 3).await.unwrap();
    assert!(store.reserve_quota(key.id, "m", 1).await.is_err());
    let restarted = Store::connect(&path).await.unwrap();
    assert_eq!(restarted.recover_orphaned_requests().await.unwrap(), 0);
    assert_eq!(restarted.amount_used(key.id).await.unwrap(), 2);
    assert!(!restarted.settle_quota(&orphan, 0).await.unwrap());
    assert_eq!(restarted.recover_orphaned_requests().await.unwrap(), 0);
    let fresh = restarted.reserve_quota(key.id, "m", 3).await.unwrap();
    restarted.settle_quota_amount(&fresh, 3, 3).await.unwrap();
    assert_eq!(restarted.amount_used(key.id).await.unwrap(), 5);
    assert!(restarted.reserve_quota(key.id, "m", 1).await.is_err());
}

#[tokio::test]
async fn per_model_quotas_track_separate_request_and_token_buckets() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-quota.db"))
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "model-quota".into(),
            models: vec!["*".into()],
            token_limit: 200,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    store
        .set_client_policy(
            key.id,
            &sepia_gateway::policy::ClientPolicy {
                model_quotas: [
                    (
                        "a".into(),
                        sepia_gateway::policy::ModelQuota { rpm: 1, tpm: 100 },
                    ),
                    (
                        "b".into(),
                        sepia_gateway::policy::ModelQuota { rpm: 2, tpm: 100 },
                    ),
                ]
                .into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let a = store.reserve_quota(key.id, "a", 100).await.unwrap();
    store.settle_quota(&a, 90).await.unwrap();
    let b = store.reserve_quota(key.id, "b", 100).await.unwrap();
    assert!(store.reserve_quota(key.id, "a", 1).await.is_err());
    assert!(store.reserve_quota(key.id, "b", 1).await.is_err());
    store.settle_quota(&b, 50).await.unwrap();
    let b2 = store.reserve_quota(key.id, "b", 50).await.unwrap();
    store.settle_quota(&b2, 50).await.unwrap();
    assert!(store.reserve_quota(key.id, "b", 0).await.is_err());
    // Model buckets must not double-count the key's all-time token total.
    let other = store.reserve_quota(key.id, "other", 10).await.unwrap();
    store.settle_quota(&other, 10).await.unwrap();
    assert!(store.reserve_quota(key.id, "other", 1).await.is_err());
}

async fn quota_test_server(
    router: axum::Router,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (address, task)
}

struct QuotaGateway {
    _directory: tempfile::TempDir,
    store: Store,
    state: sepia_gateway::server::AppState,
    provider_id: i64,
    address: std::net::SocketAddr,
    hits: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    fail_a: std::sync::Arc<std::sync::atomic::AtomicBool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Drop for QuotaGateway {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

async fn quota_gateway() -> QuotaGateway {
    use axum::response::IntoResponse;
    let hits = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let fail_a = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handler_fail_a = fail_a.clone();
    let handler_hits = hits.clone();
    let upstream = axum::Router::new().fallback(axum::routing::any(
        move |axum::Json(body): axum::Json<serde_json::Value>| {
            let hits = handler_hits.clone();
            let fail_a = handler_fail_a.clone();
            async move {
                let model = body["model"].as_str().unwrap().to_string();
                hits.lock().unwrap().push(model.clone());
                if model == "candidate-a" && fail_a.load(std::sync::atomic::Ordering::SeqCst) {
                    return axum::http::StatusCode::NOT_FOUND.into_response();
                }
                axum::Json(serde_json::json!({
                    "id":"quota-response", "object":"chat.completion", "model":model,
                    "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
                })).into_response()
            }
        },
    ));
    let (upstream, upstream_task) = quota_test_server(upstream).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("http-quota.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "quota-upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["candidate-a".into(), "candidate-b".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "candidate-a", 1_000_000, 4_000_000, 0, 0)
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "candidate-b", 1_000_000, 1_000_000, 0, 0)
        .await
        .unwrap();
    store
        .create_route(sepia_gateway::NewRoute {
            slug: "smart".into(),
            name: "smart".into(),
            description: String::new(),
            patterns: vec!["*".into()],
            provider_id: provider.id,
            model: "candidate-a".into(),
            is_default: true,
            list_members: false,
            candidates: vec![(provider.id, "candidate-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let state = sepia_gateway::server::AppState::for_testing(store.clone()).await;
    let (address, gateway_task) =
        quota_test_server(sepia_gateway::server::app(state.clone())).await;
    QuotaGateway {
        _directory: directory,
        store,
        state,
        provider_id: provider.id,
        address,
        hits,
        fail_a,
        tasks: vec![upstream_task, gateway_task],
    }
}

fn quota_key(name: &str) -> UpsertClientKey {
    UpsertClientKey {
        name: name.into(),
        models: vec!["*".into()],
        token_limit: 0,
        max_amount_micros: 0,
        rpm: 0,
        tpm: 0,
        expires_at: None,
        secret: None,
    }
}

#[tokio::test]
async fn http_admission_counts_known_input_before_sending_chat_and_auxiliary() {
    let gateway = quota_gateway().await;
    let http = reqwest::Client::new();
    for (name, token_limit, tpm, amount, path, body) in [
        (
            "tokens",
            10,
            0,
            0,
            "/v1/chat/completions",
            serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"x".repeat(40_000)}]}),
        ),
        (
            "tpm",
            0,
            10,
            0,
            "/v1/chat/completions",
            serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"x".repeat(40_000)}]}),
        ),
        (
            "amount",
            0,
            0,
            200,
            "/v1/chat/completions",
            serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"x".repeat(40_000)}]}),
        ),
        (
            "aux-input",
            0,
            2_000,
            0,
            "/v1/embeddings",
            serde_json::json!({"model":"smart","input":"x".repeat(40_000)}),
        ),
        (
            "default-output",
            0,
            1_024,
            0,
            "/v1/chat/completions",
            serde_json::json!({"model":"smart","messages":[{"role":"user","content":"abcd"}]}),
        ),
    ] {
        let key = gateway
            .store
            .create_client_key(UpsertClientKey {
                token_limit,
                tpm,
                max_amount_micros: amount,
                ..quota_key(name)
            })
            .await
            .unwrap();
        let response = http
            .post(format!("http://{}{path}", gateway.address))
            .bearer_auth(&key.plaintext)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            "{name}"
        );
    }
    assert!(gateway.hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn split_estimates_price_input_and_output_separately_and_reject_overflow() {
    let gateway = quota_gateway().await;
    let key = gateway
        .store
        .create_client_key(UpsertClientKey {
            token_limit: 1_001,
            max_amount_micros: 1_004,
            ..quota_key("split")
        })
        .await
        .unwrap();
    let reservation = gateway
        .store
        .reserve_quota_estimate(key.id, "candidate-a", 1_000, 1)
        .await
        .unwrap();
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 1_004);
    assert!(
        gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-a", 1, 0)
            .await
            .is_err()
    );
    gateway
        .store
        .settle_quota_amount(&reservation, 0, 0)
        .await
        .unwrap();
    assert_eq!(
        gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-a", 1, 1_000)
            .await
            .unwrap_err(),
        "amount quota exceeded"
    );
    assert!(
        gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-a", i64::MAX, 1)
            .await
            .is_err()
    );
    assert!(
        gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-a", -1, 1)
            .await
            .is_err()
    );
    assert!(
        gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-a", 1, -1)
            .await
            .is_err()
    );
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 0);
    let response = reqwest::Client::new().post(format!("http://{}/v1/chat/completions", gateway.address))
        .bearer_auth(&key.plaintext)
        .json(&serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"x".repeat(4_000)}]}))
        .send().await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
}

impl QuotaGateway {
    async fn candidates(&self, models: &[&str], strategy: &str) {
        let route = self.store.routes().await.unwrap().remove(0);
        let candidates: Vec<_> = models
            .iter()
            .map(|model| (self.provider_id, (*model).to_string()))
            .collect();
        self.store
            .update_route(
                route.id,
                sepia_gateway::updates::RouteUpdate {
                    slug: "smart",
                    name: "smart",
                    description: "",
                    patterns: &["*".into()],
                    is_default: true,
                    list_members: false,
                    enabled: true,
                    candidates: &candidates,
                    strategy: Some(strategy),
                    weights: Some(&[]),
                    rewrite: &Default::default(),
                },
            )
            .await
            .unwrap();
        self.state.snapshots.refresh(&self.store).await.unwrap();
    }
}

#[tokio::test]
async fn routed_model_quota_follows_strategy_and_falls_back_without_double_global_rpm() {
    let gateway = quota_gateway().await;
    gateway
        .candidates(&["candidate-a", "candidate-b"], "cost-optimized")
        .await;
    let http = reqwest::Client::new();
    for (path, body) in [
        (
            "/v1/chat/completions",
            serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"abcd"}]}),
        ),
        (
            "/v1/embeddings",
            serde_json::json!({"model":"smart","input":"abcd"}),
        ),
    ] {
        gateway.hits.lock().unwrap().clear();
        let key = gateway
            .store
            .create_client_key(UpsertClientKey {
                rpm: 2,
                ..quota_key(path)
            })
            .await
            .unwrap();
        gateway
            .store
            .set_client_policy(
                key.id,
                &sepia_gateway::policy::ClientPolicy {
                    model_quotas: [(
                        "candidate-b".into(),
                        sepia_gateway::policy::ModelQuota { rpm: 1, tpm: 0 },
                    )]
                    .into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        for expected in [
            reqwest::StatusCode::OK,
            reqwest::StatusCode::OK,
            reqwest::StatusCode::TOO_MANY_REQUESTS,
        ] {
            let response = http
                .post(format!("http://{}{path}", gateway.address))
                .bearer_auth(&key.plaintext)
                .json(&body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), expected, "{path}");
        }
        let mut served: Vec<_> = gateway
            .store
            .requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|record| record.key.as_deref() == Some(path) && record.status == "success")
            .map(|record| record.model)
            .collect();
        served.sort();
        assert_eq!(served, ["candidate-a", "candidate-b"], "{path}");
    }
}

#[tokio::test]
async fn unpriced_first_candidate_does_not_block_priced_fallback_or_consume_its_model_bucket() {
    let gateway = quota_gateway().await;
    let pool = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        gateway._directory.path().join("http-quota.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE provider_models SET input_price_micros = 0, output_price_micros = 0 WHERE provider_id = ? AND model = 'candidate-a'")
        .bind(gateway.provider_id).execute(&pool).await.unwrap();
    gateway
        .candidates(&["candidate-a", "candidate-b"], "priority")
        .await;
    for path in ["/v1/chat/completions", "/v1/embeddings"] {
        let key = gateway
            .store
            .create_client_key(UpsertClientKey {
                rpm: 1,
                max_amount_micros: 10_000,
                ..quota_key(path)
            })
            .await
            .unwrap();
        let response = reqwest::Client::new().post(format!("http://{}{path}", gateway.address))
            .bearer_auth(&key.plaintext)
            .json(&serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"abcd"}],"input":"abcd"}))
            .send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{path}");
        assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 3);
        let wrong_requests: i64 = sqlx::query_scalar("SELECT COALESCE(SUM(requests), 0) FROM quota_model_usage WHERE client_key_id = ? AND model = 'candidate-a'")
            .bind(key.id).fetch_one(&pool).await.unwrap();
        assert_eq!(wrong_requests, 0);
    }
    pool.close().await;
    let served: Vec<_> = gateway
        .store
        .requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|record| record.status == "success")
        .map(|record| record.model)
        .collect();
    assert_eq!(served, ["candidate-b", "candidate-b"]);
}

#[tokio::test]
async fn model_reassignment_is_atomic_and_checks_split_budget_without_recharging_global_rpm() {
    let gateway = quota_gateway().await;
    let key = gateway
        .store
        .create_client_key(UpsertClientKey {
            rpm: 2,
            max_amount_micros: 10,
            ..quota_key("rebind")
        })
        .await
        .unwrap();
    gateway
        .store
        .set_client_policy(
            key.id,
            &sepia_gateway::policy::ClientPolicy {
                model_quotas: [(
                    "candidate-b".into(),
                    sepia_gateway::policy::ModelQuota { rpm: 1, tpm: 2 },
                )]
                .into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let a1 = gateway
        .store
        .reserve_quota_estimate(key.id, "candidate-a", 1, 1)
        .await
        .unwrap();
    let a2 = gateway
        .store
        .reserve_quota_estimate(key.id, "candidate-a", 1, 1)
        .await
        .unwrap();
    gateway
        .store
        .set_model_price(
            gateway.provider_id,
            "candidate-b",
            2_000_000,
            9_000_000,
            0,
            0,
        )
        .await
        .unwrap();
    assert_eq!(
        gateway
            .store
            .reassign_quota_model(&a1, gateway.provider_id, "candidate-b")
            .await
            .unwrap_err(),
        "amount quota exceeded"
    );
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 10);
    gateway
        .store
        .set_model_price(
            gateway.provider_id,
            "candidate-b",
            1_000_000,
            1_000_000,
            0,
            0,
        )
        .await
        .unwrap();
    let (one, two) = tokio::join!(
        gateway
            .store
            .reassign_quota_model(&a1, gateway.provider_id, "candidate-b"),
        gateway
            .store
            .reassign_quota_model(&a2, gateway.provider_id, "candidate-b")
    );
    assert_eq!((one.is_ok() as u8) + (two.is_ok() as u8), 1);
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 7);
    let bound = if one.is_ok() { &a1 } else { &a2 };
    gateway
        .store
        .reassign_quota_model(bound, gateway.provider_id, "candidate-b")
        .await
        .unwrap();
    assert!(
        gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-a", 0, 0)
            .await
            .is_err()
    );
    gateway.store.settle_quota_amount(&a1, 0, 0).await.unwrap();
    gateway.store.settle_quota_amount(&a2, 0, 0).await.unwrap();
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 0);
}

#[tokio::test]
async fn failed_upstream_candidate_rebinds_to_the_serving_models_quota() {
    let gateway = quota_gateway().await;
    gateway
        .fail_a
        .store(true, std::sync::atomic::Ordering::SeqCst);
    gateway
        .candidates(&["candidate-a", "candidate-b"], "priority")
        .await;
    let key = gateway
        .store
        .create_client_key(UpsertClientKey {
            rpm: 2,
            ..quota_key("failover")
        })
        .await
        .unwrap();
    gateway
        .store
        .set_client_policy(
            key.id,
            &sepia_gateway::policy::ClientPolicy {
                model_quotas: [(
                    "candidate-b".into(),
                    sepia_gateway::policy::ModelQuota { rpm: 1, tpm: 0 },
                )]
                .into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    for expected in [
        reqwest::StatusCode::OK,
        reqwest::StatusCode::TOO_MANY_REQUESTS,
    ] {
        let response = reqwest::Client::new().post(format!("http://{}/v1/chat/completions", gateway.address))
            .bearer_auth(&key.plaintext)
            .json(&serde_json::json!({"model":"smart","max_tokens":1,"messages":[{"role":"user","content":"abcd"}]}))
            .send().await.unwrap();
        assert_eq!(response.status(), expected);
    }
    assert_eq!(
        *gateway.hits.lock().unwrap(),
        [
            "candidate-a",
            "candidate-a",
            "candidate-b",
            "candidate-a",
            "candidate-a"
        ]
    );
}

#[tokio::test]
async fn model_limits_do_not_replace_key_wide_rpm_or_tpm() {
    let gateway = quota_gateway().await;
    for (rpm, tpm, extra) in [(1, 0, 0), (0, 4, 2)] {
        let key = gateway
            .store
            .create_client_key(UpsertClientKey {
                rpm,
                tpm,
                ..quota_key("global")
            })
            .await
            .unwrap();
        gateway
            .store
            .set_client_policy(
                key.id,
                &sepia_gateway::policy::ClientPolicy {
                    model_quotas: [(
                        "candidate-b".into(),
                        sepia_gateway::policy::ModelQuota { rpm: 10, tpm: 100 },
                    )]
                    .into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let first = gateway
            .store
            .reserve_quota_estimate(key.id, "candidate-b", 2, 1)
            .await
            .unwrap();
        gateway
            .store
            .settle_quota_amount(&first, 3, 0)
            .await
            .unwrap();
        assert_eq!(
            gateway
                .store
                .reserve_quota_estimate(key.id, "candidate-b", extra, 0)
                .await
                .unwrap_err(),
            "quota exceeded"
        );
    }
}

#[tokio::test]
async fn model_reassignment_checks_target_tpm_and_preserves_budget_on_denial() {
    let gateway = quota_gateway().await;
    let key = gateway
        .store
        .create_client_key(UpsertClientKey {
            max_amount_micros: 10,
            ..quota_key("target-tpm")
        })
        .await
        .unwrap();
    gateway
        .store
        .set_client_policy(
            key.id,
            &sepia_gateway::policy::ClientPolicy {
                model_quotas: [(
                    "candidate-b".into(),
                    sepia_gateway::policy::ModelQuota { rpm: 0, tpm: 1 },
                )]
                .into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let reservation = gateway
        .store
        .reserve_quota_estimate(key.id, "candidate-a", 1, 1)
        .await
        .unwrap();
    assert_eq!(
        gateway
            .store
            .reassign_quota_model(&reservation, gateway.provider_id, "candidate-b")
            .await
            .unwrap_err(),
        "model quota exceeded"
    );
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 5);
    gateway
        .store
        .reassign_quota_model(&reservation, gateway.provider_id, "candidate-a")
        .await
        .unwrap();
    gateway
        .store
        .settle_quota_amount(&reservation, 0, 0)
        .await
        .unwrap();
    assert_eq!(gateway.store.amount_used(key.id).await.unwrap(), 0);
}
