use axum::{Json, Router, response::IntoResponse, routing::post};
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

async fn gateway(upstream: Router) -> (SocketAddr, Store, String, tempfile::TempDir) {
    let upstream = serve(upstream).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("responses.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "Upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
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
        .id;
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "Chat".into(),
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
            name: "responses".into(),
            models: vec!["chat".into()],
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
    (address, store, key, directory)
}

#[tokio::test]
async fn ordinary_failed_json_is_failed_in_the_log_and_storage() {
    let (address, store, key, _directory) = gateway(Router::new().route(
        "/v1/responses",
        axum::routing::post(|| async {
            axum::Json(json!({"id":"r", "status":"failed", "model":"upstream-model", "output":[]}))
        }),
    ))
    .await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"hi","store":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "failed");
    let request = store.requests().await.unwrap().remove(0);
    assert_eq!(request.status, "failed");
    assert_eq!(
        store.attempts(&request.id).await.unwrap()[0].status,
        "failed"
    );
}

#[tokio::test]
async fn response_string_input_becomes_an_upstream_user_message() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["messages"], json!([{"role":"user","content":"Hello Responses"}]));
            assert_eq!(body["max_tokens"], 64);
            assert_eq!(body["temperature"], 0.2);
            Json(json!({"id":"chat_1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"Response text"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}))
        }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"Hello Responses","max_output_tokens":64,"temperature":0.2}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["object"], "response");
    assert_eq!(body["status"], "completed");
    assert_eq!(body["model"], "upstream-model");
    assert_eq!(body["output"][0]["type"], "message");
    assert_eq!(body["output"][0]["role"], "assistant");
    assert_eq!(body["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(body["output"][0]["content"][0]["text"], "Response text");
    assert_eq!(body["usage"]["input_tokens"], 4);
    assert_eq!(body["usage"]["output_tokens"], 2);
    assert_eq!(body["usage"]["total_tokens"], 6);
    let request = &store.requests().await.unwrap()[0];
    assert_eq!(request.protocol, "openai-responses");
    let attempts = store.attempts(&request.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, "retry");
    assert_eq!(attempts[1].status, "success");
}

#[tokio::test]
async fn native_responses_upstream_receives_inbound_reasoning_effort() {
    let responses_upstream = serve(Router::new().route(
        "/v1/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["reasoning"]["effort"], "high");
            Json(json!({"id":"resp_1","status":"completed","model":"upstream-model","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"reasoned"}]}],"usage":{"input_tokens":4,"output_tokens":2}}))
        }),
    )).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("native-reasoning.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "Responses upstream".into(),
                protocol: ProviderProtocol::OpenAIResponses,
                endpoint: format!("http://{responses_upstream}"),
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
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "Chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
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
            name: "responses".into(),
            models: vec!["chat".into()],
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
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"Think","reasoning":{"effort":"high"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["reasoning"]["effort"],
        "high"
    );
}

#[tokio::test]
async fn responses_fallback_preserves_service_tier_and_reasoning_effort() {
    let (address, _, key, _directory) = gateway(Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["reasoning_effort"], "high");
            assert!(body.get("reasoning_summary").is_none());
            assert!(body.get("reasoning").is_none());
            assert_eq!(body["prompt_cache_key"], "cache-abc");
            assert_eq!(body["prompt_cache_retention"], "24h");
            Json(json!({"id":"chat_tier","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}))
        }),
    )).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"fast","service_tier":"priority","prompt_cache_key":"cache-abc","prompt_cache_retention":"24h","reasoning":{"effort":"high","summary":"concise"}}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn responses_native_fallback_preserves_explicit_store_false_upstream() {
    let upstream = serve(Router::new().route(
        "/v1/responses",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["store"], false);
            assert_eq!(body["prompt_cache_key"], "cache-abc");
            assert!(body.get("metadata").is_none());
            Json(json!({"id":"resp_stateless","status":"completed","model":"upstream-model","output":[],"usage":{"input_tokens":1,"output_tokens":0}}))
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("responses-store-false.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "Responses upstream".into(),
                protocol: ProviderProtocol::OpenAIResponses,
                endpoint: format!("http://{upstream}"),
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
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "Chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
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
            name: "responses".into(),
            models: vec!["chat".into()],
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
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"stateless","store":false,"metadata":{"local":"kept"},"prompt_cache_key":"cache-abc"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(store.requests().await.unwrap()[0].status == "success");
    assert!(store.response(1, "unused").await.unwrap().is_none());
}

#[tokio::test]
async fn empty_stream_responses_terminal_preserves_usage_without_retrying() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream_calls = calls.clone();
    let (address, store, key, _directory) = gateway(Router::new().route(
        "/v1/responses",
        post(move || {
            let calls = upstream_calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let frame = json!({
                    "type":"response.incomplete",
                    "response": {
                        "id":"resp_empty",
                        "model":"upstream-model",
                        "status":"incomplete",
                        "incomplete_details":{"reason":"max_output_tokens"},
                        "output":[],
                        "usage":{"input_tokens":4,"output_tokens":16,"output_tokens_details":{"reasoning_tokens":16}}
                    }
                });
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(format!(
                        "event: response.incomplete\ndata: {frame}\n\n"
                    )))
                    .unwrap()
            }
        }),
    )).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"reason","stream":true,"max_output_tokens":16}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("incomplete"), "{body}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let row = &store.requests().await.unwrap()[0];
    assert_eq!(row.status, "success");
    assert_eq!(row.input_tokens + row.output_tokens, 20);
}

