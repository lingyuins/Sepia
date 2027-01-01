use axum::{Router, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::json;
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
async fn provider(
    store: &Store,
    name: &str,
    protocol: ProviderProtocol,
    address: SocketAddr,
) -> i64 {
    let endpoint = if protocol == ProviderProtocol::Gemini {
        format!("http://{address}/v1beta")
    } else {
        format!("http://{address}")
    };
    store
        .create_provider(
            NewProvider {
                name: name.into(),
                protocol,
                endpoint,
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap()
        .id
}
#[tokio::test]
async fn failed_first_candidate_fails_over_and_records_attempts() {
    let failed = serve(Router::new().fallback(post(|| async {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    })))
    .await;
    let success = serve(Router::new().fallback(post(|| async { axum::Json(json!({"id":"msg_1","model":"upstream-model","content":[{"type":"text","text":"recovered"}],"stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":1}})) }))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("failover.db"))
        .await
        .unwrap();
    let first = provider(&store, "failing", ProviderProtocol::OpenAI, failed).await;
    let second = provider(&store, "recovery", ProviderProtocol::Anthropic, success).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: first,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![
                (first, "upstream-model".into()),
                (second, "upstream-model".into()),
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
        response.json::<serde_json::Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    // A recovered retry must not leave an error label on the 200 OK row.
    assert!(requests[0].errors.is_empty(), "{:?}", requests[0].errors);
    assert_eq!(requests[0].route.as_deref(), Some("chat"));
    assert_eq!(requests[0].model, "upstream-model");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0].status, "retry");
    assert_eq!(attempts[1].status, "retry");
    assert_eq!(attempts[2].status, "success");
}

#[tokio::test]
async fn stream_body_disconnect_before_output_fails_over() {
    let failed = serve(Router::new().fallback(post(|| async {
        let chunks = async_stream::stream! {
            yield Ok(": connected\n\n");
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            yield Err(std::io::Error::other("upstream disconnected"));
        };
        (
            [("content-type", "text/event-stream")],
            axum::body::Body::from_stream(chunks),
        )
    })))
    .await;
    let success = serve(Router::new().fallback(post(|| async {
        (
            [("content-type", "text/event-stream")],
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("stream-retry.db"))
        .await
        .unwrap();
    let first = provider(&store, "broken", ProviderProtocol::OpenAI, failed).await;
    let second = provider(&store, "working", ProviderProtocol::OpenAI, success).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: first,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![
                (first, "upstream-model".into()),
                (second, "upstream-model".into()),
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
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key.plaintext)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("recovered"), "{body}");
    assert!(!body.contains("server_error"), "{body}");
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.first().unwrap().status, "retry");
    assert_eq!(attempts.last().unwrap().status, "success");
}

#[tokio::test]
async fn whitespace_only_prefix_is_replayed_before_stream_text() {
    let upstream = serve(Router::new().fallback(post(|| async {
        (
            [("content-type", "text/event-stream")],
            "data: {\"choices\":[{\"delta\":{\"content\":\"\\n    \"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"return x\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("stream-prefix.db"))
        .await
        .unwrap();
    let provider = provider(&store, "prefix", ProviderProtocol::OpenAI, upstream).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "prefix".into(),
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
    let address = serve(app(AppState::for_testing(store).await)).await;
    let body = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(
            &json!({"model":"chat","messages":[{"role":"user","content":"format"}],"stream":true}),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let delta_text = body
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter_map(|event| {
            event["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect::<String>();
    assert_eq!(delta_text, "\n    return x");
}

#[tokio::test]
async fn anthropic_thinking_progress_can_exceed_the_header_timeout() {
    let upstream = serve(Router::new().fallback(post(|| async {
        let stream = async_stream::stream! {
            yield Ok::<_, std::io::Error>("event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"model\":\"upstream-model\"}}\n\n");
            yield Ok("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n");
            for _ in 0..6 {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                yield Ok("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"reasoning\"}}\n\n");
            }
            yield Ok("event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n");
            yield Ok("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n");
            yield Ok("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"usable\"}}\n\n");
            yield Ok("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}\n\n");
            yield Ok("event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n");
        };
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from_stream(stream))
            .unwrap()
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("slow-thinking.db"))
        .await
        .unwrap();
    let provider = provider(&store, "thinking", ProviderProtocol::Anthropic, upstream).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "thinking".into(),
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
    store
        .set_setting("first_byte_timeout_seconds", &json!(1))
        .await
        .unwrap();
    store
        .set_setting("stream_idle_timeout_seconds", &json!(10))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Think"}],"stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("usable"), "{body}");
    assert!(!body.contains("\"content\":\"reasoning\""), "{body}");
    assert_eq!(store.requests().await.unwrap()[0].status, "success");
}

#[tokio::test]
async fn anthropic_stream_is_converted_to_openai_sse() {
    assert_anthropic_stream_is_converted_to_openai_sse("\n").await;
}

#[tokio::test]
async fn anthropic_stream_accepts_crlf_sse_frames() {
    assert_anthropic_stream_is_converted_to_openai_sse("\r\n").await;
}

async fn assert_anthropic_stream_is_converted_to_openai_sse(line_ending: &str) {
    let separator = format!("{line_ending}{line_ending}");
    let wire = [
        format!("event: message_start{line_ending}data: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_1\",\"model\":\"upstream-model\"}}}}"),
        format!("event: content_block_start{line_ending}data: {{\"type\":\"content_block_start\",\"index\":0,\"content_block\":{{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}}}"),
        format!("event: content_block_delta{line_ending}data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"thinking_delta\",\"thinking\":\"private reasoning\"}}}}"),
        format!("event: content_block_delta{line_ending}data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"signature_delta\",\"signature\":\"opaque-signature\"}}}}"),
        format!("event: content_block_stop{line_ending}data: {{\"type\":\"content_block_stop\",\"index\":0}}"),
        format!("event: content_block_delta{line_ending}data: {{\"type\":\"content_block_delta\",\"delta\":{{\"text\":\"streamed\"}}}}"),
        format!("event: message_delta{line_ending}data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"end_turn\"}},\"usage\":{{\"input_tokens\":2,\"output_tokens\":1}}}}"),
        format!("event: message_stop{line_ending}data: {{\"type\":\"message_stop\"}}"),
    ]
    .join(&separator);
    let upstream = serve(Router::new().fallback(post(move || async move {
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(wire.clone()))
            .unwrap()
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("stream.db"))
        .await
        .unwrap();
    let provider = provider(&store, "stream", ProviderProtocol::Anthropic, upstream).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider,
            model: "upstream-model".into(),
            is_default: true,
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
    assert!(text.contains("streamed"), "{text}");
    assert!(text.contains("data: [DONE]"), "{text}");
    assert!(!text.contains("private reasoning"), "{text}");
    assert!(!text.contains("opaque-signature"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert_eq!(requests[0].model, "upstream-model");
    assert_eq!(requests[0].route.as_deref(), Some("chat"));
}

#[tokio::test]
async fn responses_stream_is_converted_to_openai_sse() {
    let wire = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\",\"model\":\"upstream-model\",\"status\":\"in_progress\"}}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"stream\"}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ed\"}\n\n",
        "event: response.output_text.done\ndata: {\"type\":\"response.output_text.done\",\"output_index\":0,\"text\":\"streamed\"}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"model\":\"upstream-model\",\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":2,\"output_tokens\":1}}}\n\n"
    );
    let upstream = serve(Router::new().fallback(post(move || async move {
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(wire))
            .unwrap()
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("responses-stream.db"))
        .await
        .unwrap();
    let provider = provider(
        &store,
        "responses-stream",
        ProviderProtocol::OpenAIResponses,
        upstream,
    )
    .await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider,
            model: "upstream-model".into(),
            is_default: true,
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
    let streamed: String = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
        .filter_map(|value| {
            value["choices"][0]["delta"]["content"]
                .as_str()
                .map(str::to_owned)
        })
        .collect();
    assert_eq!(streamed, "streamed", "{text}");
    assert!(text.contains("\"prompt_tokens\":2"), "{text}");
    assert!(text.ends_with("data: [DONE]\n\n"), "{text}");
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert_eq!(requests[0].model, "upstream-model");
    assert_eq!(requests[0].route.as_deref(), Some("chat"));
}

#[tokio::test]
async fn failing_chat_candidate_fails_over_to_responses_only_upstream() {
    let failed = serve(Router::new().fallback(post(|| async {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    })))
    .await;
    let success = serve(Router::new().fallback(post(|| async {
        axum::Json(json!({"id":"resp_1","object":"response","status":"completed","model":"upstream-model","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}],"usage":{"input_tokens":2,"output_tokens":1}}))
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("responses-failover.db"))
        .await
        .unwrap();
    let first = provider(&store, "failing-chat", ProviderProtocol::OpenAI, failed).await;
    let second = provider(
        &store,
        "responses-only",
        ProviderProtocol::OpenAIResponses,
        success,
    )
    .await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: first,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![
                (first, "upstream-model".into()),
                (second, "upstream-model".into()),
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
        response.json::<serde_json::Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert_eq!(requests[0].route.as_deref(), Some("chat"));
    assert_eq!(requests[0].model, "upstream-model");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[0].status, "retry");
    assert_eq!(attempts[1].status, "retry");
    assert_eq!(attempts[2].status, "success");
}

/// SSE upstream that sends one delta then closes WITHOUT a stop frame or
/// [DONE]: the stream is a failure, so routing telemetry must not mark the
/// candidate healthy/sticky and the attempt must be recorded as failed.
async fn truncated_sse_upstream() -> SocketAddr {
    serve(Router::new().fallback(post(|| async {
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(
                "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
            ))
            .unwrap()
    })))
    .await
}

#[tokio::test]
async fn truncated_stream_is_failed_not_sticky_success() {
    let upstream = truncated_sse_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("truncated.db"))
        .await
        .unwrap();
    let provider_id = provider(&store, "truncating", ProviderProtocol::OpenAI, upstream).await;
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider_id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .set_route_strategy(route.id, "sticky", &[])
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
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // Consume the whole SSE body so the stream's terminal handling runs.
    let body = response.text().await.unwrap();
    assert!(body.contains("partial"), "{body}");
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "failed");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "failed");
    // The failed stream discloses its real cause on the ONE log row.
    assert_eq!(
        requests[0].errors,
        vec!["upstream stream ended without a stop frame"]
    );
    assert_eq!(
        attempts[0].error.as_deref(),
        Some("upstream stream ended without a stop frame")
    );
}

/// A top-level `error` frame that arrives after some text is a failed
/// stream, not a silent end: the client keeps the text it already got and
/// the log names the upstream error (PR #250).
#[tokio::test]
async fn mid_stream_error_frame_fails_the_attempt_and_keeps_the_partial_text() {
    let upstream = serve(Router::new().fallback(post(|| async {
        axum::response::Response::builder()
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from(concat!(
                "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
                "data: {\"error\":{\"message\":\"busy\",\"type\":\"server_error\"}}\n\n",
            )))
            .unwrap()
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("error-frame.db"))
        .await
        .unwrap();
    let provider_id = provider(&store, "erroring", ProviderProtocol::OpenAI, upstream).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider_id, "upstream-model".into())],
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
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","stream":true,"messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("partial"), "{body}");
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "failed");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "failed");
    assert!(
        attempts[0]
            .error
            .as_deref()
            .is_some_and(|error| error.contains("upstream stream error")),
        "{:?}",
        attempts[0].error
    );
}
/// A failed request lists EVERY distinct attempt error, in attempt order, on
/// the ONE log row: leg failures, key rotations and repeated identical errors
/// collapse, while different upstream failures all show.
#[tokio::test]
async fn failed_request_lists_all_distinct_attempt_errors_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("multi-error.db"))
        .await
        .unwrap();
    let provider_id = provider(
        &store,
        "multi",
        ProviderProtocol::OpenAI,
        "127.0.0.1:1".parse().unwrap(),
    )
    .await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider_id, "upstream-model".into())],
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
        .unwrap();
    let request_id = store
        .begin_request(key.id, ProviderProtocol::OpenAI, "chat")
        .await
        .unwrap();
    for (status, error) in [
        ("retry", "upstream HTTP 529 (chat completions)"),
        ("retry", "upstream HTTP 529 (responses)"),
        ("retry", "upstream HTTP 529 (chat completions)"),
        ("failed", "upstream HTTP 500 (responses)"),
    ] {
        store
            .record_attempt(sepia_gateway::observability::NewAttempt {
                request_id: &request_id,
                provider_id: Some(provider_id),
                provider_key_id: None,
                model: "upstream-model",
                protocol: None,
                status,
                error: Some(error),
                input_tokens: 0,
                output_tokens: 0,
                latency_ms: 1,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            })
            .await
            .unwrap();
    }
    store
        .finish_request(&request_id, "failed", 0, 0, 5)
        .await
        .unwrap();
    let requests = store.requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].errors,
        vec![
            "upstream HTTP 529 (chat completions)",
            "upstream HTTP 529 (responses)",
            "upstream HTTP 500 (responses)",
        ]
    );
}

#[tokio::test]
async fn gemini_actions_accept_listed_model_names_with_colons() {
    fn reply() -> serde_json::Value {
        json!({"candidates":[{"content":{"role":"model","parts":[{"text":"hello"}]},"finishReason":"STOP"}]})
    }
    let upstream = serve(
        Router::new()
            .route(
                "/v1beta/models/upstream-model:generateContent",
                post(|| async { axum::Json(reply()) }),
            )
            .route(
                "/v1beta/models/upstream-model:streamGenerateContent",
                post(|| async {
                    (
                        [("content-type", "text/event-stream")],
                        format!("data: {}\n\n", reply()),
                    )
                }),
            ),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("gemini.db"))
        .await
        .unwrap();
    let provider_id = provider(&store, "gemini", ProviderProtocol::Gemini, upstream).await;
    for slug in ["demo:small", "demo-small"] {
        store
            .create_route(NewRoute {
                slug: slug.into(),
                name: slug.into(),
                description: String::new(),
                patterns: vec![slug.into()],
                provider_id,
                model: "upstream-model".into(),
                is_default: false,
                list_members: false,
                candidates: vec![],
                rewrite: Default::default(),
            })
            .await
            .unwrap();
    }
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
    let address = serve(app(AppState::for_testing(store).await)).await;
    let client = reqwest::Client::new();
    let listing: serde_json::Value = client
        .get(format!("http://{address}/v1beta/models"))
        .header("x-goog-api-key", &key)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut cases = Vec::new();
    for name in ["models/demo:small", "models/demo-small"] {
        let model = listing["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["name"] == name)
            .unwrap();
        let actions = ["generateContent", "streamGenerateContent"];
        assert_eq!(model["supportedGenerationMethods"], json!(actions));
        for action in actions {
            cases.push((format!("{name}:{action}"), 200));
        }
        cases.push((format!("{name}:unknown"), 404));
    }
    for invalid in [":generateContent", "demo-small:", "demo-small"] {
        cases.push((format!("models/{invalid}"), 404));
    }
    let mut failures = Vec::new();
    for version in ["v1", "v1beta"] {
        for (path, expected) in &cases {
            let response = client
                .post(format!("http://{address}/{version}/{path}"))
                .header("x-goog-api-key", &key)
                .json(&json!({"contents":[{"role":"user","parts":[{"text":"hi"}]}]}))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body = response.text().await.unwrap();
            if status != *expected {
                failures.push(format!(
                    "/{version}/{path}: expected {expected}, got {status} {body}"
                ));
            } else if status == 200 {
                assert!(body.contains("hello"), "{path}: {body}");
                assert_eq!(
                    body.starts_with("data:"),
                    path.ends_with(":streamGenerateContent")
                );
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[tokio::test]
async fn gemini_downstream_keeps_fragmented_tool_arguments() {
    assert_downstream_fragmented_tool_arguments(false).await;
}

#[tokio::test]
async fn anthropic_downstream_keeps_fragmented_tool_arguments_and_final_usage() {
    assert_downstream_fragmented_tool_arguments(true).await;
}

async fn assert_downstream_fragmented_tool_arguments(anthropic: bool) {
    let frames = [
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_weather","function":{"name":"weather","arguments":""}}]},"finish_reason":null}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"city\":"}}]},"finish_reason":null}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_weather","function":{"name":"weather","arguments":"\"Paris\"}"}}]},"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        json!({"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":12}}),
    ];
    let wire = frames
        .iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect::<String>();
    let upstream = serve(Router::new().fallback(post(move || {
        let wire = wire.clone();
        async move {
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(wire))
                .unwrap()
        }
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("tools.db"))
        .await
        .unwrap();
    let provider = provider(&store, "tools", ProviderProtocol::OpenAI, upstream).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider,
            model: "upstream-model".into(),
            is_default: true,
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
    let address = serve(app(AppState::for_testing(store).await)).await;
    let client = reqwest::Client::new();
    let request = if anthropic {
        client.post(format!("http://{address}/v1/messages"))
            .header("x-api-key", &key).header("anthropic-version", "2023-06-01")
            .json(&json!({"model":"chat","max_tokens":64,"stream":true,"messages":[{"role":"user","content":"Weather?"}]}))
    } else {
        client
            .post(format!(
                "http://{address}/v1beta/models/chat:streamGenerateContent"
            ))
            .header("x-goog-api-key", &key)
            .json(&json!({"contents":[{"role":"user","parts":[{"text":"Weather?"}]}]}))
    };
    let response = request.send().await.unwrap();
    assert_eq!(response.status(), 200);
    let wire = response.text().await.unwrap();
    if anthropic {
        let frames = wire
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>();
        let starts = frames
            .iter()
            .filter(|v| v["type"] == "content_block_start")
            .collect::<Vec<_>>();
        assert_eq!(starts.len(), 2, "{wire}");
        assert_eq!(starts[1]["index"], 1);
        assert_eq!(starts[1]["content_block"]["id"], "call_weather");
        assert_eq!(
            frames
                .iter()
                .filter(|v| v["type"] == "content_block_stop" && v["index"] == 1)
                .count(),
            1
        );
        let last = frames
            .iter()
            .rev()
            .find(|v| v["type"] == "message_delta")
            .unwrap();
        assert_eq!(last["usage"]["input_tokens"], 30);
        assert_eq!(last["usage"]["output_tokens"], 12);
        let events = sepia_gateway::protocol::decode_sse(
            sepia_gateway::protocol::Protocol::Anthropic,
            &wire,
        )
        .unwrap();
        let arguments = events
            .iter()
            .filter_map(|event| match event {
                sepia_gateway::protocol::StreamEvent::ToolCallDelta {
                    index: 1,
                    arguments,
                } => Some(arguments.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert_eq!(arguments, "{\"city\":\"Paris\"}");
        return;
    }
    let parts = wire
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|value| {
            value
                .pointer("/candidates/0/content/parts")
                .and_then(|parts| parts.as_array())
                .cloned()
        })
        .flatten()
        .collect::<Vec<_>>();
    assert_eq!(
        parts,
        vec![
            json!({"functionCall":{"id":"call_weather","name":"weather","args":{"city":"Paris"}}})
        ],
        "{wire}"
    );
}

#[tokio::test]
async fn anthropic_stop_sequence_and_refusal_streams_complete_successfully() {
    for (stop_reason, stop_sequence, chat_finish) in [
        ("stop_sequence", json!("END"), "stop"),
        ("refusal", serde_json::Value::Null, "content_filter"),
    ] {
        let wire: String = [
            json!({"type":"message_start","message":{"id":"msg_1","model":"upstream-model"}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
            json!({"type":"message_delta","delta":{"stop_reason":stop_reason,"stop_sequence":stop_sequence},"usage":{"input_tokens":2,"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ]
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
        let upstream = serve(Router::new().fallback(post(move || {
            let wire = wire.clone();
            async move {
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(wire))
                    .unwrap()
            }
        })))
        .await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("stop-reason.db"))
            .await
            .unwrap();
        let provider = provider(&store, "anthropic", ProviderProtocol::Anthropic, upstream).await;
        store
            .create_route(NewRoute {
                slug: "chat".into(),
                name: "chat".into(),
                description: String::new(),
                patterns: vec!["chat".into()],
                provider_id: provider,
                model: "upstream-model".into(),
                is_default: true,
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
        let address = serve(app(AppState::for_testing(store.clone()).await)).await;
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(&key)
            .json(
                &json!({"model":"chat","messages":[{"role":"user","content":"Hello"}],"stream":true}),
            )
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body = response.text().await.unwrap();
        let finish = body
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|data| *data != "[DONE]")
            .filter_map(|data| serde_json::from_str::<serde_json::Value>(data).ok())
            .find_map(|event| {
                event["choices"][0]["finish_reason"]
                    .as_str()
                    .map(str::to_owned)
            });
        assert_eq!(finish.as_deref(), Some(chat_finish), "{body}");
        let requests = store.requests().await.unwrap();
        assert_eq!(requests[0].status, "success", "{stop_reason}");
    }
}

/// A non-streaming reply that carries reasoning but no text, tool call or
/// other content fails over under `retry_empty_stream` (issue #31), exactly
/// like a stream that ends before any usable output. Off, the reply is the
/// client's, delivered as a success.
#[tokio::test]
async fn reasoning_only_reply_fails_over_under_retry_empty_stream() {
    let reasoning = serve(Router::new().fallback(post(|| async {
        axum::Json(json!({"id":"think-1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"","reasoning_content":"thinking only"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":9,"total_tokens":13,"completion_tokens_details":{"reasoning_tokens":9}}}))
    })))
    .await;
    let success = serve(Router::new().fallback(post(|| async {
        axum::Json(json!({"id":"answer-1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"fallback answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2,"total_tokens":6}}))
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("reasoning-only.db"))
        .await
        .unwrap();
    store
        .set_setting("retry_empty_stream", &json!(true))
        .await
        .unwrap();
    let first = provider(&store, "reasoning", ProviderProtocol::OpenAI, reasoning).await;
    let second = provider(&store, "fallback", ProviderProtocol::OpenAI, success).await;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: first,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![
                (first, "upstream-model".into()),
                (second, "upstream-model".into()),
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
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    // A new first user message starts a new conversation, so the sticky
    // strategy does not carry the previous request's candidate over.
    let send = |message: &str| {
        reqwest::Client::new()
            .post(format!("http://{address}/v1/chat/completions"))
            .bearer_auth(&key)
            .json(&json!({"model":"chat","messages":[{"role":"user","content":message}]}))
            .send()
    };
    let response = send("Hello").await.unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "fallback answer");
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert!(requests[0].errors.is_empty());
    // The first candidate was tried on both of its legs: its Responses leg
    // cannot decode the chat body, its Chat leg answers reasoning only.
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 3);
    let reasoning: Vec<_> = attempts
        .iter()
        .filter(|attempt| {
            attempt
                .error
                .as_deref()
                .unwrap_or_default()
                .contains("only reasoning")
        })
        .collect();
    assert_eq!(reasoning.len(), 1, "{attempts:?}");
    assert_eq!(reasoning[0].status, "retry");
    assert_eq!(reasoning[0].output_tokens, 9);
    assert_eq!(attempts[2].status, "success");

    // Off: the reasoning-only reply is delivered unchanged.
    store
        .set_setting("retry_empty_stream", &json!(false))
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let response = send("Hello again").await.unwrap();
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "");
    assert_eq!(
        body["choices"][0]["message"]["reasoning_content"],
        "thinking only"
    );
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert_eq!(store.attempts(&requests[0].id).await.unwrap().len(), 1);
}
