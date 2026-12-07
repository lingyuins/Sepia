use axum::{Json, Router, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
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

async fn setup() -> (
    SocketAddr,
    Store,
    String,
    Arc<Mutex<Vec<Value>>>,
    tempfile::TempDir,
) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let capture = calls.clone();
    let upstream = serve(Router::new().route("/v1/chat/completions", post(move |Json(body): Json<Value>| {
        capture.lock().unwrap().push(body);
        async { Json(json!({"id":"upstream","model":"served-model","choices":[{"index":0,"message":{"role":"assistant","content":"answer"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})) }
    }))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("history.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "history".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["served-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream",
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
            model: "served-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "history".into(),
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
    (address, store, key, calls, directory)
}

#[tokio::test]
async fn previous_response_inherits_the_actual_decoded_and_saved_model() {
    let (address, store, key, calls, _directory) = setup().await;
    let client = reqwest::Client::new();
    let url = format!("http://{address}/v1/responses");
    let first = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"model":"chat","input":"first"}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), 200);
    let first: Value = first.json().await.unwrap();
    let second = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"previous_response_id":first["id"],"input":"second"}))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200, "{}", second.text().await.unwrap());
    let second: Value = second.json().await.unwrap();
    assert_eq!(second["status"], "completed");
    assert_eq!(second["model"], "served-model");
    let stored = store
        .response(
            1,
            second["id"]
                .as_str()
                .unwrap()
                .strip_prefix("resp_")
                .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.request_json["model"], "chat");
    let third = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"previous_response_id":second["id"],"model":"chat","input":"third"}))
        .send()
        .await
        .unwrap();
    assert_eq!(third.status(), 200);
    for invalid in [Value::Null, json!(123), json!("")] {
        let rejected = client
            .post(&url)
            .bearer_auth(&key)
            .json(&json!({"previous_response_id":second["id"],"model":invalid,"input":"rejected"}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400);
    }
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|body| body["model"] == "served-model"));
    assert_eq!(calls[1]["messages"].as_array().unwrap().len(), 3);
    assert_eq!(calls[2]["messages"].as_array().unwrap().len(), 5);
}
