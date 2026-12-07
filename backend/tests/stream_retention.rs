use axum::{Router, body::Body, routing::post};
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

fn delta(text: &str) -> String {
    format!(
        "data: {}\n\n",
        json!({"choices":[{"delta":{"content":text},"finish_reason":null}]})
    )
}

async fn gateway(frames: String, log: bool) -> (SocketAddr, Store, String, tempfile::TempDir) {
    let upstream = serve(Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let frames = frames.clone();
            async move {
                axum::response::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(Body::from(frames))
                    .unwrap()
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("retention.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["model".into()],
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
            model: "model".into(),
            is_default: true,
            list_members: true,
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
        .unwrap()
        .plaintext;
    store.set_setting("log_bodies", &json!(log)).await.unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    (address, store, key, directory)
}

fn done() -> &'static str {
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":7}}\n\ndata: [DONE]\n\n"
}

async fn request(address: SocketAddr, key: &str, responses: bool) -> String {
    reqwest::Client::new()
        .post(format!(
            "http://{address}/v1/{}",
            if responses {
                "responses"
            } else {
                "chat/completions"
            }
        ))
        .bearer_auth(key)
        .json(&if responses {
            json!({"model":"chat","input":"hi","stream":true})
        } else {
            json!({"model":"chat","messages":[{"role":"user","content":"hi"}],"stream":true})
        })
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap()
}

#[tokio::test]
async fn oversized_unframed_sse_fails_with_a_reason_and_downstream_error() {
    let frames = format!(
        "{}data: {{\"unfinished\":\"{}",
        delta("prefix"),
        "x".repeat(1024 * 1024 + 1)
    );
    let (address, store, key, _directory) = gateway(frames, false).await;
    let body = request(address, &key, false).await;
    assert!(body.contains("prefix"));
    assert!(
        body.contains("stream frame exceeds"),
        "missing downstream error"
    );
    let row = store.requests().await.unwrap().remove(0);
    assert_eq!(row.status, "failed");
    let attempts = store.attempts(&row.id).await.unwrap();
    assert!(
        attempts
            .last()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("stream frame exceeds")
    );
}

#[tokio::test]
async fn many_legal_frames_in_one_upstream_body_deliver_every_delta_without_logging() {
    let text = "界".repeat(2048);
    let mut frames = delta(&text).repeat(180);
    frames.push_str(done());
    let (address, store, key, _directory) = gateway(frames, false).await;
    let body = request(address, &key, false).await;
    assert_eq!(body.matches(&text).count(), 180);
    assert!(body.contains("[DONE]"));
    let row = store.requests().await.unwrap().remove(0);
    assert_eq!(row.status, "success");
    assert_eq!((row.input_tokens, row.output_tokens), (3, 7));
    assert!(!row.has_body);
}

#[tokio::test]
async fn log_capture_caps_text_and_tool_arguments_without_cutting_the_live_stream() {
    let text = "界".repeat(2048);
    let mut frames = delta(&text).repeat(180);
    frames.push_str(&format!("data: {}\n\n", json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call","function":{"name":"lookup","arguments":""}}]},"finish_reason":null}]})));
    frames.push_str(&format!("data: {}\n\n", json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"z".repeat(8192)}}]},"finish_reason":null}]})).repeat(140));
    frames.push_str(done());
    let (address, store, key, _directory) = gateway(frames, true).await;
    let body = request(address, &key, false).await;
    assert_eq!(body.matches(&text).count(), 180);
    assert_eq!(body.matches(&"z".repeat(8192)).count(), 140);
    let row = store.requests().await.unwrap().remove(0);
    assert_eq!(row.status, "success");
    let (_, captured) = store.request_bodies(&row.id).await.unwrap().unwrap();
    let captured = captured.unwrap();
    assert!(captured.contains("…[truncated,"));
    assert!(captured.len() < 1024 * 1024 + 128);
}

#[tokio::test]
async fn responses_budget_failure_is_saved_and_replayed_as_failed_not_complete() {
    let mut frames = delta(&"x".repeat(8192)).repeat(240);
    frames.push_str(done());
    let (address, store, key, _directory) = gateway(frames, false).await;
    let body = request(address, &key, true).await;
    assert!(body.contains("event: response.failed\n"));
    assert!(!body.contains("event: response.completed\n"));
    let terminal: Value = body
        .split("\n\n")
        .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
        .filter_map(|data| serde_json::from_str::<Value>(data).ok())
        .find(|event| event["type"] == "response.failed")
        .unwrap();
    let id = terminal["response"]["id"].as_str().unwrap();
    let client = reqwest::Client::new();
    let saved: Value = client
        .get(format!("http://{address}/v1/responses/{id}"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(saved["status"], "failed");
    assert_eq!(saved, terminal["response"]);
    assert_eq!(saved["output"], json!([]));
    assert!(
        saved["error"]["message"]
            .as_str()
            .unwrap()
            .contains("retention budget")
    );
    let replay = client
        .get(format!("http://{address}/v1/responses/{id}?stream=true"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(replay.contains("response.failed"));
    assert!(!replay.contains("response.completed"));
    assert!(replay.contains("\"delta\":\"xxxxxxxx"));
    assert!(replay.len() < 16 * 1024 * 1024);
    let row = store.requests().await.unwrap().remove(0);
    assert_eq!(row.status, "failed");
    assert!(
        store
            .attempts(&row.id)
            .await
            .unwrap()
            .last()
            .unwrap()
            .error
            .as_deref()
            .unwrap()
            .contains("retention budget")
    );
}

#[tokio::test]
async fn responses_budget_reserves_failure_for_initial_and_terminal_snapshots() {
    let (address, store, key, _directory) =
        gateway(format!("{}{}", delta("prefix"), done()), false).await;
    let client = reqwest::Client::new();
    for (instruction_bytes, initial_fits) in [(800 * 1024, true), (1024 * 1024 - 1024, false)] {
        // Escaped newlines make echoed snapshots larger than the source. Both
        // requests fit the inbound JSON limit; initial and terminal replay
        // costs must still be checked independently of text-delta retention.
        let body = client.post(format!("http://{address}/v1/responses"))
            .bearer_auth(&key)
            .json(&json!({"model":"chat","input":"hi","instructions":"\n".repeat(instruction_bytes),"stream":true}))
            .send().await.unwrap().text().await.unwrap();
        assert_eq!(body.contains("response.created"), initial_fits);
        assert!(body.contains("event: response.failed\n"));
        assert!(!body.contains("event: response.completed\n"));
        let terminal: Value = body
            .split("\n\n")
            .filter_map(|frame| frame.lines().find_map(|line| line.strip_prefix("data: ")))
            .filter_map(|data| serde_json::from_str::<Value>(data).ok())
            .find(|event| event["type"] == "response.failed")
            .unwrap();
        assert!(
            terminal["response"]["error"]["message"]
                .as_str()
                .unwrap()
                .contains("retention budget")
        );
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
        assert_eq!(saved, terminal["response"]);
        assert!(
            store
                .requests()
                .await
                .unwrap()
                .iter()
                .all(|row| row.status == "failed")
        );
    }
}
