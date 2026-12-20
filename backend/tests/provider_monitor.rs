use axum::{Router, routing::get};
use sepia_gateway::{NewProvider, ProviderProtocol, Store};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

#[tokio::test]
async fn provider_monitor_history_keeps_latest_checks_for_enabled_monitors() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("provider-monitor.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider_without_keys(NewProvider {
            name: "Monitored".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9000".into(),
            models: vec!["model".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .update_provider_monitor(provider.id, true, 60, 10, 1, 1)
        .await
        .unwrap();

    store
        .record_provider_monitor_check(provider.id, true, Some(120), None)
        .await
        .unwrap();
    store
        .record_provider_monitor_check(provider.id, false, Some(900), Some("upstream unavailable"))
        .await
        .unwrap();

    let history = store.provider_monitor_history(1).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].provider_id, provider.id);
    assert_eq!(history[0].status, "offline");
    assert_eq!(history[0].latency_ms, Some(900));
    assert_eq!(history[0].error, "upstream unavailable");
}

#[tokio::test]
async fn provider_monitor_history_endpoint_requires_session_and_returns_checks() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("provider-monitor-api.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider_without_keys(NewProvider {
            name: "Monitored API".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9000".into(),
            models: vec!["model".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .update_provider_monitor(provider.id, true, 60, 10, 1, 1)
        .await
        .unwrap();
    store
        .record_provider_monitor_check(provider.id, true, Some(42), None)
        .await
        .unwrap();

    let state = sepia_gateway::server::AppState::for_testing(store).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            sepia_gateway::server::app(state)
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let denied = client
        .get(url("/api/v1/providers/monitor/history"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);

    let initialized = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&serde_json::json!({
            "username": "admin",
            "password": "monitor-password",
            "token": "test"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(initialized.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&serde_json::json!({
            "username": "admin",
            "password": "monitor-password"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let response = client
        .get(url("/api/v1/providers/monitor/history?limit=1"))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.json::<Value>().await.unwrap();
    assert_eq!(body["checks"][0]["provider_id"], provider.id);
    assert_eq!(body["checks"][0]["status"], "online");
    assert_eq!(body["checks"][0]["latency_ms"], 42);
}

#[tokio::test]
async fn monitor_checks_the_base_address_instead_of_the_version_path() {
    let hits = Arc::new(Mutex::new(Vec::<String>::new()));
    let recorded = Arc::clone(&hits);
    let router = Router::new().route(
        "/",
        get(move || {
            let recorded = Arc::clone(&recorded);
            async move {
                recorded.lock().unwrap().push("/".to_string());
                "console"
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(axum::serve(listener, router).into_future());

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("monitor-base.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider_without_keys(NewProvider {
            name: "Versioned base".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint: format!("http://{address}/v1"),
            models: vec!["model".into()],
            plugin_id: None,
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let monitor = store
        .update_provider_monitor(provider.id, true, 5, 10, 1, 1)
        .await
        .unwrap();

    let state = sepia_gateway::server::AppState::for_testing(store).await;
    let changed =
        sepia_gateway::provider_monitor::check_provider(&state, provider.clone(), monitor, 10, &[])
            .await
            .unwrap();
    assert!(changed);

    assert_eq!(&*hits.lock().unwrap(), &["/".to_string()]);
    let history = state.store.provider_monitor_history(1).await.unwrap();
    assert_eq!(history[0].status, "online");
    assert_eq!(history[0].error, "");
    let monitor = state.store.provider_monitor(provider.id).await.unwrap();
    assert_eq!(monitor.status, "online");
    assert!(monitor.last_checked_at.is_some());
}
