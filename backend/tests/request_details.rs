//! Rich request observation: client IP, first-byte latency, cached/reasoning
//! token detail, and opt-in request/response bodies (`log_bodies`, default off).
use axum::{Router, routing::any};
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

/// OpenAI-compatible upstream: JSON replies carry cached/reasoning usage
/// detail; `stream:true` answers with SSE chunks carrying the same detail.
async fn upstream() -> SocketAddr {
    let handler = |request: axum::extract::Request| async move {
        let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
        let model = value["model"].as_str().unwrap_or("gpt-test");
        let usage = json!({
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 80},
            "completion_tokens_details": {"reasoning_tokens": 7}
        });
        if value["stream"].as_bool() == Some(true) {
            let frames = format!(
                "data: {}\n\ndata: {}\n\ndata: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"id":"chat_s","model":model,"choices":[{"index":0,"delta":{"role":"assistant","content":""},"finish_reason":null}]}),
                json!({"id":"chat_s","model":model,"choices":[{"index":0,"delta":{"content":"streamed reply"},"finish_reason":null}]}),
                json!({"id":"chat_s","model":model,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                json!({"id":"chat_s","model":model,"choices":[],"usage":usage}),
            );
            return axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(frames))
                .unwrap();
        }
        axum::response::Json(json!({
            "id":"chat_1","model":model,
            "choices":[{"index":0,"message":{"role":"assistant","content":"detailed reply"},"finish_reason":"stop"}],
            "usage":usage
        }))
        .into_response()
    };
    use axum::response::IntoResponse;
    serve(Router::new().fallback(any(handler))).await
}

// Keep the TempDir alive in the caller: dropping it deletes the SQLite files
// while pooled connections still reference them (disk I/O errors on Linux).
async fn seeded(db: &str, address: SocketAddr) -> (Store, String, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    let keys = KeyStore::testing();
    store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{address}/v1"),
                models: vec!["gpt-test".into()],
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
            slug: "gpt-test".into(),
            name: "gpt-test".into(),
            description: String::new(),
            patterns: vec!["gpt-test".into()],
            provider_id: 1,
            model: "gpt-test".into(),
            is_default: false,
            list_members: true,
            candidates: vec![],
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

async fn gateway(store: &Store) -> SocketAddr {
    serve(app(AppState::for_testing(store.clone()).await)).await
}

async fn chat(address: SocketAddr, key: &str, stream: bool, prompt: &str) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"gpt-test","stream":stream,"messages":[{"role":"user","content":prompt}]}))
        .send()
        .await
        .unwrap()
}