#[tokio::test]
async fn empty_stream_length_terminal_keeps_usage_from_the_following_frame() {
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream_calls = calls.clone();
    let (address, store, key, _directory) = gateway(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let calls = upstream_calls.clone();
            async move {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(axum::body::Body::from(concat!(
                        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":16}}\n\n",
                        "data: [DONE]\n\n"
                    )))
                    .unwrap()
            }
        }),
    ))
    .await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"reason","stream":true,"max_output_tokens":16}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(body.contains("response.incomplete"), "{body}");
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let request = &store.requests().await.unwrap()[0];
    assert_eq!(request.status, "success");
    assert_eq!(request.input_tokens, 4);
    assert_eq!(request.output_tokens, 16);
}

#[tokio::test]
async fn responses_fallback_preserves_response_format_and_generation_controls() {
    let (address, _, key, _directory) = gateway(Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["response_format"], json!({"type":"json_object"}));
            assert_eq!(body["seed"], 42);
            Json(json!({"id":"chat_params","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"{}"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}))
        }),
    )).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"json","response_format":{"type":"json_object"},"seed":42}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn responses_reasoning_effort_is_sent_on_the_chat_completions_fallback() {
    let upstream = serve(Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["reasoning_effort"], "high");
            Json(json!({"id":"chat_effort","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"reasoned"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}))
        }),
    )).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("responses-effort.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "Chat Completions fallback".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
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
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "Chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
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
            name: "responses".into(),
            models: vec!["chat".into()],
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
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({
            "model":"chat",
            "input":"Think carefully",
            "reasoning":{"effort":"high"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["reasoning"]["effort"], "high");
    let request = &store.requests().await.unwrap()[0];
    assert_eq!(request.protocol, "openai-responses");
    let attempts = store.attempts(&request.id).await.unwrap();
    assert_eq!(attempts.len(), 2);
    assert_eq!(attempts[0].status, "retry");
    assert_eq!(attempts[1].status, "success");
}

#[tokio::test]
async fn response_structured_input_preserves_roles_instructions_and_text_parts() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert_eq!(body["messages"], json!([
                {"role":"system","content":"Follow the instructions\nBe concise"},
                {"role":"user","content":"Hello there"},
                {"role":"assistant","content":"Previous reply"}
            ]));
            Json(json!({"id":"chat_2","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"Next reply"},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3}}))
        }),
    );
    let (address, _, key, _directory) = gateway(upstream).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({
            "model":"chat",
            "instructions":"Follow the instructions",
            "input":[
                {"type":"message","role":"developer","content":"Be concise"},
                {"role":"user","content":[{"type":"input_text","text":"Hello "},{"type":"input_text","text":"there"}]},
                {"role":"assistant","content":[{"type":"output_text","text":"Previous reply"}]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["content"][0]["text"], "Next reply");
}

#[tokio::test]
async fn response_input_stream_emits_response_events_with_usage() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            let stream = concat!(
                "data: {\"id\":\"chat_stream\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"\"},\"finish_reason\":null}],\"usage\":null}\n\n",
                "data: {\"id\":\"chat_stream\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Streamed\"},\"finish_reason\":null}],\"usage\":null}\n\n",
                "data: {\"id\":\"chat_stream\",\"model\":\"upstream-model\",\"choices\":[],\"usage\":{\"prompt_tokens\":6,\"completion_tokens\":2}}\n\n",
                "data: {\"id\":\"chat_stream\",\"model\":\"upstream-model\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":null}\n\n",
                "data: [DONE]\n\n"
            );
            axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(stream))
                .unwrap()
                .into_response()
        }),
    );
    let (address, store, key, _directory) = gateway(upstream).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"Stream please","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    for event in [
        "response.created",
        "response.output_item.added",
        "response.content_part.added",
        "response.output_text.delta",
        "response.output_text.done",
        "response.content_part.done",
        "response.output_item.done",
        "response.completed",
    ] {
        assert!(
            body.contains(&format!("event: {event}\n")),
            "{event} missing: {body}"
        );
    }
    assert!(body.contains("\"delta\":\"Streamed\""), "{body}");
    let completed = body
        .split("\n\n")
        .find_map(|frame| {
            let data = frame.strip_prefix("event: response.completed\ndata: ")?;
            serde_json::from_str::<Value>(data).ok()
        })
        .expect("response.completed must contain JSON");
    assert_eq!(completed["sequence_number"], 8);
    assert_eq!(completed["response"]["status"], "completed");
    assert_eq!(
        completed["response"]["output"][0]["content"][0]["text"],
        "Streamed"
    );
    assert_eq!(completed["response"]["usage"]["input_tokens"], 6);
    assert_eq!(completed["response"]["usage"]["output_tokens"], 2);
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].status, "success");
    assert_eq!(requests[0].model, "upstream-model");
}

