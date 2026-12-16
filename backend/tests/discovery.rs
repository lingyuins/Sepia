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
    let (result, _) = discover_models(&reqwest::Client::new(), &provider, "secret").await;
    assert_eq!(result.unwrap(), vec!["example-model"]);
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
        let (result, _) = discover_models(&reqwest::Client::new(), &provider, "secret").await;
        assert_eq!(result.unwrap(), vec!["example-model"]);
    }
    let seen = paths.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert!(seen.iter().all(|path| path == "/v1/models"));
}

#[tokio::test]
async fn discovery_applies_static_headers_but_never_lets_them_override_auth() {
    use sepia_gateway::rewrite::{HeaderRule, RewriteConfig};
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let recorded = seen.clone();
    tokio::spawn(
        axum::serve(
            listener,
            Router::new().fallback(get(move |headers: axum::http::HeaderMap| {
                let recorded = recorded.clone();
                async move {
                    let value = |name: &str| {
                        headers
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                            .to_string()
                    };
                    recorded.lock().unwrap().push((
                        value("user-agent"),
                        value("x-draft"),
                        value("authorization"),
                    ));
                    Json(json!({"data":[{"id":"example-model"}]}))
                }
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
        rewrite: RewriteConfig {
            headers: vec![
                HeaderRule {
                    name: "User-Agent".into(),
                    value: "sepia-discovery".into(),
                },
                HeaderRule {
                    name: "X-Draft".into(),
                    value: "draft".into(),
                },
                HeaderRule {
                    name: "Authorization".into(),
                    value: "Bearer leaked".into(),
                },
            ],
            ..Default::default()
        },
    };
    let (result, _) = discover_models(&reqwest::Client::new(), &provider, "secret").await;
    assert_eq!(result.unwrap(), vec!["example-model"]);
    assert_eq!(
        seen.lock().unwrap().clone(),
        vec![(
            "sepia-discovery".to_string(),
            "draft".to_string(),
            "Bearer secret".to_string()
        )]
    );
}
