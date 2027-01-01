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
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &provider,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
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
        let (result, _) = discover_models(
            &reqwest::Client::new(),
            &provider,
            "secret",
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await;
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
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &provider,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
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

#[tokio::test]
async fn gemini_discovery_follows_next_page_token_and_keeps_all_models() {
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));
    let recorded = seen.clone();
    tokio::spawn(
        axum::serve(
            listener,
            Router::new().fallback(get(move |request: axum::extract::Request| {
                let recorded = recorded.clone();
                async move {
                    let query: HashMap<String, String> =
                        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                            .map(|(key, value)| (key.into_owned(), value.into_owned()))
                            .collect();
                    let page = query.get("pageToken").cloned();
                    recorded.lock().unwrap().push(query);
                    if page.as_deref() == Some("cursor 2") {
                        Json(json!({"models":[{"name":"models/gemini-two"}]}))
                    } else {
                        Json(json!({
                            "models":[{"name":"models/gemini-one"}],
                            "nextPageToken":"cursor 2"
                        }))
                    }
                }
            })),
        )
        .into_future(),
    );
    let provider = sepia_gateway::Provider {
        id: 1,
        name: "gemini".into(),
        protocol: ProviderProtocol::Gemini,
        endpoint: format!("http://{address}/v1beta"),
        models: vec![],
        key_count: 1,
        group_id: "official".into(),
        enabled: true,
        plugin_id: None,
        proxy_pool_id: None,
        rewrite: Default::default(),
    };
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &provider,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    assert_eq!(result.unwrap(), vec!["gemini-one", "gemini-two"]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!seen[0].contains_key("pageToken"));
    assert_eq!(
        seen[1].get("pageToken").map(String::as_str),
        Some("cursor 2")
    );
}

#[tokio::test]
async fn anthropic_discovery_follows_after_id_and_keeps_all_models() {
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<(HashMap<String, String>, String)>::new()));
    let recorded = seen.clone();
    tokio::spawn(
        axum::serve(
            listener,
            Router::new().fallback(get(move |request: axum::extract::Request| {
                let recorded = recorded.clone();
                async move {
                    let query: HashMap<String, String> =
                        url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                            .map(|(key, value)| (key.into_owned(), value.into_owned()))
                            .collect();
                    let api_key = request
                        .headers()
                        .get("x-api-key")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let after = query.get("after_id").cloned();
                    recorded.lock().unwrap().push((query, api_key));
                    if after.as_deref() == Some("cursor-2") {
                        Json(json!({
                            "data":[{"id":"claude-two"}],
                            "has_more":false,
                            "last_id":"cursor-2"
                        }))
                    } else {
                        Json(json!({
                            "data":[{"id":"claude-one"}],
                            "has_more":true,
                            "last_id":"cursor-2"
                        }))
                    }
                }
            })),
        )
        .into_future(),
    );
    let provider = sepia_gateway::Provider {
        id: 1,
        name: "anthropic".into(),
        protocol: ProviderProtocol::Anthropic,
        endpoint: format!("http://{address}"),
        models: vec![],
        key_count: 1,
        group_id: "official".into(),
        enabled: true,
        plugin_id: None,
        proxy_pool_id: None,
        rewrite: Default::default(),
    };
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &provider,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    assert_eq!(result.unwrap(), vec!["claude-one", "claude-two"]);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(!seen[0].0.contains_key("after_id"));
    assert_eq!(
        seen[1].0.get("after_id").map(String::as_str),
        Some("cursor-2")
    );
    assert!(seen.iter().all(|(_, key)| key.as_str() == "secret"));
}

#[tokio::test]
async fn pagination_anomalies_fail_instead_of_returning_partial_pages() {
    use axum::routing::get;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    tokio::spawn(
        axum::serve(
            listener,
            Router::new()
                .route(
                    "/v1/models",
                    get(move |request: axum::extract::Request| {
                        let counter = counter.clone();
                        async move {
                            let has_after = request.uri().query().is_some();
                            let page = counter.fetch_add(1, Ordering::SeqCst);
                            if has_after && page > 0 {
                                (
                                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                                    Json(json!({"error":"second page failed"})),
                                )
                            } else {
                                (
                                    axum::http::StatusCode::OK,
                                    Json(json!({
                                        "data":[{"id":"claude-one"}],
                                        "has_more":true,
                                        "last_id":"next"
                                    })),
                                )
                            }
                        }
                    }),
                )
                .route(
                    "/v1beta/models",
                    get(|| async {
                        Json(json!({
                            "models":[{"name":"models/gemini-one"}],
                            "nextPageToken":"same-cursor"
                        }))
                    }),
                ),
        )
        .into_future(),
    );
    let anthropic = sepia_gateway::Provider {
        id: 1,
        name: "anthropic".into(),
        protocol: ProviderProtocol::Anthropic,
        endpoint: format!("http://{address}"),
        models: vec![],
        key_count: 1,
        group_id: "official".into(),
        enabled: true,
        plugin_id: None,
        proxy_pool_id: None,
        rewrite: Default::default(),
    };
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &anthropic,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    let error = result.unwrap_err();
    assert!(error.contains("HTTP 500"), "{error}");

    let missing_cursor_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let missing_cursor_address = missing_cursor_listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            missing_cursor_listener,
            Router::new().fallback(get(|| async {
                Json(json!({"data":[{"id":"claude-one"}],"has_more":true}))
            })),
        )
        .into_future(),
    );
    let missing_cursor = sepia_gateway::Provider {
        endpoint: format!("http://{missing_cursor_address}"),
        ..anthropic.clone()
    };
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &missing_cursor,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    let error = result.unwrap_err();
    assert!(error.contains("last_id"), "{error}");

    let gemini = sepia_gateway::Provider {
        protocol: ProviderProtocol::Gemini,
        endpoint: format!("http://{address}/v1beta"),
        ..anthropic.clone()
    };
    let (result, _) = discover_models(
        &reqwest::Client::new(),
        &gemini,
        "secret",
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    let error = result.unwrap_err();
    assert!(error.contains("repeated"), "{error}");
}