async fn admin_cookie(client: &reqwest::Client, address: SocketAddr, store: &Store) -> String {
    let url = |path: &str| format!("http://{address}{path}");
    let bootstrap = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":AppState::for_testing(store.clone()).await.bootstrap_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn records_ip_first_byte_and_token_details_without_bodies_by_default() {
    let upstream = upstream().await;
    let (store, key, _directory) = seeded("details-default.db", upstream).await;
    let address = gateway(&store).await;
    let response = chat(address, &key, false, "hi").await;
    assert_eq!(response.status(), 200);
    let requests = store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let record = &requests[0];
    assert_eq!(record.status, "success");
    assert_eq!(record.requested_model, "gpt-test");
    assert!(record.errors.is_empty());
    assert_eq!(record.client_ip.as_deref(), Some("127.0.0.1"));
    assert!(record.first_byte_ms.is_some_and(|ms| ms >= 0));
    assert!(
        record.latency_ms > 0 && record.latency_ms >= record.first_byte_ms.unwrap(),
        "latency {} first_byte {:?}",
        record.latency_ms,
        record.first_byte_ms
    );
    assert_eq!(record.cached_tokens, 80);
    assert_eq!(record.reasoning_tokens, 7);
    assert_eq!(record.input_tokens, 100);
    assert_eq!(record.output_tokens, 20);
    assert!(!record.has_body);
    assert!(store.request_bodies(&record.id).await.unwrap().is_none());

    let client = reqwest::Client::new();
    let cookie = admin_cookie(&client, address, &store).await;
    let bodies = client
        .get(format!(
            "http://{address}/api/v1/requests/{}/bodies",
            record.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bodies.status(), 404);
}

#[tokio::test]
async fn failed_requests_keep_the_requested_model_and_all_attempt_errors() {
    // Upstream that always answers 529: 529 is a recoverable overload status,
    // so the bounded round walks both legs and then fails the request (503)
    // without a successful attempt to resolve the stored model from. Both legs
    // fail with DISTINCT endpoint labels, so both errors show on the one row.
    let upstream = serve(Router::new().fallback(any(|| async {
        axum::response::Response::builder()
            .status(529)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                r#"{"error":{"type":"overloaded_error","message":"Model capacity exhausted (key: upstream-secret)"},"debug":"not part of the message"}"#,
            ))
            .unwrap()
    })))
    .await;
    let (store, key, _directory) = seeded("details-failed.db", upstream).await;
    let address = gateway(&store).await;
    let response = chat(address, &key, false, "hi").await;
    assert_eq!(response.status(), 503);
    let requests = store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let record = &requests[0];
    assert_eq!(record.status, "failed");
    assert_eq!(record.requested_model, "gpt-test");
    assert_eq!(record.errors.len(), 2, "errors were {:?}", record.errors);
    assert!(
        record.errors.iter().all(|error| error.contains("529")),
        "errors were {:?}",
        record.errors
    );
    assert!(
        record
            .errors
            .iter()
            .all(|error| !error.contains("capacity exhausted"))
    );

    store.set_setting("log_bodies", &json!(true)).await.unwrap();
    let address = gateway(&store).await;
    let response = chat(address, &key, true, "hi").await;
    assert_eq!(response.status(), 503);
    let request_id = store
        .requests()
        .await
        .unwrap()
        .into_iter()
        .find(|request| request.has_body)
        .unwrap()
        .id;
    let client = reqwest::Client::new();
    let cookie = admin_cookie(&client, address, &store).await;
    let attempts: Value = client
        .get(format!(
            "http://{address}/api/v1/requests/{request_id}/attempts"
        ))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let attempts = attempts.as_array().unwrap();
    assert_eq!(attempts.len(), 2);
    for attempt in attempts {
        let error = attempt["error"].as_str().unwrap();
        assert!(error.starts_with("upstream HTTP 529"), "{error}");
        assert!(
            error.ends_with("\nModel capacity exhausted (key: [redacted])"),
            "{error}"
        );
    }
}