#[tokio::test]
async fn response_input_image_is_forwarded_to_the_upstream() {
    let upstream = Router::new().route(
        "/v1/chat/completions",
        post(|Json(body): Json<Value>| async move {
            assert!(body["messages"][0]["content"].as_array().unwrap().iter().any(|part| part["type"] == "image_url" && part["image_url"]["url"] == "https://example.test/cat.png"));
            Json(json!({"id":"chat_image","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"A cat"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}))
        }),
    );
    let (address, _, key, _directory) = gateway(upstream).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":[{"role":"user","content":[{"type":"input_image","image_url":"https://example.test/cat.png"}]}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["output"][0]["content"][0]["text"], "A cat");
}

#[tokio::test]
async fn parallel_streamed_tools_persist_arguments_by_source_index() {
    let upstream = Router::new().route("/v1/chat/completions", post(|| async {
        let frames = [
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"first","arguments":""}},{"index":1,"id":"b","function":{"name":"second","arguments":""}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"a\":1}"}},{"index":1,"function":{"arguments":"{\"b\":2}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ];
        let body = frames.iter().map(|frame| format!("data: {frame}\n\n")).collect::<String>();
        axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from(body)).unwrap()
    }));
    let (address, store, key, _directory) = gateway(upstream).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","input":"tools","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.text().await.unwrap();
    let request = &store.requests().await.unwrap()[0];
    let stored = store.response(1, &request.id).await.unwrap().unwrap();
    assert_eq!(stored.output_items[0]["arguments"], "{\"a\":1}");
    assert_eq!(stored.output_items[1]["arguments"], "{\"b\":2}");
}

#[tokio::test]
async fn streamed_terminal_reason_matches_saved_response_and_request_outcome() {
    let upstream = Router::new().route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
        let reason = body["messages"][0]["content"].as_str().unwrap();
        let stream = format!("data: {}\n\ndata: {}\n\n", json!({"id":"up","model":"upstream-model","choices":[{"delta":{"content":"partial"},"finish_reason":null}]}), json!({"id":"up","model":"upstream-model","choices":[{"delta":{},"finish_reason":reason}]}));
        axum::response::Response::builder().header("content-type", "text/event-stream").body(axum::body::Body::from(stream)).unwrap()
    }));
    let (address, store, key, _directory) = gateway(upstream).await;
    let client = reqwest::Client::new();
    for (reason, expected) in [
        ("length", "incomplete"),
        ("content_filter", "incomplete"),
        ("unknown", "failed"),
    ] {
        let body = client
            .post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key)
            .json(&json!({"model":"chat","input":reason,"stream":true}))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let terminal: Value = body
            .split("\n\n")
            .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|event| event["response"]["status"] == expected)
            .expect("real terminal event");
        let id = terminal["response"]["id"].as_str().unwrap();
        let saved: Value = client
            .get(format!("http://{address}/v1/responses/{id}"))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(saved["status"], expected, "reason={reason}");
        assert_eq!(
            saved["incomplete_details"],
            terminal["response"]["incomplete_details"]
        );
        let requests = store.requests().await.unwrap();
        assert_eq!(
            requests
                .iter()
                .find(|request| request.id == id.strip_prefix("resp_").unwrap())
                .unwrap()
                .status,
            if expected == "failed" {
                "failed"
            } else {
                "success"
            }
        );
    }
}

