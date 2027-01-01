use sepia_gateway::Store;

#[tokio::test]
async fn provider_and_route_updates_round_trip_and_analytics_are_real() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("integration.db"))
        .await
        .unwrap();
    let empty = store
        .analytics_for("30 days", None, None, None)
        .await
        .unwrap();
    assert_eq!(empty["requests"], 0);
    assert_eq!(empty["latency_ms"], 0.0);
    assert_eq!(empty["by_route"], serde_json::json!([]));
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Before".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["one".into()],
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
        .update_provider(sepia_gateway::updates::ProviderUpdate {
            id: provider.id,
            name: "After",
            protocol: sepia_gateway::ProviderProtocol::Anthropic,
            endpoint: "http://localhost/v2",
            models: &["two".into()],
            group: "team",
            enabled: true,
            plugin_id: None,
            mode: "single",
            proxy_pool_id: None,
            rewrite: &Default::default(),
        })
        .await
        .unwrap();
    let providers = store.providers().await.unwrap();
    assert_eq!(providers[0].name, "After");
    assert_eq!(
        providers[0].protocol,
        sepia_gateway::ProviderProtocol::Anthropic
    );
    assert_eq!(providers[0].models, vec!["two"]);
    assert!(
        store
            .channel_groups()
            .await
            .unwrap()
            .iter()
            .any(|group| group.id == "official")
    );
    let route = store
        .create_route(sepia_gateway::NewRoute {
            slug: "chat".into(),
            name: "Chat route".into(),
            description: "Real route description".into(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "two".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .update_route(
            route.id,
            sepia_gateway::updates::RouteUpdate {
                slug: "renamed",
                name: "Renamed route",
                description: "Updated route description",
                patterns: &["new-*".into()],
                is_default: false,
                list_members: true,
                enabled: true,
                candidates: &[(provider.id, "two".into())],
                strategy: Some("priority"),
                weights: Some(&[]),
                rewrite: &Default::default(),
            },
        )
        .await
        .unwrap();
    let routes = store.routes().await.unwrap();
    assert_eq!(routes[0].slug, "renamed");
    assert_eq!(routes[0].name, "Renamed route");
    assert_eq!(routes[0].description, "Updated route description");
    assert_eq!(routes[0].patterns, vec!["new-*"]);
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "test".into(),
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
    let request = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "chat")
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &request,
            provider_id: Some(provider.id),
            provider_key_id: Some(1),
            model: "two",
            protocol: None,
            status: "success",
            error: None,
            input_tokens: 10,
            output_tokens: 5,
            latency_ms: 25,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request_with_cost(&request, "success", 10, 5, Some(42), 25, 0, 0)
        .await
        .unwrap();
    store
        .set_group("official", "Official", "Built-in providers")
        .await
        .unwrap();
    let groups = store.channel_groups().await.unwrap();
    assert!(groups.iter().any(|group| group.id == "official"));
    let analytics = store
        .analytics_for("24 hours", None, None, None)
        .await
        .unwrap();
    assert_eq!(analytics["requests"], 1);
    assert_eq!(analytics["successful"], 1);
    assert_eq!(analytics["by_provider"][0]["requests"], 1);
    assert_eq!(analytics["by_provider"][0]["attempts"], 1);
    assert_eq!(analytics["by_provider"][0]["successful_requests"], 1);
    assert_eq!(analytics["by_provider"][0]["successful_attempts"], 1);
    store
        .set_setting("max_attempts", &serde_json::json!(1))
        .await
        .unwrap();
    let snapshots = sepia_gateway::snapshot::Snapshots::load(&store)
        .await
        .unwrap();
    assert_eq!(snapshots.get().max_attempts, 1);
}

async fn seed_recorded_request(
    store: &Store,
    key_id: i64,
    provider_id: i64,
    model: &str,
) -> String {
    let request = store
        .begin_request(key_id, sepia_gateway::ProviderProtocol::OpenAI, model)
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &request,
            provider_id: Some(provider_id),
            provider_key_id: Some(1),
            model,
            protocol: None,
            status: "success",
            error: None,
            input_tokens: 10,
            output_tokens: 5,
            latency_ms: 25,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request_with_cost(&request, "success", 10, 5, Some(42), 25, 0, 0)
        .await
        .unwrap();
    request
}

async fn backdate_request(store_path: &std::path::Path, request_id: &str, age: &str) {
    // The Store pool is crate-private; a second connection to the same database file
    // rewrites only the timestamps of a seeded record.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", store_path.display()))
        .await
        .unwrap();
    // RFC3339 shape matching `begin_request`/`record_attempt` writes, so the
    // seeded rows exercise the same lexicographic window comparison as
    // production data (a space-separated datetime() value sorts differently).
    for statement in [
        "UPDATE requests SET created_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', ?) WHERE id = ?",
        "UPDATE attempts SET created_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', ?) WHERE request_id = ?",
    ] {
        sqlx::query(statement)
            .bind(age)
            .bind(request_id)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;
}

#[tokio::test]
async fn analytics_periods_cover_ninety_days_and_all_history() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("analytics-periods.db");
    let store = Store::connect(&path).await.unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Periods".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["recent".into(), "middle".into(), "legacy".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "periods".into(),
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
    seed_recorded_request(&store, key.id, provider.id, "recent").await;
    let middle = seed_recorded_request(&store, key.id, provider.id, "middle").await;
    let legacy = seed_recorded_request(&store, key.id, provider.id, "legacy").await;
    backdate_request(&path, &middle, "-60 days").await;
    backdate_request(&path, &legacy, "-120 days").await;

    let day_buckets = |analytics: &serde_json::Value| {
        analytics["series"]
            .as_array()
            .unwrap()
            .iter()
            .all(|point| point["time"].as_str().unwrap().ends_with("T00:00:00Z"))
    };

    // Unchanged narrow periods still exclude the older seeded records.
    assert_eq!(
        store
            .analytics_for("24 hours", None, None, None)
            .await
            .unwrap()["requests"],
        1
    );
    assert_eq!(
        store
            .analytics_for("7 days", None, None, None)
            .await
            .unwrap()["requests"],
        1
    );
    assert_eq!(
        store
            .analytics_for("30 days", None, None, None)
            .await
            .unwrap()["requests"],
        1
    );

    let ninety = store
        .analytics_for("90 days", None, None, None)
        .await
        .unwrap();
    assert_eq!(ninety["requests"], 2);
    assert_eq!(ninety["input_tokens"], 20);
    assert!(day_buckets(&ninety));
    assert_eq!(ninety["by_provider"][0]["requests"], 2);
    let models = ninety["by_model"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert!(models.iter().any(|row| row["model"] == "recent"));
    assert!(models.iter().any(|row| row["model"] == "middle"));
    assert!(!models.iter().any(|row| row["model"] == "legacy"));
    assert_eq!(
        ninety["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|point| point["requests"].as_i64().unwrap())
            .sum::<i64>(),
        2
    );
    assert_eq!(
        ninety["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|point| point["tokens"].as_i64().unwrap())
            .sum::<i64>(),
        30
    );

    let all = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(all["requests"], 3);
    assert_eq!(all["input_tokens"], 30);
    assert_eq!(all["output_tokens"], 15);
    assert_eq!(all["successful"], 3);
    assert!(day_buckets(&all));
    assert_eq!(all["by_provider"][0]["requests"], 3);
    let models = all["by_model"].as_array().unwrap();
    assert_eq!(models.len(), 3);
    assert!(models.iter().any(|row| row["model"] == "legacy"));
    assert!(models.iter().any(|row| row["model"] == "middle"));
    assert!(models.iter().any(|row| row["model"] == "recent"));
    assert_eq!(
        all["series"]
            .as_array()
            .unwrap()
            .iter()
            .map(|point| point["requests"].as_i64().unwrap())
            .sum::<i64>(),
        3
    );

    assert_eq!(
        store
            .analytics_for("2 days", None, None, None)
            .await
            .unwrap_err(),
        "unsupported analytics period"
    );
}

async fn seed_routed_request(store: &Store, key_id: i64, model: &str, route: &str) -> String {
    let request = store
        .begin_request(key_id, sepia_gateway::ProviderProtocol::OpenAI, model)
        .await
        .unwrap();
    store.set_request_route(&request, route).await.unwrap();
    store
        .finish_request_with_cost(&request, "success", 10, 5, Some(42), 25, 0, 0)
        .await
        .unwrap();
    request
}

#[tokio::test]
async fn analytics_by_route_aggregates_routes_outside_the_newest_request_page() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("analytics-routes.db");
    let store = Store::connect(&path).await.unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "routes".into(),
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
    // The request list the console shows only returns the newest 200 records, so a
    // route whose traffic is older than that page would lose its counters entirely;
    // the server-side aggregate must keep reporting it.
    for _ in 0..3 {
        let request = seed_routed_request(&store, key.id, "legacy-model", "legacy-route").await;
        backdate_request(&path, &request, "-2 days").await;
    }
    for _ in 0..205 {
        seed_routed_request(&store, key.id, "busy-model", "busy-route").await;
    }
    // Direct requests never carry a route and must not become a `""` row.
    let direct = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "direct")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&direct, "success", 1, 1, None, 10, 0, 0)
        .await
        .unwrap();

    let analytics = store
        .analytics_for("30 days", None, None, None)
        .await
        .unwrap();
    assert_eq!(analytics["requests"], 209);
    let routes = analytics["by_route"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    assert_eq!(routes[0]["route"], "busy-route");
    assert_eq!(routes[0]["requests"], 205);
    assert_eq!(routes[0]["successful"], 205);
    assert_eq!(routes[0]["tokens"], 3075);
    assert_eq!(routes[0]["latency_ms"], 25.0);
    let legacy = routes
        .iter()
        .find(|row| row["route"] == "legacy-route")
        .unwrap();
    assert_eq!(legacy["requests"], 3);
    assert_eq!(legacy["successful"], 3);
    assert_eq!(legacy["tokens"], 45);
    assert_eq!(legacy["latency_ms"], 25.0);
    let routed: i64 = routes
        .iter()
        .map(|row| row["requests"].as_i64().unwrap())
        .sum();
    assert_eq!(routed, 208);

    // The narrow window still excludes the backdated route while keeping the rest.
    let day = store
        .analytics_for("24 hours", None, None, None)
        .await
        .unwrap();
    assert_eq!(day["by_route"].as_array().unwrap().len(), 1);
    assert_eq!(day["by_route"][0]["route"], "busy-route");
}

#[tokio::test]
async fn analytics_by_model_resolves_empty_stored_models_to_the_successful_attempt() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-models.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Models".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["glm-5.3".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "models".into(),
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
    // Non-Gemini inbound requests store an empty `requests.model`; the chart must
    // still group them under the real upstream model instead of an unnamed bar.
    // Mix in a direct request with a stored model so the GROUP BY must evaluate
    // the resolution expression per row, not just for the first row of a group.
    seed_recorded_request(&store, key.id, provider.id, "glm-5.3").await;
    seed_recorded_request(&store, key.id, provider.id, "glm-5.3").await;
    seed_recorded_request(&store, key.id, provider.id, "other-model").await;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("analytics-models.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE requests SET model = '' WHERE model = 'glm-5.3'")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let analytics = store.analytics_for("all", None, None, None).await.unwrap();
    let models = analytics["by_model"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0]["model"], "glm-5.3");
    assert_eq!(models[0]["requests"], 2);
    assert_eq!(models[1]["model"], "other-model");
    assert_eq!(models[1]["requests"], 1);
}

