use axum::{Router, response::IntoResponse, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::net::TcpListener;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .into_future(),
    );
    address
}

fn chat_reply() -> Value {
    json!({"id":"chat_1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})
}

#[tokio::test]
async fn numeric_settings_are_validated_and_reach_the_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("settings.db"))
        .await
        .unwrap();
    let snapshots = sepia_gateway::snapshot::Snapshots::load(&store)
        .await
        .unwrap();
    let defaults = snapshots.get();
    assert_eq!(defaults.max_attempts, 3);
    assert_eq!(defaults.connect_timeout_seconds, 10);
    assert_eq!(defaults.first_byte_timeout_seconds, 60);
    assert_eq!(defaults.stream_idle_timeout_seconds, 60);
    assert_eq!(defaults.retry_after_cap_seconds, 5);
    drop(defaults);
    for (key, max) in [
        ("connect_timeout_seconds", 60u64),
        ("first_byte_timeout_seconds", 600),
        ("stream_idle_timeout_seconds", 600),
        ("retry_after_cap_seconds", 60),
    ] {
        for invalid in [json!(0), json!(max + 1), json!("4"), json!(1.5)] {
            assert!(
                store.set_setting(key, &invalid).await.is_err(),
                "{key} accepted {invalid}"
            );
        }
        store.set_setting(key, &json!(max)).await.unwrap();
    }
    // Attempts allow 0 (unlimited); 1-64 stay bounded.
    for invalid in [json!(65), json!(-1), json!("4"), json!(1.5)] {
        assert!(
            store.set_setting("max_attempts", &invalid).await.is_err(),
            "max_attempts accepted {invalid}"
        );
    }
    store.set_setting("max_attempts", &json!(64)).await.unwrap();
    for (key, min, max) in [
        ("provider_monitor_interval_seconds", 5u64, 86_400u64),
        ("provider_monitor_timeout_seconds", 1u64, 120u64),
        ("provider_monitor_failure_threshold", 1u64, 10u64),
        ("provider_monitor_recovery_threshold", 1u64, 10u64),
    ] {
        for invalid in [json!(min - 1), json!(max + 1), json!("4"), json!(1.5)] {
            assert!(
                store.set_setting(key, &invalid).await.is_err(),
                "{key} accepted {invalid}"
            );
        }
        store.set_setting(key, &json!(max)).await.unwrap();
    }
    store
        .set_setting("provider_monitor_exempt_status_codes", &json!([401, 403]))
        .await
        .unwrap();
    for invalid in [json!([99]), json!([600]), json!("401")] {
        assert!(
            store
                .set_setting("provider_monitor_exempt_status_codes", &invalid)
                .await
                .is_err(),
            "provider_monitor_exempt_status_codes accepted {invalid}"
        );
    }
    snapshots.refresh(&store).await.unwrap();
    let configured = snapshots.get();
    assert_eq!(configured.max_attempts, 64);
    assert_eq!(configured.connect_timeout_seconds, 60);
    assert_eq!(configured.first_byte_timeout_seconds, 600);
    assert_eq!(configured.stream_idle_timeout_seconds, 600);
    assert_eq!(configured.retry_after_cap_seconds, 60);
}

