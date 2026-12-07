use axum::{Router, body::Body, http::Request, response::IntoResponse, routing::post};
use futures_util::StreamExt;
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use tokio::net::TcpListener;
use tower::ServiceExt;

async fn serve(router: Router) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());
    address
}

// A real guest preserves the exact event payload through the host kv capability.
fn recording_guest() -> Vec<u8> {
    let prefix = r#"{"capability":"kv.set","payload":{"key":"last","value":"#;
    let escaped: String = prefix.bytes().map(|byte| format!("\\{byte:02x}")).collect();
    wat::parse_str(format!(
        r#"(module
      (import "env" "host_call" (func $host (param i32 i32) (result i64)))
      (memory (export "memory") 2)
      (data (i32.const 0) "{{}}")
      (data (i32.const 16384) "{escaped}")
      (func (export "handle") (param $p i32) (param $n i32) (result i64)
        (memory.copy (i32.const {offset}) (local.get $p) (local.get $n))
        (i32.store8 (i32.add (i32.const {offset}) (local.get $n)) (i32.const 125))
        (i32.store8 (i32.add (i32.const {next}) (local.get $n)) (i32.const 125))
        (drop (call $host (i32.const 16384) (i32.add (local.get $n) (i32.const {length}))))
        (i64.const 2)))"#,
        offset = 16384 + prefix.len(),
        next = 16385 + prefix.len(),
        length = prefix.len() + 2
    ))
    .unwrap()
}

async fn install_observers(state: &AppState) {
    for (id, wasm) in [
        ("echo", include_bytes!("fixtures/echo.wasm").to_vec()),
        ("recorder", recording_guest()),
    ] {
        let manifest = serde_json::from_value(json!({
            "id":id,"name":id,"version":"1.0.0","events":["relay.completed"],
            "permissions":["kv"],"timeout_ms":2000,"memory_mib":16
        }))
        .unwrap();
        state
            .store
            .insert_plugin(
                &sepia_gateway::store::PluginRecord {
                    id: id.into(),
                    name: id.into(),
                    version: "1.0.0".into(),
                    enabled: true,
                    status: "enabled".into(),
                    manifest,
                    config: json!({}),
                    wasm,
                    ui_bundle: json!({}),
                    sha256: String::new(),
                    installed_at: String::new(),
                    updated_at: String::new(),
                },
                false,
            )
            .await
            .unwrap();
    }
    state
        .plugins
        .write()
        .await
        .reload(&state.store)
        .await
        .unwrap();
}

async fn setup(upstream: SocketAddr) -> (AppState, String, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("completed.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["upstream-model".into()],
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
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: provider.id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: false,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "client".into(),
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
    let state = AppState::for_testing(store).await;
    install_observers(&state).await;
    (state, key.plaintext, directory)
}

async fn infer(state: &AppState, key: &str, stream: bool) -> axum::response::Response {
    let mut request = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({"model":"chat","stream":stream,"messages":[{"role":"user","content":"hi"}]})
                .to_string(),
        ))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(
        "127.0.0.1:1234".parse::<SocketAddr>().unwrap(),
    ));
    let response = app(state.clone()).oneshot(request).await.unwrap();
    if response.status().is_server_error() && response.status().as_u16() != 503 {
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        panic!(
            "unexpected gateway error: {}",
            String::from_utf8_lossy(&body)
        );
    }
    response
}

async fn completion(state: &AppState, success: bool, status: &str) {
    let input = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(value) = state.store.plugin_kv_get("recorder", "last").await.unwrap() {
                break value;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("real completion guest must receive the terminal event");
    let input: Value = serde_json::from_str(&input).unwrap();
    assert_eq!(input["event"], "relay.completed");
    assert_eq!(input["payload"]["success"], success);
    assert_eq!(input["payload"]["status"], status);
    assert_eq!(
        input["payload"]["request_id"],
        state.store.requests().await.unwrap()[0].id
    );
    let request = &state.store.requests().await.unwrap()[0];
    assert_eq!(request.status, status);
    assert_eq!(input["payload"]["model"], "upstream-model");
    let attempts = state.store.attempts(&request.id).await.unwrap();
    assert_eq!(
        input["payload"]["provider_id"],
        attempts.last().unwrap().provider_id.unwrap()
    );
    assert_eq!(
        state
            .store
            .plugin_kv_get("echo", "completions")
            .await
            .unwrap()
            .as_deref(),
        Some("1")
    );
}

#[tokio::test]
async fn completion_reports_json_terminal_outcome_once_after_decode_and_retry() {
    for mode in ["success", "invalid-json", "invalid-shape", "recovered"] {
        let upstream = serve(Router::new().fallback(post(move |request: axum::extract::Request| async move {
            if mode == "invalid-json" { return "not JSON".into_response(); }
            if mode == "invalid-shape" || (mode == "recovered" && !request.uri().path().ends_with("/responses")) {
                return axum::Json(json!({})).into_response();
            }
            axum::Json(if mode == "recovered" {
                json!({"id":"ok","model":"upstream-model","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]})
            } else { json!({"id":"ok","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}) }).into_response()
        }))).await;
        let (state, key, _directory) = setup(upstream).await;
        let response = infer(&state, &key, false).await;
        let success = matches!(mode, "success" | "recovered");
        assert_eq!(response.status().as_u16(), if success { 200 } else { 503 });
        completion(&state, success, if success { "success" } else { "failed" }).await;
    }
}

#[tokio::test]
async fn completion_reports_sse_terminal_outcome() {
    for terminal in [false, true] {
        let upstream = serve(Router::new().fallback(post(move || async move {
            let mut frames = "data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n".to_owned();
            if terminal {
                frames.push_str("data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n");
            }
            ([("content-type", "text/event-stream")], frames)
        }))).await;
        let (state, key, _directory) = setup(upstream).await;
        let response = infer(&state, &key, true).await;
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        completion(
            &state,
            terminal,
            if terminal { "success" } else { "failed" },
        )
        .await;
    }
}

#[tokio::test]
async fn completion_is_not_emitted_at_sse_headers_and_drop_reports_cancelled() {
    let (frames, receiver) = tokio::sync::mpsc::channel::<String>(2);
    let receiver = std::sync::Arc::new(tokio::sync::Mutex::new(receiver));
    let upstream = serve(Router::new().fallback(post(move || {
        let receiver = receiver.clone();
        async move {
            let stream = async_stream::stream! {
                let mut receiver = receiver.lock().await;
                while let Some(frame) = receiver.recv().await {
                    yield Ok::<_, std::convert::Infallible>(frame);
                }
            };
            (
                [("content-type", "text/event-stream")],
                Body::from_stream(stream),
            )
        }
    })))
    .await;
    frames.send("data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n".into()).await.unwrap();
    let (state, key, _directory) = setup(upstream).await;
    let response = infer(&state, &key, true).await;
    let mut body = response.into_body().into_data_stream();
    // The downstream's first frame can be the synthetic start. Wait until the
    // actual upstream delta has passed through before dropping the consumer.
    loop {
        let frame = body.next().await.unwrap().unwrap();
        if String::from_utf8_lossy(&frame).contains("partial") {
            break;
        }
    }
    assert!(
        state
            .store
            .plugin_kv_get("recorder", "last")
            .await
            .unwrap()
            .is_none()
    );
    drop(body);
    completion(&state, false, "cancelled").await;
}