#[tokio::test]
async fn analytics_exclude_cancelled_and_failed_requests_from_the_model_chart() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-cancelled.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Health".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["healthy-model".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "health".into(),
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
    seed_recorded_request(&store, key.id, provider.id, "healthy-model").await;
    // Cancelled before any upstream attempt: no stored model, no attempt rows.
    // This is the shape that used to collapse into one large unnamed chart bar.
    let orphan = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "")
        .await
        .unwrap();
    store
        .finish_request(&orphan, "cancelled", 0, 0, 5)
        .await
        .unwrap();
    // Failed after a real upstream attempt: stays out of the model chart, but the
    // provider keeps the failure so its success rate stays a real health signal.
    let failed = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "")
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &failed,
            provider_id: Some(provider.id),
            provider_key_id: Some(1),
            model: "healthy-model",
            protocol: None,
            status: "failed",
            error: Some("upstream HTTP 500 (chat)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 30,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&failed, "failed", 0, 0, 30)
        .await
        .unwrap();
    // Cancelled after an attempt: excluded from provider stats entirely.
    let cancelled = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "")
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &cancelled,
            provider_id: Some(provider.id),
            provider_key_id: Some(1),
            model: "healthy-model",
            protocol: None,
            status: "retry",
            error: Some("client disconnected"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 40,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&cancelled, "cancelled", 0, 0, 40)
        .await
        .unwrap();

    let analytics = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(analytics["requests"], 4);
    assert_eq!(analytics["successful"], 1);
    let models = analytics["by_model"].as_array().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["model"], "healthy-model");
    assert_eq!(models[0]["requests"], 1);
    let providers = analytics["by_provider"].as_array().unwrap();
    assert_eq!(providers.len(), 1);
    // Two non-cancelled requests touched the provider (one success, one
    // failure); the cancelled request's attempt stays excluded entirely.
    assert_eq!(providers[0]["attempts"], 2);
    assert_eq!(providers[0]["requests"], 2);
    assert_eq!(providers[0]["successful_requests"], 1);
    assert_eq!(providers[0]["successful_attempts"], 1);
}

