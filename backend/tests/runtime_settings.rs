use axum::{Router, response::IntoResponse, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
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
    snapshots.refresh(&store).await.unwrap();
    let configured = snapshots.get();
    assert_eq!(configured.max_attempts, 64);
    assert_eq!(configured.connect_timeout_seconds, 60);
    assert_eq!(configured.first_byte_timeout_seconds, 600);
    assert_eq!(configured.stream_idle_timeout_seconds, 600);
    assert_eq!(configured.retry_after_cap_seconds, 60);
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
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "retry");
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