#[tokio::test]
async fn client_key_copy_totp_requirement_defaults_on_and_round_trips() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("key-copy-totp.db"))
        .await
        .unwrap();

    assert!(store.require_totp_for_key_copy().await.unwrap());
    store
        .set_setting("require_totp_for_key_copy", &json!(false))
        .await
        .unwrap();
    assert!(!store.require_totp_for_key_copy().await.unwrap());
    assert!(
        store
            .set_setting("require_totp_for_key_copy", &json!("false"))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn unlimited_attempts_retry_in_rounds_until_the_upstream_recovers() {
    // The upstream fails its first four requests, then succeeds. With the
    // default budget (3) the request fails; with 0 it walks candidates in
    // rounds (5s apart) until the fifth attempt succeeds.
    let failures = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = failures.clone();
    let flaky = serve(Router::new().fallback(post(move || {
        let counter = counter.clone();
        async move {
            let seen = counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if seen < 5 {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error":{"message":"overloaded"}})),
                )
                    .into_response()
            } else {
                axum::Json(chat_reply()).into_response()
            }
        }
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("unlimited.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "flaky".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{flaky}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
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
        .unwrap()
        .plaintext;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let snapshots = sepia_gateway::snapshot::Snapshots::load(&store)
        .await
        .unwrap();
    assert_eq!(snapshots.get().max_attempts, 0);
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    // At least one inter-round pause separated the failing rounds.
    assert!(started.elapsed() >= std::time::Duration::from_secs(5));
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert!(attempts.len() >= 5, "attempts: {attempts:?}");
    assert_eq!(attempts.last().unwrap().status, "success");
    assert!(
        attempts[..attempts.len() - 1]
            .iter()
            .all(|attempt| attempt.status == "retry"),
        "attempts: {attempts:?}"
    );
    // A per-route override wins over the unlimited gateway setting: budget 1
    // fails after the very first attempt even though the gateway allows 0.
    // Reset the counter so the upstream fails again for the bounded request.
    failures.store(0, std::sync::atomic::Ordering::SeqCst);
    store
        .set_route_max_attempts(route.id, Some(1))
        .await
        .unwrap();
    assert_eq!(
        store
            .route_by_id(route.id)
            .await
            .unwrap()
            .unwrap()
            .max_attempts,
        Some(1)
    );
    let bounded = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{bounded}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    // One real attempt, then the budget check stops the walk before the second
    // leg. The extra row is request-level (no provider): it says the budget ran
    // out instead of blaming a channel that was never contacted.
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, "retry");
    assert!(attempts[0].provider_id.is_some());
    assert_eq!(attempts[1].provider_id, None);
    assert_eq!(attempts[1].status, "failed");
    let reason = attempts[1].error.as_deref().unwrap();
    assert!(reason.contains("attempt budget exhausted"), "{reason}");
    assert!(reason.contains("1 of 1"), "{reason}");
    // Clearing the override returns to the gateway's unlimited budget.
    store.set_route_max_attempts(route.id, None).await.unwrap();
    assert_eq!(
        store
            .route_by_id(route.id)
            .await
            .unwrap()
            .unwrap()
            .max_attempts,
        None
    );
    assert!(
        store
            .set_route_max_attempts(route.id, Some(65))
            .await
            .is_err()
    );
    assert!(
        store
            .set_route_max_attempts(route.id, Some(-1))
            .await
            .is_err()
    );
}

// Keep the TempDir alive in the caller while pooled connections use the files.
async fn store_with_two_candidates(
    db: &str,
    slow: SocketAddr,
    healthy: SocketAddr,
) -> (Store, String, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    let keys = KeyStore::testing();
    let mut ids = Vec::new();
    for (name, address) in [("slow", slow), ("healthy", healthy)] {
        ids.push(
            store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: format!("http://{address}"),
                        models: vec!["upstream-model".into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    "upstream-secret",
                    &[],
                    &keys,
                )
                .await
                .unwrap()
                .id,
        );
    }
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: ids[0],
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![
                (ids[0], "upstream-model".into()),
                (ids[1], "upstream-model".into()),
            ],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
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
        .unwrap()
        .plaintext;
    (store, key, directory)
}

/// One OpenAI provider per upstream, listed in the order given. The default
/// `priority` strategy keeps that order, so tests can rely on the walk.
async fn store_with_http_candidates(
    db: &str,
    upstreams: &[(&str, SocketAddr)],
) -> (Store, String, tempfile::TempDir, i64) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    let keys = KeyStore::testing();
    let mut ids = Vec::new();
    for (name, address) in upstreams {
        ids.push(
            store
                .create_provider(
                    NewProvider {
                        name: (*name).into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: format!("http://{address}"),
                        models: vec!["upstream-model".into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    "upstream-secret",
                    &[],
                    &keys,
                )
                .await
                .unwrap()
                .id,
        );
    }
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: ids[0],
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: ids
                .iter()
                .map(|id| (*id, "upstream-model".to_string()))
                .collect(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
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
        .unwrap()
        .plaintext;
    (store, key, directory, route.id)
}

#[tokio::test]
async fn responses_encoding_rejection_preserves_chat_budget_and_stop() {
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = hits.clone();
    let up = serve(Router::new().route(
        "/v1/chat/completions",
        post(move |axum::Json(body): axum::Json<Value>| {
            let seen = seen.clone();
            async move {
                assert_eq!(body["stop"], json!(["END"]));
                seen.fetch_add(1, Ordering::SeqCst);
                axum::Json(chat_reply())
            }
        }),
    ))
    .await;
    let (store, key, dir, _) = store_with_http_candidates("encoding.db", &[("first", up)]).await;
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        dir.path().join("encoding.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE providers SET protocol='openai-responses'")
        .execute(&db)
        .await
        .unwrap();
    for budget in [1, 2] {
        store
            .set_setting("max_attempts", &json!(budget))
            .await
            .unwrap();
        let address = serve(app(AppState::for_testing(store.clone()).await)).await;
        let result = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(&key)
            .json(
                &json!({"model":"chat","stop":["END"],"messages":[{"role":"user","content":"hi"}]}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), 200);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn unlimited_skips_unrelated_cooldowns_for_both_routers() {
    let up = status_upstream(400).await;
    let (store, key, _dir, _) = store_with_http_candidates("cooldowns.db", &[("a", up)]).await;
    let id = store.providers().await.unwrap()[0].id;
    let credential = store.provider_keys(id).await.unwrap()[0].id;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.key_health.lock().await.cooldowns.insert(
        credential,
        chrono::Utc::now() + chrono::Duration::seconds(60),
    );
    let address = serve(app(state)).await;
    store
        .set_provider_key_models(id, credential, Some(&["elsewhere".to_owned()]))
        .await
        .unwrap();
    for endpoint in ["chat/completions", "embeddings"] {
        let result = reqwest::Client::new()
            .post(format!("http://{address}/v1/{endpoint}"))
            .bearer_auth(&key)
            .timeout(std::time::Duration::from_secs(3))
            .json(&json!({"model":"chat","input":"hi","messages":[{"role":"user","content":"hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(result.status(), 503);
    }
}

#[tokio::test]
async fn stream_failover_uses_distinct_attempt_and_request_clocks() {
    let slow = serve(Router::new().fallback(post(|| async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    })))
    .await;
    let fast = serve(Router::new().fallback(post(||async {
        ([("content-type","text/event-stream")], "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
    }))).await;
    let (store, key, _dir, _) =
        store_with_http_candidates("stream-time.db", &[("slow", slow), ("fast", fast)]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let body = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(body.contains("ok"), "{body}");
    let record = store.requests().await.unwrap().remove(0);
    let attempts = store.attempts(&record.id).await.unwrap();
    assert_eq!(attempts.len(), 3);
    let prior = attempts[0].latency_ms + attempts[1].latency_ms;
    assert!(record.first_byte_ms.unwrap() >= prior);
    assert!(record.latency_ms + 1 >= prior + attempts[2].latency_ms);
}

/// An upstream answering every request with one HTTP status.
async fn status_upstream(status: u16) -> SocketAddr {
    serve(Router::new().fallback(post(move || async move {
        (
            axum::http::StatusCode::from_u16(status).unwrap(),
            axum::Json(json!({"error":{"message":format!("upstream {status}")}})),
        )
            .into_response()
    })))
    .await
}

/// Same, but counts requests and answers 200 with a chat reply, so a test can
/// prove whether an upstream was contacted at all.
async fn counted_upstream(status: u16, hits: Arc<AtomicUsize>) -> SocketAddr {
    serve(Router::new().fallback(post(move || {
        let hits = hits.clone();
        async move {
            hits.fetch_add(1, Ordering::SeqCst);
            if status == 200 {
                axum::Json(chat_reply()).into_response()
            } else {
                (
                    axum::http::StatusCode::from_u16(status).unwrap(),
                    axum::Json(json!({"error":{"message":format!("upstream {status}")}})),
                )
                    .into_response()
            }
        }
    })))
    .await
}

#[tokio::test]
async fn configured_first_byte_timeout_fails_over_to_the_next_candidate() {
    // The slow upstream never returns headers within the configured 1s budget.
    let slow = serve(Router::new().fallback(post(|| async {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        axum::Json(chat_reply())
    })))
    .await;
    let healthy = serve(Router::new().fallback(post(|| async { axum::Json(chat_reply()) }))).await;
    let (store, key, _directory) = store_with_two_candidates("first-byte.db", slow, healthy).await;
    store
        .set_setting("first_byte_timeout_seconds", &json!(1))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    // The timed-out key enters the 60s cooldown, so the slow provider's second
    // leg has no eligible key: the skip is now logged with its reason, then
    // the healthy candidate succeeds.
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0].status, "retry");
    assert!(
        attempts[1]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("no eligible provider key"),
        "{:?}",
        attempts[1].error
    );
    assert!(
        attempts[0]
            .error
            .as_deref()
            .unwrap()
            .contains("upstream timed out"),
        "{:?}",
        attempts[0].error
    );
    assert!(attempts[0].latency_ms < 5_000);
    assert_eq!(attempts[2].status, "success");
}

#[tokio::test]
async fn configured_stream_idle_timeout_fails_a_stalled_sse_stream() {
    // One delta, then silence: the 1s idle budget must terminate the stream
    // instead of the former fixed 60s wait, and the request is recorded failed.
    let stalled = serve(Router::new().fallback(post(|| async {
        let stream = async_stream::stream! {
            yield Ok::<_, std::io::Error>("data: {\"id\":\"chat_1\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n");
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        };
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from_stream(stream))
            .unwrap()
    })))
    .await;
    let healthy = serve(Router::new().fallback(post(|| async { axum::Json(chat_reply()) }))).await;
    let (store, key, _directory) =
        store_with_two_candidates("stream-idle.db", stalled, healthy).await;
    store
        .set_setting("stream_idle_timeout_seconds", &json!(1))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}],"stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("partial"), "{text}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "idle timeout did not terminate the stalled stream: {:?}",
        started.elapsed()
    );
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "failed");
}

#[tokio::test]
async fn long_streams_survive_beyond_the_first_byte_budget() {
    // Regression: a total reqwest timeout used to bound the whole SSE body,
    // cutting streams longer than the header budget. Gaps stay under the idle
    // budget, so a stream spanning several seconds must complete intact.
    let slow_stream = serve(Router::new().fallback(post(|| async {
        let stream = async_stream::stream! {
            yield Ok::<_, std::io::Error>("data: {\"id\":\"chat_1\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"one\"}}]}\n\n");
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            yield Ok::<_, std::io::Error>("data: {\"id\":\"chat_1\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"two\"}}]}\n\n");
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            yield Ok::<_, std::io::Error>("data: {\"id\":\"chat_1\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":2,\"completion_tokens\":1}}\n\n");
            yield Ok::<_, std::io::Error>("data: [DONE]\n\n");
        };
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from_stream(stream))
            .unwrap()
    })))
    .await;
    let healthy = serve(Router::new().fallback(post(|| async { axum::Json(chat_reply()) }))).await;
    let (store, key, _directory) =
        store_with_two_candidates("long-stream.db", slow_stream, healthy).await;
    store
        .set_setting("first_byte_timeout_seconds", &json!(1))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}],"stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("one") && text.contains("two"), "{text}");
    assert!(text.contains("[DONE]"), "{text}");
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
}

/// M1: unlimited mode (max_attempts=0) must terminate when a whole round
/// produced only NON-retryable outcomes (every candidate/endpoint 404/405/501).
/// Without the per-round retryable flag the outer loop would sleep 5 s and
/// repeat forever against an upstream that can never serve the model.
#[tokio::test]
async fn unlimited_mode_terminates_on_an_all_unsupported_round() {
    let not_found = serve(Router::new().fallback(post(|| async {
        (
            axum::http::StatusCode::NOT_FOUND,
            axum::Json(json!({"error":{"message":"model not found"}})),
        )
            .into_response()
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("unsupported.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "gone".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{not_found}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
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
        .unwrap()
        .plaintext;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state)).await;
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    // One round only: the two OpenAI legs (Chat + Responses) both 404, then
    // the terminal break — never the 5 s inter-round sleep of unlimited retry.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "an all-unsupported round must terminate immediately, took {:?}",
        started.elapsed()
    );
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 2, "both legs tried once: {attempts:?}");
    assert!(attempts.iter().all(|a| a.status == "retry"));
    assert_eq!(requests[0].status, "failed");
}

#[tokio::test]
async fn candidate_without_an_eligible_key_fails_over_and_logs_the_skip() {
    // Regression: a candidate whose only key does not serve the model used to
    // be skipped silently — the request log showed no hop and the console
    // looked like the router never considered the other candidate.
    let healthy = serve(Router::new().fallback(post(|| async { axum::Json(chat_reply()) }))).await;
    let dead = serve(Router::new().fallback(post(|| async {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error":{"message":"never reached"}})),
        )
            .into_response()
    })))
    .await;
    let (store, key, _directory) = store_with_two_candidates("skip.db", dead, healthy).await;
    // Scope the first (dead) provider's only key to a different model: no key
    // of this candidate can serve "chat".
    let providers = store.providers().await.unwrap();
    let dead_provider = providers.iter().find(|p| p.name == "slow").unwrap();
    let dead_key = store.provider_keys(dead_provider.id).await.unwrap()[0].id;
    store
        .set_provider_key_models(dead_provider.id, dead_key, Some(&["other-model".into()]))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    // Two skipped legs (Chat + Responses) of the dead candidate, then the
    // healthy success: the skip is visible with its reason.
    let skipped: Vec<_> = attempts
        .iter()
        .filter(|a| {
            a.error
                .as_deref()
                .unwrap_or("")
                .contains("no eligible provider key")
        })
        .collect();
    assert_eq!(skipped.len(), 2, "both legs logged: {attempts:?}");
    assert!(skipped.iter().all(|a| a.status == "failed"));
    assert_eq!(attempts.last().unwrap().status, "success");
}

/// A client-visible rejection (400/422), an overload (529) and an auth
/// rejection (403) all describe one candidate/endpoint pair. They must hand
/// the request to the next candidate instead of ending it after the first
/// provider with a bare 502.
#[tokio::test]
async fn terminal_http_responses_advance_to_a_later_candidate() {
    let bad_request = status_upstream(400).await;
    let unprocessable = status_upstream(422).await;
    let overloaded = status_upstream(529).await;
    let forbidden = status_upstream(403).await;
    let healthy_hits = Arc::new(AtomicUsize::new(0));
    let healthy = counted_upstream(200, healthy_hits.clone()).await;
    let (store, key, _directory, route) = store_with_http_candidates(
        "terminal-failover.db",
        &[
            ("bad-request", bad_request),
            ("unprocessable", unprocessable),
            ("overloaded", overloaded),
            ("forbidden", forbidden),
            ("healthy", healthy),
        ],
    )
    .await;
    // Two OpenAI legs per failing candidate (Chat then Responses): four failed
    // candidates consume 8 attempts, the healthy candidate's first leg is 9.
    store.set_route_max_attempts(route, Some(9)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    assert_eq!(healthy_hits.load(Ordering::SeqCst), 1);
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.last().unwrap().status, "success");
    let errors: Vec<&str> = attempts
        .iter()
        .filter_map(|attempt| attempt.error.as_deref())
        .collect();
    for status in ["400", "422", "529", "403"] {
        let seen = errors
            .iter()
            .filter(|error| error.contains(&format!("upstream HTTP {status}")))
            .count();
        assert_eq!(seen, 2, "both legs of the {status} candidate: {attempts:?}");
    }
    // Every row belongs to a real candidate; the budget was not why the walk
    // moved on.
    assert!(attempts.iter().all(|attempt| attempt.provider_id.is_some()));
}

/// 400 and 422 are deterministic for their pair, so they still advance under a
/// finite attempt budget instead of failing the request at the first provider.
#[tokio::test]
async fn terminal_400_and_422_advance_within_a_finite_budget() {
    let bad_request = status_upstream(400).await;
    let unprocessable = status_upstream(422).await;
    let healthy_hits = Arc::new(AtomicUsize::new(0));
    let healthy = counted_upstream(200, healthy_hits.clone()).await;
    let (store, key, _directory, route) = store_with_http_candidates(
        "terminal-finite.db",
        &[
            ("bad-request", bad_request),
            ("unprocessable", unprocessable),
            ("healthy", healthy),
        ],
    )
    .await;
    // 2 attempts for the 400 provider + 2 for the 422 provider + 1 success.
    store.set_route_max_attempts(route, Some(5)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    assert_eq!(healthy_hits.load(Ordering::SeqCst), 1);
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.last().unwrap().status, "success");
    let errors: Vec<&str> = attempts
        .iter()
        .filter_map(|attempt| attempt.error.as_deref())
        .collect();
    assert_eq!(
        errors
            .iter()
            .filter(|error| error.contains("upstream HTTP 400"))
            .count(),
        2
    );
    assert_eq!(
        errors
            .iter()
            .filter(|error| error.contains("upstream HTTP 422"))
            .count(),
        2
    );
}

/// An explicit low limit must stop the walk, never silently probe a healthy
/// later candidate, and the persisted reason must disclose the budget rather
/// than blaming a channel.
#[tokio::test]
async fn explicit_low_budget_stops_before_a_healthy_candidate() {
    let failing_hits = Arc::new(AtomicUsize::new(0));
    let healthy_hits = Arc::new(AtomicUsize::new(0));
    let failing = counted_upstream(500, failing_hits.clone()).await;
    let healthy = counted_upstream(200, healthy_hits.clone()).await;
    let (store, key, _directory, route) = store_with_http_candidates(
        "budget-stop.db",
        &[("failing", failing), ("healthy", healthy)],
    )
    .await;
    store.set_route_max_attempts(route, Some(1)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let failure = response.json::<Value>().await.unwrap();
    let message = failure["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("attempt budget exhausted"),
        "the response must name the budget, not a channel set: {message}"
    );
    assert_eq!(failing_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        healthy_hits.load(Ordering::SeqCst),
        0,
        "a healthy later candidate must not be contacted past the budget"
    );
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "failed");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, "retry");
    assert!(attempts[0].provider_id.is_some());
    // Request-level row: no provider is blamed and no key/secret is present.
    assert_eq!(attempts[1].provider_id, None);
    assert_eq!(attempts[1].provider_key_id, None);
    assert_eq!(attempts[1].status, "failed");
    let reason = attempts[1].error.as_deref().unwrap();
    assert!(reason.contains("attempt budget exhausted"), "{reason}");
    assert!(reason.contains("1 of 1"), "{reason}");
    assert!(reason.contains("1 candidate(s) were not tried"), "{reason}");

    // Exhausting the budget exactly between candidates must still count the
    // untouched current candidate, not claim it was partially attempted.
    store.set_route_max_attempts(route, Some(2)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let failure = response.json::<Value>().await.unwrap();
    let message = failure["error"]["message"].as_str().unwrap();
    assert!(message.contains("2 of 2"), "{message}");
    assert!(
        message.contains("1 candidate(s) were not tried"),
        "{message}"
    );
    assert_eq!(failing_hits.load(Ordering::SeqCst), 3);
    assert_eq!(healthy_hits.load(Ordering::SeqCst), 0);
}

/// Unlimited mode (0) must still end after one all-terminal round: 400/422
/// never justify another round, so no 5s sleep and no repeated walk.
#[tokio::test]
async fn unlimited_mode_ends_after_one_all_terminal_round() {
    let bad_request = status_upstream(400).await;
    let unprocessable = status_upstream(422).await;
    let (store, key, _directory, _route) = store_with_http_candidates(
        "unlimited-terminal.db",
        &[
            ("bad-request", bad_request),
            ("unprocessable", unprocessable),
        ],
    )
    .await;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "an all-terminal round must not wait for the next round, took {:?}",
        started.elapsed()
    );
    let failure = response.json::<Value>().await.unwrap();
    let message = failure["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("upstream attempt(s) failed"),
        "the failure must report the attempts, not unavailable channels: {message}"
    );
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "failed");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 4, "two legs per candidate: {attempts:?}");
    let statuses: Vec<_> = attempts
        .iter()
        .map(|attempt| attempt.status.as_str())
        .collect();
    assert_eq!(statuses, ["retry", "retry", "retry", "failed"]);
    assert!(attempts.iter().all(|attempt| attempt.provider_id.is_some()));
}

/// 529 means "overloaded right now", so a bounded run must not burn its last
/// candidate on it: unlimited mode retries after the inter-round pause.
#[tokio::test]
async fn unlimited_mode_retries_a_529_overload_round() {
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let overloaded = serve(Router::new().fallback(post(move || {
        let counter = counter.clone();
        async move {
            if counter.fetch_add(1, Ordering::SeqCst) < 2 {
                (
                    axum::http::StatusCode::from_u16(529).unwrap(),
                    axum::Json(json!({"type":"error","error":{"type":"overloaded_error"}})),
                )
                    .into_response()
            } else {
                axum::Json(chat_reply()).into_response()
            }
        }
    })))
    .await;
    let (store, key, _directory, _route) =
        store_with_http_candidates("unlimited-529.db", &[("overloaded", overloaded)]).await;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let started = std::time::Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    assert!(
        started.elapsed() >= std::time::Duration::from_secs(5),
        "the 529 round must pause before retrying, took {:?}",
        started.elapsed()
    );
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    let statuses: Vec<_> = attempts
        .iter()
        .map(|attempt| attempt.status.as_str())
        .collect();
    assert_eq!(statuses, ["retry", "retry", "success"]);
}

#[tokio::test]
async fn inference_json_accepts_more_than_the_extractor_default_but_enforces_the_outer_cap() {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("body-limit.db"))
        .await
        .unwrap();
    let router = app(AppState::for_testing(store).await).layer(axum::Extension(
        axum::extract::ConnectInfo("127.0.0.1:12345".parse::<SocketAddr>().unwrap()),
    ));
    let payload =
        json!({"model":"chat","messages":[{"role":"user","content":"x".repeat(3 * 1024 * 1024)}]})
            .to_string();
    for path in [
        "/v1/chat/completions",
        "/v1/responses",
        "/v1/messages",
        "/v1beta/models/chat:generateContent",
        "/v1/models/chat:generateContent",
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header("content-type", "application/json")
                    .header("anthropic-version", "2023-06-01")
                    .body(Body::from(payload.clone()))
                    .unwrap(),
            )
            .await
            .unwrap();
        // Missing credentials must reach authentication, not fail JSON extraction.
        assert_eq!(response.status(), 401, "{path}");
        let response = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header("content-type", "application/json")
                    .header("content-length", (513 * 1024 * 1024).to_string())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), 413, "{path}");
    }
}