#[tokio::test]
async fn by_provider_reports_attempts_and_requests_separately() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-attempts.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Retried".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["m".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "attempts".into(),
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
    // One request recovered after a failed attempt on the SAME provider:
    // two attempt rows, one distinct request, one successful request.
    let recovered = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    for (status, error) in [
        ("retry", Some("upstream HTTP 500 (chat)")),
        ("success", None),
    ] {
        store
            .record_attempt(sepia_gateway::observability::NewAttempt {
                request_id: &recovered,
                provider_id: Some(provider.id),
                provider_key_id: Some(1),
                model: "m",
                protocol: None,
                status,
                error,
                input_tokens: 10,
                output_tokens: 5,
                latency_ms: 25,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .finish_request_with_cost(&recovered, "success", 10, 5, Some(42), 50, 0, 0)
        .await
        .unwrap();
    // One request that failed after a single attempt.
    let failed = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &failed,
            provider_id: Some(provider.id),
            provider_key_id: Some(1),
            model: "m",
            protocol: None,
            status: "failed",
            error: Some("upstream HTTP 500 (chat)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 30,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&failed, "failed", 0, 0, 30)
        .await
        .unwrap();
    let analytics = store.analytics_for("all", None, None, None).await.unwrap();
    let row = &analytics["by_provider"][0];
    assert_eq!(row["attempts"], 3);
    assert_eq!(row["requests"], 2);
    assert_eq!(row["successful_requests"], 1);
    // Only the attempt whose own status is `success` is a successful attempt;
    // the recovered request's failed `retry` attempt is not one.
    assert_eq!(row["successful_attempts"], 1);
    // Trend rows share the series bucket keys and count attempts.
    let series = analytics["by_provider_series"].as_array().unwrap();
    assert!(!series.is_empty());
    let bucket_keys: std::collections::HashSet<&str> = analytics["series"]
        .as_array()
        .unwrap()
        .iter()
        .map(|point| point["time"].as_str().unwrap())
        .collect();
    let mut attempts = 0;
    let mut successful_attempts = 0;
    for point in series {
        assert_eq!(point["provider_id"], provider.id);
        assert!(bucket_keys.contains(point["time"].as_str().unwrap()));
        attempts += point["attempts"].as_i64().unwrap();
        // Per-bucket success attribution matches the window-level split: the
        // recovered request's successful attempt counts, its retry and the
        // failed request's attempt do not.
        successful_attempts += point["successful_attempts"].as_i64().unwrap();
    }
    assert_eq!(attempts, 3);
    assert_eq!(successful_attempts, 1);
    // Success-only latency excludes the failed request's 30 ms.
    assert_eq!(analytics["successful_latency_ms"], 50.0);
    assert!(analytics["latency_ms"].as_f64().unwrap() < 50.0);
}

#[tokio::test]
async fn by_provider_credits_attempt_success_to_the_channel_that_succeeded() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-failover.db"))
        .await
        .unwrap();
    let mut provider_ids = Vec::new();
    for name in ["First channel", "Second channel"] {
        provider_ids.push(
            store
                .create_provider(
                    sepia_gateway::NewProvider {
                        name: name.into(),
                        protocol: sepia_gateway::ProviderProtocol::OpenAI,
                        endpoint: "http://localhost/v1".into(),
                        models: vec!["m".into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    "secret",
                    &[],
                    &sepia_gateway::KeyStore::testing(),
                )
                .await
                .unwrap()
                .id,
        );
    }
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "failover".into(),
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
    // The request fails on the first channel and succeeds on the second.
    let request = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    for (provider_id, status, error) in [
        (provider_ids[0], "retry", Some("upstream HTTP 500")),
        (provider_ids[1], "success", None),
    ] {
        store
            .record_attempt(sepia_gateway::observability::NewAttempt {
                request_id: &request,
                provider_id: Some(provider_id),
                provider_key_id: Some(1),
                model: "m",
                protocol: None,
                status,
                error,
                input_tokens: 10,
                output_tokens: 5,
                latency_ms: 25,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .finish_request_with_cost(&request, "success", 10, 5, Some(42), 50, 0, 0)
        .await
        .unwrap();

    let analytics = store.analytics_for("all", None, None, None).await.unwrap();
    let rows = analytics["by_provider"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let first = rows
        .iter()
        .find(|row| row["provider_id"] == provider_ids[0])
        .unwrap();
    let second = rows
        .iter()
        .find(|row| row["provider_id"] == provider_ids[1])
        .unwrap();
    // Both channels saw the request, but only the second channel has a
    // successful attempt; the first channel gets no success credit for it.
    assert_eq!(first["attempts"], 1);
    assert_eq!(first["requests"], 1);
    assert_eq!(first["successful_attempts"], 0);
    assert_eq!(first["successful_requests"], 0);
    assert_eq!(second["attempts"], 1);
    assert_eq!(second["requests"], 1);
    assert_eq!(second["successful_attempts"], 1);
    assert_eq!(second["successful_requests"], 1);
    let series = analytics["by_provider_series"].as_array().unwrap();
    assert_eq!(
        series
            .iter()
            .filter(|point| point["provider_id"] == provider_ids[0])
            .map(|point| point["successful_attempts"].as_i64().unwrap())
            .sum::<i64>(),
        0
    );
    assert_eq!(
        series
            .iter()
            .filter(|point| point["provider_id"] == provider_ids[1])
            .map(|point| point["successful_attempts"].as_i64().unwrap())
            .sum::<i64>(),
        1
    );
}

#[tokio::test]
async fn analytics_totals_separate_in_flight_cancelled_and_failed_requests() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-statuses.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Statuses".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["m".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "statuses".into(),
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
    seed_recorded_request(&store, key.id, provider.id, "m").await;
    // Terminal failed request after one failed upstream attempt.
    let failed = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &failed,
            provider_id: Some(provider.id),
            provider_key_id: Some(1),
            model: "m",
            protocol: None,
            status: "failed",
            error: Some("upstream HTTP 500"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 30,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&failed, "failed", 0, 0, 30)
        .await
        .unwrap();
    // A terminal rejection is a failure as well.
    let rejected = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&rejected, "no_route", 0, 0, 1)
        .await
        .unwrap();
    let cancelled = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&cancelled, "cancelled", 0, 0, 1)
        .await
        .unwrap();
    // Both pending and routing are in flight, not failures.
    let _pending = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    let routing = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&routing, "routing", 0, 0, 0)
        .await
        .unwrap();

    let analytics = store
        .analytics_for("24 hours", None, None, None)
        .await
        .unwrap();
    assert_eq!(analytics["requests"], 6);
    assert_eq!(analytics["successful"], 1);
    assert_eq!(analytics["failed"], 2);
    assert_eq!(analytics["cancelled"], 1);
    assert_eq!(analytics["in_flight"], 2);
    assert_eq!(analytics["previous_totals"]["failed"], 0);
    assert_eq!(analytics["previous_totals"]["cancelled"], 0);
    assert_eq!(analytics["previous_totals"]["in_flight"], 0);
    // Provider health keeps the failed attempt but excludes cancelled and
    // in-flight requests; only the succeeded attempt counts as successful.
    let row = &analytics["by_provider"][0];
    assert_eq!(row["attempts"], 2);
    assert_eq!(row["requests"], 2);
    assert_eq!(row["successful_attempts"], 1);
    assert_eq!(row["successful_requests"], 1);
    // Billing usage excludes cancelled and in-flight requests as well.
    let usage = store
        .usage_for("24 hours", "key", None, None, None)
        .await
        .unwrap();
    assert_eq!(usage["totals"]["requests"], 3);
    assert_eq!(usage["totals"]["successful"], 1);
}

#[tokio::test]
async fn usage_for_retains_deleted_key_cost_breakdown() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-deleted-key.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Deleted".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["m1".into(), "m2".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "gone".into(),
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
    seed_recorded_request(&store, key.id, provider.id, "m1").await;
    seed_recorded_request(&store, key.id, provider.id, "m2").await;
    assert!(store.delete_client_key(key.id).await.unwrap());

    let usage = store
        .usage_for("all", "key", None, None, None)
        .await
        .unwrap();
    let groups = usage["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1);
    let group = &groups[0];
    assert!(group["client_key_id"].is_null());
    assert_eq!(group["key"], "(deleted key)");
    assert_eq!(group["requests"], 2);
    assert_eq!(group["cost_micros"], 84);
    let models = group["models"].as_array().unwrap();
    assert_eq!(models.len(), 2);
    for model in ["m1", "m2"] {
        let line = models
            .iter()
            .find(|entry| entry["model"] == model)
            .unwrap_or_else(|| panic!("deleted key lost its {model} cost line"));
        assert_eq!(line["requests"], 1);
        assert_eq!(line["input_tokens"], 10);
        assert_eq!(line["output_tokens"], 5);
        assert_eq!(line["cost_micros"], 42);
    }
    let series = store
        .usage_series("all", "key", None, None, None)
        .await
        .unwrap();
    let rows = series["series"].as_array().unwrap();
    let deleted: Vec<_> = rows
        .iter()
        .filter(|row| row["key"] == "(deleted key)")
        .collect();
    assert!(!deleted.is_empty());
    assert!(deleted.iter().all(|row| row["client_key_id"].is_null()));
    assert_eq!(
        deleted
            .iter()
            .map(|row| row["requests"].as_i64().unwrap())
            .sum::<i64>(),
        2
    );
}

#[tokio::test]
async fn analytics_previous_window_matches_the_preceding_span() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("analytics-previous.db");
    let store = Store::connect(&path).await.unwrap();
    let provider = store
        .create_provider(
            sepia_gateway::NewProvider {
                name: "Windows".into(),
                protocol: sepia_gateway::ProviderProtocol::OpenAI,
                endpoint: "http://localhost/v1".into(),
                models: vec!["m".into()],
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
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "windows".into(),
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
    let current = seed_recorded_request(&store, key.id, provider.id, "m").await;
    let previous = seed_recorded_request(&store, key.id, provider.id, "m").await;
    let older = seed_recorded_request(&store, key.id, provider.id, "m").await;
    let _ = current;
    // 7-day window: previous spans [-14d, -7d); -20d is outside both.
    backdate_request(&path, &previous, "-10 days").await;
    backdate_request(&path, &older, "-20 days").await;
    let week = store
        .analytics_for("7 days", None, None, None)
        .await
        .unwrap();
    assert_eq!(week["requests"], 1);
    let previous_totals = &week["previous_totals"];
    assert_eq!(previous_totals["requests"], 1);
    assert_eq!(previous_totals["successful"], 1);
    assert_eq!(previous_totals["input_tokens"], 10);
    assert_eq!(previous_totals["output_tokens"], 5);
    assert_eq!(previous_totals["cost_micros"], 42);
    assert_eq!(previous_totals["latency_ms"], 25.0);
    assert_eq!(previous_totals["successful_latency_ms"], 25.0);
    // The 24-hour previous window [-48h, -24h) holds nothing.
    let day = store
        .analytics_for("24 hours", None, None, None)
        .await
        .unwrap();
    assert_eq!(day["previous_totals"]["requests"], 0);
    // `all` has no preceding window.
    let all = store.analytics_for("all", None, None, None).await.unwrap();
    assert!(all["previous_totals"].is_null());
    assert_eq!(all["requests"], 3);
}

#[tokio::test]
async fn normalize_batches_validate_the_committed_rule_set_and_roll_back_together() {
    use sepia_gateway::normalize::{MAPPINGS_KEY, SUFFIXES_KEY};
    use serde_json::json;
    use std::collections::HashMap;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("normalize-batch.db"))
        .await
        .unwrap();
    store
        .set_setting(SUFFIXES_KEY, &json!(["-old"]))
        .await
        .unwrap();
    let bad = HashMap::from([
        (SUFFIXES_KEY.into(), json!(["-new"])),
        (
            MAPPINGS_KEY.into(),
            json!([{"variant":"x", "canonical":"foo-new"}]),
        ),
        ("workspace_name".into(), json!("must-not-save")),
    ]);
    assert!(store.set_settings_batch(&bad).await.is_err());
    let settings = store.settings().await.unwrap();
    assert_eq!(settings[SUFFIXES_KEY], json!(["-old"]));
    assert!(!settings.contains_key(MAPPINGS_KEY));
    assert!(!settings.contains_key("workspace_name"));

    store
        .set_setting(
            MAPPINGS_KEY,
            &json!([{"variant":"x", "canonical":"foo-new"}]),
        )
        .await
        .unwrap();
    // A legal whole-set replacement must not validate the intermediate
    // combination of the new suffix and the old explicit mapping.
    store
        .set_settings_batch(&HashMap::from([
            (SUFFIXES_KEY.into(), json!(["-new"])),
            (
                MAPPINGS_KEY.into(),
                json!([{"variant":"x", "canonical":"foo-old"}]),
            ),
        ]))
        .await
        .unwrap();
    let settings = store.settings().await.unwrap();
    assert_eq!(settings[SUFFIXES_KEY], json!(["-new"]));
    assert_eq!(settings[MAPPINGS_KEY][0]["canonical"], "foo-old");
    // A separately validated PATCH cannot install a mapping against stale
    // suffixes: the storage boundary checks the latest committed state.
    assert!(
        store
            .set_settings_batch(&HashMap::from([(
                MAPPINGS_KEY.into(),
                json!([{"variant":"x", "canonical":"foo-new"}]),
            )]))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn model_group_policy_binding_and_deletion_never_leave_dangling_grants() {
    use sepia_gateway::policy::{ALL_ROUTES_GROUP_ID, ClientPolicy};

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("group-policy.db");
    let store = Store::connect(&path).await.unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "group-policy".into(),
            models: vec![],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let policy = |id| ClientPolicy {
        model_groups: vec![id],
        ..Default::default()
    };
    assert!(
        store
            .set_client_policy(key.id, &policy(12345))
            .await
            .is_err()
    );
    assert!(
        store
            .client_policy(key.id)
            .await
            .unwrap()
            .model_groups
            .is_empty()
    );
    // The virtual built-in group remains a valid policy reference.
    store
        .set_client_policy(key.id, &policy(ALL_ROUTES_GROUP_ID))
        .await
        .unwrap();
    store
        .set_client_policy(key.id, &ClientPolicy::default())
        .await
        .unwrap();
    let group = store
        .create_model_group("original", "", &["old-model".into()])
        .await
        .unwrap();
    let other = Store::connect(&path).await.unwrap();
    let binding = policy(group.id);
    let (bound, deleted) = tokio::join!(
        store.set_client_policy(key.id, &binding),
        other.delete_model_group(group.id),
    );
    assert_ne!(bound.is_ok(), deleted.is_ok());
    if bound.is_ok() {
        assert_eq!(
            store.model_group_members(key.id).await.unwrap(),
            ["old-model"]
        );
        assert!(other.delete_model_group(group.id).await.is_err());
        store
            .set_client_policy(key.id, &ClientPolicy::default())
            .await
            .unwrap();
        other.delete_model_group(group.id).await.unwrap();
    }
    assert!(store.set_client_policy(key.id, &binding).await.is_err());
    store
        .create_model_group("replacement", "", &["sensitive-model".into()])
        .await
        .unwrap();
    assert!(store.model_group_members(key.id).await.unwrap().is_empty());
}

#[tokio::test]
async fn deleted_provider_serves_history_without_absorbing_budget_diagnostics() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("analytics-deleted-provider.db"))
        .await
        .unwrap();
    let mut ids = Vec::new();
    for name in ["Failing channel", "Serving channel"] {
        ids.push(
            store
                .create_provider(
                    sepia_gateway::NewProvider {
                        name: name.into(),
                        protocol: sepia_gateway::ProviderProtocol::OpenAI,
                        endpoint: "http://localhost/v1".into(),
                        models: vec!["m".into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    "secret",
                    &[],
                    &sepia_gateway::KeyStore::testing(),
                )
                .await
                .unwrap()
                .id,
        );
    }
    let (failing, serving) = (ids[0], ids[1]);
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "deleted-provider".into(),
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
    // A failover request: the surviving channel fails, the channel that will
    // be deleted serves the reply.
    let recovered = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    for (provider_id, status, error, input, output, latency) in [
        (failing, "retry", Some("upstream HTTP 500 (chat)"), 0, 0, 25),
        (serving, "success", None, 10, 5, 50),
    ] {
        store
            .record_attempt(sepia_gateway::observability::NewAttempt {
                request_id: &recovered,
                provider_id: Some(provider_id),
                provider_key_id: Some(1),
                model: "m",
                protocol: None,
                status,
                error,
                input_tokens: input,
                output_tokens: output,
                latency_ms: latency,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .finish_request_with_cost(&recovered, "success", 10, 5, Some(42), 50, 0, 0)
        .await
        .unwrap();
    // A failed request on the surviving channel whose walk ended in a
    // request-level budget diagnostic (NULL provider, no key).
    let budgeted = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &budgeted,
            provider_id: Some(failing),
            provider_key_id: Some(1),
            model: "m",
            protocol: None,
            status: "retry",
            error: Some("upstream HTTP 500 (chat)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 25,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .record_attempt(sepia_gateway::observability::NewAttempt {
            request_id: &budgeted,
            provider_id: None,
            provider_key_id: None,
            model: "m",
            protocol: None,
            status: "failed",
            error: Some(
                "attempt budget exhausted: 1 of 1 attempts used; 0 candidate(s) were not tried",
            ),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 0,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&budgeted, "failed", 0, 0, 25)
        .await
        .unwrap();
    // Never routed: no attempt row at all.
    let unrouted = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&unrouted, "no_route", 0, 0, 1)
        .await
        .unwrap();

    assert!(store.delete_provider(serving).await.unwrap());

    let usage = store
        .usage_for("all", "provider", None, None, None)
        .await
        .unwrap();
    let groups = usage["groups"].as_array().unwrap();
    assert_eq!(groups.len(), 1, "{usage}");
    assert!(groups[0]["provider_id"].is_null(), "{usage}");
    assert_eq!(groups[0]["provider"], "(deleted provider)");
    assert_eq!(groups[0]["requests"], 1);
    assert_eq!(groups[0]["successful"], 1);
    assert_eq!(groups[0]["input_tokens"], 10);
    assert_eq!(groups[0]["output_tokens"], 5);
    assert_eq!(groups[0]["cost_micros"], 42);
    let series = store
        .usage_series("all", "provider", None, None, None)
        .await
        .unwrap();
    let rows = series["series"].as_array().unwrap();
    assert!(!rows.is_empty(), "{series}");
    assert!(
        rows.iter()
            .all(|row| row["provider_id"].is_null() && row["provider"] == "(deleted provider)"),
        "{series}"
    );
    assert_eq!(
        rows.iter()
            .map(|row| row["requests"].as_i64().unwrap())
            .sum::<i64>(),
        1
    );
    assert_eq!(
        rows.iter()
            .map(|row| row["cost_micros"].as_i64().unwrap())
            .sum::<i64>(),
        42
    );
    // Model and key dimensions still carry the served request after deletion.
    let models = store
        .usage_for("all", "model", None, None, None)
        .await
        .unwrap();
    assert_eq!(models["groups"][0]["model"], "m");
    assert_eq!(models["groups"][0]["requests"], 1);
    assert_eq!(models["groups"][0]["cost_micros"], 42);
    let keys = store
        .usage_for("all", "key", None, None, None)
        .await
        .unwrap();
    assert_eq!(keys["groups"][0]["requests"], 3);
    assert_eq!(keys["groups"][0]["cost_micros"], 42);

    // Provider health: the surviving channel keeps its two failed attempts,
    // while the deleted channel owns only its real serving attempt; the
    // budget diagnostic adds neither an attempt nor a request to it.
    let analytics = store.analytics_for("all", None, None, None).await.unwrap();
    let health = analytics["by_provider"].as_array().unwrap();
    let surviving = health
        .iter()
        .find(|row| row["provider_id"] == failing)
        .unwrap_or_else(|| panic!("missing surviving channel row: {analytics}"));
    assert_eq!(surviving["attempts"], 2);
    assert_eq!(surviving["requests"], 2);
    assert_eq!(surviving["successful_attempts"], 0);
    let deleted = health
        .iter()
        .find(|row| row["provider_id"].is_null())
        .unwrap_or_else(|| panic!("missing deleted channel row: {analytics}"));
    assert_eq!(deleted["attempts"], 1);
    assert_eq!(deleted["requests"], 1);
    assert_eq!(deleted["successful_attempts"], 1);
    assert_eq!(deleted["successful_requests"], 1);
    let health_series = analytics["by_provider_series"].as_array().unwrap();
    let bucket_sum = |field: &str, deleted_only: bool| -> i64 {
        health_series
            .iter()
            .filter(|point| point["provider_id"].is_null() == deleted_only)
            .map(|point| point[field].as_i64().unwrap())
            .sum()
    };
    assert_eq!(bucket_sum("attempts", true), 1);
    assert_eq!(bucket_sum("successful_attempts", true), 1);
    assert_eq!(bucket_sum("attempts", false), 2);
    assert_eq!(bucket_sum("successful_attempts", false), 0);
}
