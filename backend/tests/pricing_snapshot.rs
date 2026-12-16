use axum::{Router, body::Body, response::Response, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::json;
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    net::TcpListener,
    sync::{Notify, mpsc},
};

async fn serve(router: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (address, task)
}

async fn delete_during_request(path: &str, stream: bool) {
    let (entered_tx, mut entered_rx) = mpsc::channel(1);
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    let (upstream, upstream_task) = serve(Router::new().fallback(post(move || {
        let entered = entered_tx.clone();
        let gate = gate.clone();
        async move {
            entered.send(()).await.unwrap();
            if stream {
                let body = async_stream::stream! {
                    yield Ok::<_, std::io::Error>("data: {\"id\":\"x\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"}}]}\n\n".to_string());
                    gate.notified().await;
                    yield Ok(format!("data: {}\n\ndata: [DONE]\n\n", json!({"id":"x","choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":4,"prompt_tokens_details":{"cached_tokens":2}}})));
                };
                Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(body)).unwrap()
            } else {
                gate.notified().await;
                Response::builder().header("content-type", "application/json").body(Body::from(json!({"id":"x","model":"priced","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"data":[],"usage":{"prompt_tokens":10,"completion_tokens":4,"total_tokens":14,"prompt_tokens_details":{"cached_tokens":2}}}).to_string())).unwrap()
            }
        }
    }))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("snapshot.db"))
        .await
        .unwrap();
    let endpoint = format!("http://{upstream}");
    let provider = store
        .create_provider(
            NewProvider {
                name: "upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: endpoint.clone(),
                models: vec!["priced".into(), "keep".into()],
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
        .set_model_price(provider.id, "priced", 1_000_000, 2_000_000, 500_000, 0)
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["*".into()],
            provider_id: provider.id,
            model: "priced".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "priced".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "budget".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 100_000,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    // An unrelated channel with the same model must affect neither admission
    // nor settlement, including cache terms. Its quote exceeds this key's budget.
    let other = store
        .create_provider(
            NewProvider {
                name: "other".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint,
                models: vec!["priced".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "other-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(other.id, "priced", 100_000_000_000, 100_000_000_000, 0, 0)
        .await
        .unwrap();
    let (gateway, gateway_task) = serve(app(AppState::for_testing(store.clone()).await)).await;
    let pending = tokio::spawn(reqwest::Client::new().post(format!("http://{gateway}{path}")).bearer_auth(&key.plaintext).json(&json!({"model":"chat","max_tokens":4,"messages":[{"role":"user","content":"hi"}],"input":"hi","stream":stream})).send());
    tokio::select! {
        entry = entered_rx.recv() => entry.unwrap(),
        _ = tokio::time::sleep(Duration::from_secs(4)) => panic!("the selected channel fits the budget"),
    }
    store.delete_provider(other.id).await.unwrap();
    store
        .patch_provider(
            provider.id,
            sepia_gateway::updates::ProviderPatch {
                models: Some(&["keep".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        store.model_cost("priced", 10, 4, 2, 0, true).await.unwrap(),
        0
    );
    release.notify_one();
    let response = pending.await.unwrap().unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(
        body.contains(if stream { "[DONE]" } else { "hello" }),
        "{body}"
    );
    let records = store.requests().await.unwrap();
    assert_eq!(records[0].status, "success");
    assert_eq!(records[0].cost_micros, 17);
    assert_eq!(store.amount_used(key.id).await.unwrap(), 17);
    let totals = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(totals["priced_requests"], 1);
    assert_eq!(totals["cost_micros"], 17);
    assert!(
        store
            .set_model_price(provider.id, "priced", 1, 1, 0, 0)
            .await
            .is_err()
    );
    store
        .set_model_price(provider.id, "keep", 1, 1, 0, 0)
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "keep", 1, 1, 0, 0)
        .await
        .unwrap();
    gateway_task.abort();
    upstream_task.abort();
}

#[tokio::test]
async fn json_retains_admitted_pricing_after_model_deletion() {
    tokio::time::timeout(
        Duration::from_secs(10),
        delete_during_request("/v1/chat/completions", false),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn sse_retains_admitted_pricing_after_model_deletion() {
    tokio::time::timeout(
        Duration::from_secs(10),
        delete_during_request("/v1/chat/completions", true),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn auxiliary_retains_admitted_pricing_after_model_deletion() {
    tokio::time::timeout(
        Duration::from_secs(10),
        delete_during_request("/v1/embeddings", false),
    )
    .await
    .unwrap();
}
