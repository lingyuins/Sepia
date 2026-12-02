use axum::{Json, Router, routing::get};
use sepia_gateway::{ProviderProtocol, discovery::discover_models};
use serde_json::json;
use tokio::net::TcpListener;

#[tokio::test]
async fn discovery_uses_protocol_credentials_and_returns_ids() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            Router::new().fallback(get(|| async {
                Json(json!({"data":[{"id":"example-model"}]}))
            })),
        )
        .into_future(),
    );
    let provider = sepia_gateway::Provider {
        id: 1,
        name: "test".into(),
        protocol: ProviderProtocol::OpenAI,
        endpoint: format!("http://{address}/v1"),
        models: vec![],
        key_count: 1,
        group_id: "official".into(),
        enabled: true,
        plugin_id: None,
        proxy_pool_id: None,
        rewrite: Default::default(),
    };
    assert_eq!(
        discover_models(&reqwest::Client::new(), &provider, "secret")
            .await
            .unwrap(),
        vec!["example-model"]
    );
}

// The raw host and the versioned base must hit the same catalog path.
#[tokio::test]
async fn discovery_accepts_raw_and_versioned_endpoints() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let paths = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let seen = paths.clone();
    tokio::spawn(
        axum::serve(
            listener,
            Router::new().fallback(get(move |request: axum::extract::Request| {
                let seen = seen.clone();
                async move {
                    seen.lock().unwrap().push(request.uri().path().to_string());
                    Json(json!({"data":[{"id":"example-model"}]}))
                }
            })),
        )
        .into_future(),
    );
    for endpoint in [
        format!("http://{address}"),
        format!("http://{address}/v1"),
        format!("http://{address}/v1/"),
    ] {
        let provider = sepia_gateway::Provider {
            id: 1,
            name: "test".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint,
            models: vec![],
            key_count: 1,
            group_id: "official".into(),
            enabled: true,
            plugin_id: None,
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        assert_eq!(
            discover_models(&reqwest::Client::new(), &provider, "secret")
                .await
                .unwrap(),
            vec!["example-model"]
        );
    }
    let seen = paths.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|path| path == "/v1/models"));
}