#[test]
fn interleaved_response_items_keep_their_announced_identity() {
    use sepia_gateway::{
        protocol::{FinishReason, StreamEvent},
        responses::StreamEncoder,
    };
    for text_first in [false, true] {
        let mut encoder = StreamEncoder::new("identity".into(), "chat".into());
        let mut events = vec![StreamEvent::Start {
            id: "identity".into(),
            model: "chat".into(),
        }];
        if text_first {
            events.push(StreamEvent::Delta("before".into()));
        }
        events.push(StreamEvent::ToolCallStart {
            index: 7,
            id: "a".into(),
            name: "first".into(),
        });
        events.push(StreamEvent::ToolCallStart {
            index: 2,
            id: "b".into(),
            name: "second".into(),
        });
        events.push(StreamEvent::ToolCallDelta {
            index: 2,
            arguments: "{\"b\":2}".into(),
        });
        events.push(StreamEvent::Delta("after".into()));
        events.push(StreamEvent::ToolCallDelta {
            index: 7,
            arguments: "{\"a\":1}".into(),
        });
        events.push(StreamEvent::Stop(FinishReason::ToolUse));
        let encoded = encoder.encode(&events);
        let frames: Vec<Value> = encoded
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let output = frames.last().unwrap()["response"]["output"]
            .as_array()
            .unwrap();
        assert_eq!(output.len(), 3);
        for event in &frames {
            if let Some(index) = event["output_index"].as_u64() {
                let item = &output[index as usize];
                if let Some(id) = event.get("item_id") {
                    assert_eq!(id, &item["id"]);
                }
                if event["type"] == "response.output_item.added" {
                    assert_eq!(event["item"]["id"], item["id"]);
                }
                if event["type"] == "response.output_item.done" {
                    assert_eq!(&event["item"], item);
                }
            }
        }
        let text = output
            .iter()
            .find(|item| item["type"] == "message")
            .unwrap();
        assert_eq!(
            text["content"][0]["text"],
            if text_first { "beforeafter" } else { "after" }
        );
        assert_eq!(output[usize::from(text_first)]["arguments"], "{\"a\":1}");
    }
}