#[tokio::test]
async fn exhausted_budget_reports_the_last_attempt_error_instead_of_an_empty_one() {
    // Single candidate: responses leg 500 + chat leg 500 + responses leg again
    // exhausts the default 3-attempt budget, so every attempt is a `retry` and
    // the loop falls through to the no-candidate error. The record must still
    // disclose an upstream error, not a blank one.
    let upstream = serve(Router::new().fallback(any(|| async {
        axum::response::Response::builder()
            .status(500)
            .header("content-type", "application/json")
            .body(axum::body::Body::from(r#"{"error":"boom"}"#))
            .unwrap()
    })))
    .await;
    let (store, key, _directory) = seeded("details-exhausted.db", upstream).await;
    let address = gateway(&store).await;
    let response = chat(address, &key, false, "hi").await;
    assert_eq!(response.status(), 503);
    let record = store.requests().await.unwrap().remove(0);
    assert_eq!(record.status, "failed");
    assert_eq!(record.requested_model, "gpt-test");
    assert!(!record.errors.is_empty(), "errors were empty");
    assert!(
        record.errors.iter().any(|error| error.contains("500")),
        "errors were {:?}",
        record.errors
    );
}

#[tokio::test]
async fn stores_json_bodies_when_enabled_and_stops_when_disabled() {
    let upstream = upstream().await;
    let (store, key, _directory) = seeded("details-bodies.db", upstream).await;
    store.set_setting("log_bodies", &json!(true)).await.unwrap();
    let address = gateway(&store).await;
    let response = chat(address, &key, false, "secret prompt").await;
    assert_eq!(response.status(), 200);
    let record = store.requests().await.unwrap().remove(0);
    assert!(record.has_body);
    let (request_body, response_body) = store.request_bodies(&record.id).await.unwrap().unwrap();
    assert!(request_body.contains("secret prompt"));
    let response_value: Value = serde_json::from_str(&response_body.unwrap()).unwrap();
    assert_eq!(
        response_value["choices"][0]["message"]["content"],
        "detailed reply"
    );

    let client = reqwest::Client::new();
    let cookie = admin_cookie(&client, address, &store).await;
    let bodies = client
        .get(format!(
            "http://{address}/api/v1/requests/{}/bodies",
            record.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bodies.status(), 200);
    let bodies: Value = bodies.json().await.unwrap();
    assert!(
        bodies["request_body"]
            .as_str()
            .unwrap()
            .contains("secret prompt")
    );
    assert!(
        bodies["response_body"]
            .as_str()
            .unwrap()
            .contains("detailed reply")
    );

    // Disabling via the management API stops new captures; history is kept.
    let update = client
        .post(format!("http://{address}/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"log_bodies": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(update.status(), 200);
    let response = chat(address, &key, false, "later prompt").await;
    assert_eq!(response.status(), 200);
    let requests = store.requests().await.unwrap();
    let latest = &requests[0];
    assert!(!latest.has_body);
    assert!(store.request_bodies(&record.id).await.unwrap().is_some());

    // Clearing history removes bodies through the cascade.
    store.clear_requests().await.unwrap();
    assert!(store.request_bodies(&record.id).await.unwrap().is_none());
}

#[tokio::test]
async fn streams_record_token_details_and_reconstructed_response_body() {
    let upstream = upstream().await;
    let (store, key, _directory) = seeded("details-stream.db", upstream).await;
    store.set_setting("log_bodies", &json!(true)).await.unwrap();
    let address = gateway(&store).await;
    let response = chat(address, &key, true, "streamed prompt").await;
    assert_eq!(response.status(), 200);
    let text = response.text().await.unwrap();
    assert!(text.contains("streamed reply"));
    let record = store.requests().await.unwrap().remove(0);
    assert_eq!(record.status, "success");
    assert_eq!(record.input_tokens, 100);
    assert_eq!(record.output_tokens, 20);
    assert_eq!(record.cached_tokens, 80);
    assert_eq!(record.reasoning_tokens, 7);
    assert_eq!(record.client_ip.as_deref(), Some("127.0.0.1"));
    assert!(record.first_byte_ms.is_some());
    assert!(record.latency_ms > 0);
    assert!(record.has_body);
    let (request_body, response_body) = store.request_bodies(&record.id).await.unwrap().unwrap();
    assert!(request_body.contains("streamed prompt"));
    let response_value: Value = serde_json::from_str(&response_body.unwrap()).unwrap();
    assert_eq!(
        response_value["choices"][0]["message"]["content"],
        "streamed reply"
    );
}

#[tokio::test]
async fn cached_tokens_bill_at_the_cache_read_price_for_json_and_streams() {
    let upstream = upstream().await;
    let (store, key, _directory) = seeded("details-cache-cost.db", upstream).await;
    // $1/M input, $2/M output, $0.10/M cache read; usage is 100 input
    // (80 cached) + 20 output → 20×1 + 80×0.1 + 20×2 = 68 micros.
    store
        .set_model_price(1, "gpt-test", 1_000_000, 2_000_000, 100_000, 0)
        .await
        .unwrap();
    let address = gateway(&store).await;
    let response = chat(address, &key, false, "json cost").await;
    assert_eq!(response.status(), 200);
    let record = store.requests().await.unwrap().remove(0);
    assert_eq!(record.cached_tokens, 80);
    assert_eq!(record.cost_micros, 68);
    let response = chat(address, &key, true, "stream cost").await;
    assert_eq!(response.status(), 200);
    let _ = response.text().await.unwrap();
    let record = store.requests().await.unwrap().remove(0);
    assert_eq!(record.status, "success");
    assert_eq!(record.cached_tokens, 80);
    assert_eq!(record.cost_micros, 68);
}

/// Anthropic upstream reports input_tokens EXCLUDING cache reads; the
/// cached count must bill at the cache price without being subtracted.
#[tokio::test]
async fn anthropic_split_usage_bills_cache_reads_separately() {
    let usage = json!({"input_tokens": 20, "output_tokens": 20, "cache_read_input_tokens": 80});
    let handler = move |request: axum::extract::Request| {
        let usage = usage.clone();
        async move {
            let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
            if value["stream"].as_bool() == Some(true) {
                let frames = format!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"model\":\"claude-test\",\"usage\":{}}}}}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"hi\"}}}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":20}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                    usage
                );
                return axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(frames))
                    .unwrap();
            }
            axum::response::Json(json!({
                "id":"msg_1","model":"claude-test","type":"message","role":"assistant",
                "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn",
                "usage":usage
            }))
            .into_response()
        }
    };
    use axum::response::IntoResponse;
    let upstream = serve(Router::new().fallback(any(handler))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("anthropic-cache-cost.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "anthropic".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: format!("http://{upstream}"),
                models: vec!["claude-test".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "claude-test".into(),
            name: "claude-test".into(),
            description: String::new(),
            patterns: vec!["claude-test".into()],
            provider_id: provider.id,
            model: "claude-test".into(),
            is_default: false,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    // 20 uncached×$1/M + 80 cached×$0.10/M + 20 output×$2/M = 68 micros.
    store
        .set_model_price(provider.id, "claude-test", 1_000_000, 2_000_000, 100_000, 0)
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
    let address = gateway(&store).await;
    for stream in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(&key)
            .json(&json!({"model":"claude-test","stream":stream,"messages":[{"role":"user","content":"anthropic cost"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let _ = response.text().await.unwrap();
        let record = store.requests().await.unwrap().remove(0);
        assert_eq!(record.status, "success");
        // Normalized inclusive input: 20 raw + 80 cache reads.
        assert_eq!(record.input_tokens, 100);
        assert_eq!(record.cached_tokens, 80);
        assert_eq!(record.cost_micros, 68, "stream={stream}");
    }
}

/// Anthropic cache-creation tokens are folded into the normalized input and
/// bill at the configured cache-write price (unset = input price).
#[tokio::test]
async fn anthropic_cache_creation_tokens_bill_at_the_cache_write_price() {
    let usage = json!({
        "input_tokens": 20, "output_tokens": 20,
        "cache_read_input_tokens": 80, "cache_creation_input_tokens": 40
    });
    let handler = move |request: axum::extract::Request| {
        let usage = usage.clone();
        async move {
            let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap_or(json!({}));
            if value["stream"].as_bool() == Some(true) {
                let frames = format!(
                    "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"model\":\"claude-test\",\"usage\":{}}}}}\n\nevent: content_block_delta\ndata: {{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"hi\"}}}}\n\nevent: message_delta\ndata: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"output_tokens\":20}}}}\n\nevent: message_stop\ndata: {{\"type\":\"message_stop\"}}\n\n",
                    usage
                );
                return axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(frames))
                    .unwrap();
            }
            axum::response::Json(json!({
                "id":"msg_1","model":"claude-test","type":"message","role":"assistant",
                "content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn",
                "usage":usage
            }))
            .into_response()
        }
    };
    use axum::response::IntoResponse;
    let upstream = serve(Router::new().fallback(any(handler))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("anthropic-cache-write.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "anthropic".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: format!("http://{upstream}"),
                models: vec!["claude-test".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "claude-test".into(),
            name: "claude-test".into(),
            description: String::new(),
            patterns: vec!["claude-test".into()],
            provider_id: provider.id,
            model: "claude-test".into(),
            is_default: false,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    // $1/M input, $2/M output, $0.10/M cache read, $1.25/M cache write:
    // 20×1 + 80×0.1 + 40×1.25 + 20×2 = 118 micros.
    store
        .set_model_price(
            provider.id,
            "claude-test",
            1_000_000,
            2_000_000,
            100_000,
            1_250_000,
        )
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
    let address = gateway(&store).await;
    for stream in [false, true] {
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(&key)
            .json(&json!({"model":"claude-test","stream":stream,"messages":[{"role":"user","content":"cache write"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let _ = response.text().await.unwrap();
        let record = store.requests().await.unwrap().remove(0);
        assert_eq!(record.status, "success");
        // Normalized inclusive input: 20 raw + 80 cache reads + 40 cache writes.
        assert_eq!(record.input_tokens, 140);
        assert_eq!(record.cached_tokens, 80);
        assert_eq!(record.cache_write_tokens, 40, "stream={stream}");
        assert_eq!(record.cost_micros, 118, "stream={stream}");
    }
}
