//! Outbound proxy pool: storage validation, passive health/ejection, provider
//! binding lifecycle, the admin API auth boundary, and real inference traffic
//! routed through a forward proxy. The forward-proxy trick mirrors the plugin
//! test: a reqwest client with `Proxy::all` sends `http://` targets to the proxy
//! in absolute form, so a server bound as the proxy entry sees the request only
//! when traffic actually went through the pool.
#[path = "support/scheduled_proxy.rs"]
mod scheduled_proxy;

use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    proxy::ProxyRuntime,
    server::{AppState, app},
    updates::ProviderUpdate,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Instant,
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
#[derive(Clone)]
struct PausedFeed {
    started: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    release: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    body: &'static str,
}

async fn paused_feed(
    body: &'static str,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let state = PausedFeed {
        started: Arc::new(Mutex::new(Some(started_tx))),
        release: Arc::new(tokio::sync::Mutex::new(Some(release_rx))),
        body,
    };
    let handler = any(move |State(state): State<PausedFeed>| async move {
        if let Some(started) = state.started.lock().unwrap().take() {
            let _ = started.send(());
        }
        if let Some(release) = state.release.lock().await.take() {
            let _ = release.await;
        }
        state.body
    });
    (
        serve(Router::new().fallback(handler).with_state(state)).await,
        started_rx,
        release_tx,
    )
}

#[tokio::test]
async fn stale_subscription_download_cannot_replace_updated_url_or_status() {
    let (old_feed, started, release) = paused_feed("http://127.0.0.1:8080\n").await;
    let new_feed = serve(Router::new().fallback(any(|| async { "http://127.0.0.2:8081\n" }))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("updated-subscription.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let sub = store
        .create_proxy_subscription(
            pool.id,
            &format!("http://{old_feed}/feed"),
            "raw",
            3600,
            true,
        )
        .await
        .unwrap();
    let refresh_store = store.clone();
    let refresh_keys = keys.clone();
    let sub_id = sub.id;
    let old_refresh = tokio::spawn(async move {
        refresh_store
            .refresh_proxy_subscription(
                sub_id,
                &reqwest::Client::new(),
                &refresh_keys,
                None,
                &sepia_gateway::traffic::TrafficMeter::new(),
            )
            .await
    });
    started.await.unwrap();

    store
        .update_proxy_subscription(
            pool.id,
            sub.id,
            Some(&format!("http://{new_feed}/feed")),
            "raw",
            3600,
            true,
        )
        .await
        .unwrap();
    store
        .refresh_proxy_subscription(
            sub.id,
            &reqwest::Client::new(),
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    release.send(()).unwrap();
    assert!(old_refresh.await.unwrap().is_err());

    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].host, "127.0.0.2");
    assert_eq!(entries[0].subscription_id, Some(sub.id));
    let current = store.proxy_subscription(pool.id, sub.id).await.unwrap();
    assert!(current.last_error.is_empty());
    assert_eq!(current.last_imported, 1);
    assert!(current.last_refreshed_at.is_some());
}

#[tokio::test]
async fn stale_subscription_download_cannot_cross_reused_id_or_pool_ownership() {
    let (old_feed, started, release) = paused_feed("http://127.0.0.1:8080\n").await;
    let replacement_feed =
        serve(Router::new().fallback(any(|| async { "http://127.0.0.2:8081\n" }))).await;
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("reused-subscription.db");
    let store = Store::connect(&db_path).await.unwrap();
    let keys = KeyStore::testing();
    let old_pool = store.create_proxy_pool("old", 3, 60).await.unwrap();
    let new_pool = store.create_proxy_pool("new", 3, 60).await.unwrap();
    let old = store
        .create_proxy_subscription(
            old_pool.id,
            &format!("http://{old_feed}/feed"),
            "raw",
            3600,
            true,
        )
        .await
        .unwrap();
    let db = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display()))
        .await
        .unwrap();
    let old_generation: String =
        sqlx::query_scalar("SELECT generation FROM proxy_subscriptions WHERE id = ?")
            .bind(old.id)
            .fetch_one(&db)
            .await
            .unwrap();

    let refresh_store = store.clone();
    let refresh_keys = keys.clone();
    let old_id = old.id;
    let old_refresh = tokio::spawn(async move {
        refresh_store
            .refresh_proxy_subscription(
                old_id,
                &reqwest::Client::new(),
                &refresh_keys,
                None,
                &sepia_gateway::traffic::TrafficMeter::new(),
            )
            .await
    });
    started.await.unwrap();
    store
        .delete_proxy_subscription(old_pool.id, old.id)
        .await
        .unwrap();
    let replacement = store
        .create_proxy_subscription(
            new_pool.id,
            &format!("http://{replacement_feed}/feed"),
            "raw",
            3600,
            true,
        )
        .await
        .unwrap();
    assert_eq!(
        replacement.id, old.id,
        "SQLite reused the deleted subscription id"
    );
    let new_generation: String =
        sqlx::query_scalar("SELECT generation FROM proxy_subscriptions WHERE id = ?")
            .bind(replacement.id)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_ne!(new_generation, old_generation);
    store
        .refresh_proxy_subscription(
            replacement.id,
            &reqwest::Client::new(),
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();

    release.send(()).unwrap();
    assert!(old_refresh.await.unwrap().is_err());
    assert!(store.proxy_entries(old_pool.id).await.unwrap().is_empty());
    let entries = store.proxy_entries(new_pool.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].host, "127.0.0.2");
    assert_eq!(entries[0].subscription_id, Some(replacement.id));
    let current = store
        .proxy_subscription(new_pool.id, replacement.id)
        .await
        .unwrap();
    assert!(current.last_error.is_empty());
    assert_eq!(current.last_imported, 1);
    assert!(current.last_refreshed_at.is_some());
}

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<Vec<String>>>);

/// A forward proxy that answers absolute-form requests itself. The recorded URI
/// is absolute (`http://target/...`) only when the client used it as a proxy.
async fn forward_proxy() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let uri = request.uri().to_string();
            hits.0.lock().unwrap().push(uri.clone());
            // An OpenAI provider tries Chat Completions then Responses; answer
            // each leg in its own wire shape so either can decode successfully.
            let body = if uri.contains("/responses") {
                json!({
                    "id":"resp_1","model":"upstream-model","status":"completed",
                    "output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"proxied"}]}],
                    "usage":{"input_tokens":2,"output_tokens":1}
                })
            } else {
                json!({
                    "id":"chat_1","model":"upstream-model",
                    "choices":[{"index":0,"message":{"role":"assistant","content":"proxied"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":2,"completion_tokens":1}
                })
            };
            axum::Json(body).into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    (address, hits)
}

async fn admin(address: SocketAddr, state: &AppState) -> (reqwest::Client, String) {
    let client = reqwest::Client::new();
    let url = format!("http://{address}");
    client
        .post(format!("{url}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":state.bootstrap_token}))
        .send()
        .await
        .unwrap();
    let login = client
        .post(format!("{url}/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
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
    (client, cookie)
}

#[tokio::test]
async fn default_plugin_selections_do_not_consume_provider_round_robin_slots() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect(&dir.path().join("independent.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("shared", 3, 60).await.unwrap();
    for port in [8111, 8112] {
        store
            .add_proxy_entry(pool.id, "http", "127.0.0.1", port, "", None, &keys)
            .await
            .unwrap();
    }
    let runtime = sepia_gateway::proxy::ProxyRuntime::shared();
    let mut sequence = Vec::new();
    for _ in 0..4 {
        let _ = runtime
            .select_default(&store, &keys, true, 10, false, reqwest::Client::new())
            .await;
        sequence.push(
            runtime
                .select(
                    &store,
                    &keys,
                    Some(pool.id),
                    true,
                    10,
                    reqwest::Client::new(),
                )
                .await
                .entry_id
                .unwrap(),
        );
    }
    assert_ne!(sequence[0], sequence[1]);
    assert_eq!(sequence[..2], sequence[2..]);
}

#[tokio::test]
async fn pool_and_entry_validation_and_secret_lifecycle() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("proxy.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();

    // Pool policy bounds and name requirement.
    assert!(store.create_proxy_pool("", 3, 60).await.is_err());
    assert!(store.create_proxy_pool("p", 0, 60).await.is_err());
    assert!(store.create_proxy_pool("p", 101, 60).await.is_err());
    assert!(store.create_proxy_pool("p", 3, 0).await.is_err());
    assert!(store.create_proxy_pool("p", 3, 3601).await.is_err());
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    assert_eq!(pool.entry_count, 0);
    assert!(pool.enabled);

    // Entry scheme/host/port validation.
    assert!(
        store
            .add_proxy_entry(pool.id, "ftp", "127.0.0.1", 8080, "", None, &keys)
            .await
            .is_err()
    );
    assert!(
        store
            .add_proxy_entry(pool.id, "http", "bad host", 8080, "", None, &keys)
            .await
            .is_err()
    );
    assert!(
        store
            .add_proxy_entry(pool.id, "http", "a/b", 8080, "", None, &keys)
            .await
            .is_err()
    );
    assert!(
        store
            .add_proxy_entry(pool.id, "http", "127.0.0.1", 0, "", None, &keys)
            .await
            .is_err()
    );
    assert!(
        store
            .add_proxy_entry(pool.id, "http", "127.0.0.1", 65536, "", None, &keys)
            .await
            .is_err()
    );
    // Adding to a missing pool is rejected.
    assert!(
        store
            .add_proxy_entry(9999, "http", "127.0.0.1", 8080, "", None, &keys)
            .await
            .is_err()
    );

    // Secret three-state: create with a password, keep on None, clear on "",
    // replace on a value. The credential never leaves the gateway (has_secret
    // only), and the serialized entry must not carry nonce/ciphertext.
    let entry = store
        .add_proxy_entry(
            pool.id,
            "socks5",
            "127.0.0.1",
            1080,
            "user",
            Some("p@ss"),
            &keys,
        )
        .await
        .unwrap();
    assert!(entry.has_secret);
    let wire = serde_json::to_value(&entry).unwrap();
    assert!(wire.get("secret_nonce").is_none());
    assert!(wire.get("secret_ciphertext").is_none());
    assert_eq!(wire["has_secret"], json!(true));

    store
        .update_proxy_entry(
            pool.id,
            entry.id,
            "socks5",
            "127.0.0.1",
            1080,
            "user",
            None,
            true,
            &keys,
        )
        .await
        .unwrap();
    let kept = store.proxy_entries(pool.id).await.unwrap().remove(0);
    assert!(kept.has_secret, "None keeps the stored credential");

    store
        .update_proxy_entry(
            pool.id,
            entry.id,
            "socks5",
            "127.0.0.1",
            1080,
            "user",
            Some(""),
            true,
            &keys,
        )
        .await
        .unwrap();
    let cleared = store.proxy_entries(pool.id).await.unwrap().remove(0);
    assert!(!cleared.has_secret, "empty string clears the credential");

    store
        .update_proxy_entry(
            pool.id,
            entry.id,
            "socks5",
            "127.0.0.1",
            1080,
            "user",
            Some("new"),
            true,
            &keys,
        )
        .await
        .unwrap();
    let replaced = store.proxy_entries(pool.id).await.unwrap().remove(0);
    assert!(replaced.has_secret);

    // Disabled entries are skipped by selection.
    store
        .update_proxy_entry(
            pool.id,
            entry.id,
            "socks5",
            "127.0.0.1",
            1080,
            "user",
            None,
            false,
            &keys,
        )
        .await
        .unwrap();
    let runtime = ProxyRuntime::shared();
    let direct = reqwest::Client::new();
    let selection = runtime
        .select(&store, &keys, Some(pool.id), true, 10, direct.clone())
        .await;
    assert!(
        selection.entry_id.is_none(),
        "disabled entry falls back to direct"
    );

    // Deleting an entry then the pool succeeds; unknown ids error.
    store.delete_proxy_entry(pool.id, entry.id).await.unwrap();
    assert!(store.delete_proxy_entry(pool.id, entry.id).await.is_err());
    assert!(store.proxy_entries(pool.id).await.unwrap().is_empty());
    store.delete_proxy_pool(pool.id).await.unwrap();
    assert!(store.delete_proxy_pool(pool.id).await.is_err());
    assert!(store.proxy_pool(pool.id).await.unwrap().is_none());
}

#[tokio::test]
async fn passive_health_ejects_then_recovers_and_selection_falls_back() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("health.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let entry = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 8080, "", None, &keys)
        .await
        .unwrap();
    let runtime = ProxyRuntime::shared();
    let direct = reqwest::Client::new();

    // Below threshold: still selectable, no cooldown.
    for _ in 0..2 {
        store
            .record_proxy_outcome(entry.id, false, 5, "connect error", 3, 60)
            .await
            .unwrap();
    }
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(health[&entry.id].consecutive_failures, 2);
    assert!(health[&entry.id].cooldown_until.is_none());
    let selection = runtime
        .select(&store, &keys, Some(pool.id), true, 10, direct.clone())
        .await;
    assert_eq!(selection.entry_id, Some(entry.id));

    // Third failure ejects: cooldown set, selection falls back to direct.
    store
        .record_proxy_outcome(entry.id, false, 5, "connect error", 3, 60)
        .await
        .unwrap();
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(health[&entry.id].consecutive_failures, 3);
    assert!(health[&entry.id].cooldown_until.is_some());
    let selection = runtime
        .select(&store, &keys, Some(pool.id), true, 10, direct.clone())
        .await;
    assert!(
        selection.entry_id.is_none(),
        "ejected entry falls back to direct"
    );

    // A success clears the streak and cooldown; selectable again.
    store
        .record_proxy_outcome(entry.id, true, 12, "", 3, 60)
        .await
        .unwrap();
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(health[&entry.id].consecutive_failures, 0);
    assert!(health[&entry.id].cooldown_until.is_none());
    assert_eq!(health[&entry.id].last_latency_ms, Some(12));
    let selection = runtime
        .select(&store, &keys, Some(pool.id), true, 10, direct.clone())
        .await;
    assert_eq!(selection.entry_id, Some(entry.id));

    // The master switch off always connects directly even with a healthy entry.
    let selection = runtime
        .select(&store, &keys, Some(pool.id), false, 10, direct.clone())
        .await;
    assert!(selection.entry_id.is_none());
    // No binding also connects directly.
    let selection = runtime
        .select(&store, &keys, None, true, 10, direct.clone())
        .await;
    assert!(selection.entry_id.is_none());
}

#[tokio::test]
async fn deleting_a_pool_detaches_bound_providers() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("detach.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "edge".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:9/v1".into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    assert_eq!(provider.proxy_pool_id, None);
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let models = vec!["m".to_string()];
    let rewrite = Default::default();
    store
        .update_provider(ProviderUpdate {
            id: provider.id,
            name: "edge",
            protocol: ProviderProtocol::OpenAI,
            endpoint: "http://127.0.0.1:9/v1",
            models: &models,
            group: "official",
            enabled: true,
            plugin_id: None,
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &rewrite,
        })
        .await
        .unwrap();
    let bound = store.providers().await.unwrap().remove(0);
    assert_eq!(bound.proxy_pool_id, Some(pool.id));

    // Deleting the pool detaches the provider in the same transaction.
    store.delete_proxy_pool(pool.id).await.unwrap();
    let detached = store.providers().await.unwrap().remove(0);
    assert_eq!(detached.proxy_pool_id, None);
}

#[tokio::test]
async fn proxy_pool_admin_api_requires_admin_and_round_trips() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("api.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let client = reqwest::Client::new();

    // Anonymous mutations are rejected.
    let denied = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .json(&json!({"name":"edge"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);

    let (client, cookie) = admin(address, &state).await;
    let created: Value = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"edge","fail_threshold":3,"cooldown_seconds":60}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pool_id = created["id"].as_i64().unwrap();
    assert_eq!(created["name"], "edge");

    // Invalid policy is a 400, never persisted.
    let invalid = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"bad","fail_threshold":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);

    let entry: Value = client
        .post(format!("{base}/api/v1/proxy-pools/{pool_id}/entries"))
        .header("cookie", &cookie)
        .json(&json!({"scheme":"http","host":"127.0.0.1","port":8080,"username":"u","secret":"p"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let entry_id = entry["id"].as_i64().unwrap();
    assert_eq!(entry["has_secret"], json!(true));
    assert!(entry.get("secret_nonce").is_none());

    // Omitting secret on update keeps it; the list never exposes credentials.
    client
        .put(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/entries/{entry_id}"
        ))
        .header("cookie", &cookie)
        .json(&json!({"scheme":"http","host":"127.0.0.1","port":8080,"username":"u"}))
        .send()
        .await
        .unwrap();
    let entries: Value = client
        .get(format!("{base}/api/v1/proxy-pools/{pool_id}/entries"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(entries[0]["has_secret"], json!(true));

    // Health endpoint responds (empty before any traffic).
    let health: Value = client
        .get(format!("{base}/api/v1/proxy-pools/{pool_id}/health"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(health.as_object().unwrap().is_empty());

    // Disable then delete the pool.
    client
        .post(format!("{base}/api/v1/proxy-pools/{pool_id}/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled":false}))
        .send()
        .await
        .unwrap();
    let deleted = client
        .delete(format!("{base}/api/v1/proxy-pools/{pool_id}"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let pools: Value = client
        .get(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(pools.as_array().unwrap().is_empty());
}

#[tokio::test]
async fn inference_routes_through_the_bound_proxy_pool() {
    let (proxy_addr, proxy_hits) = forward_proxy().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("inference.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    // The provider endpoint is a target the forward proxy answers itself; it
    // need not be reachable because proxied requests never connect to it.
    let provider = store
        .create_provider(
            NewProvider {
                name: "edge".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://inference-target.test/v1".into(),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &keys,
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
            list_members: true,
            candidates: vec![(provider.id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let plaintext = store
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

    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    store
        .add_proxy_entry(
            pool.id,
            "http",
            "127.0.0.1",
            proxy_addr.port() as i64,
            "",
            None,
            &keys,
        )
        .await
        .unwrap();
    let models = vec!["upstream-model".to_string()];
    let rewrite = Default::default();
    store
        .update_provider(ProviderUpdate {
            id: provider.id,
            name: "edge",
            protocol: ProviderProtocol::OpenAI,
            endpoint: "http://inference-target.test/v1",
            models: &models,
            group: "official",
            enabled: true,
            plugin_id: None,
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &rewrite,
        })
        .await
        .unwrap();
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();

    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "proxied");

    // The forward proxy saw the inference request in absolute form.
    {
        let seen = proxy_hits.0.lock().unwrap();
        assert_eq!(seen.len(), 1, "inference must go through the bound pool");
        assert!(
            seen[0].starts_with("http://inference-target.test/v1/chat/completions"),
            "expected absolute-form proxy request, got {}",
            seen[0]
        );
    }

    // A successful proxied attempt records health against the entry.
    let entries = store.proxy_entries(pool.id).await.unwrap();
    let health = store.proxy_health(pool.id).await.unwrap();
    let entry_health = &health[&entries[0].id];
    assert_eq!(entry_health.consecutive_failures, 0);
    assert!(entry_health.last_latency_ms.is_some());
}

#[tokio::test]
async fn concurrent_failures_increment_atomically_to_eject() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("race.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    // Threshold 4: a SELECT-then-UPSERT race would let concurrent failures read
    // the same streak and overwrite it, so the count could stall below 4 forever.
    let pool = store.create_proxy_pool("edge", 4, 60).await.unwrap();
    let entry = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 8080, "", None, &keys)
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for _ in 0..4 {
        let store = store.clone();
        let entry_id = entry.id;
        tasks.push(tokio::spawn(async move {
            store
                .record_proxy_outcome(entry_id, false, 5, "connect error", 4, 60)
                .await
                .unwrap();
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&entry.id].consecutive_failures, 4,
        "every concurrent failure must increment the streak exactly once"
    );
    assert!(
        health[&entry.id].cooldown_until.is_some(),
        "reaching the threshold ejects the entry"
    );
}

#[tokio::test]
async fn slow_upstream_timeout_never_ejects_a_healthy_proxy() {
    // The forward proxy accepts the absolute-form request and then hangs: the
    // proxy forwarded fine, the upstream is just slow. The first-byte timeout
    // must not count against proxy health.
    let proxy_hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            hits.0.lock().unwrap().push(request.uri().to_string());
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
            axum::Json(json!({"never":"sent"})).into_response()
        },
    );
    let proxy_addr = serve(
        Router::new()
            .fallback(handler)
            .with_state(proxy_hits.clone()),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("timeout.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "edge".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://slow-target.test/v1".into(),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &keys,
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
            list_members: true,
            candidates: vec![(provider.id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let plaintext = store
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
    let pool = store.create_proxy_pool("edge", 1, 60).await.unwrap();
    store
        .add_proxy_entry(
            pool.id,
            "http",
            "127.0.0.1",
            proxy_addr.port() as i64,
            "",
            None,
            &keys,
        )
        .await
        .unwrap();
    let models = vec!["upstream-model".to_string()];
    let rewrite = Default::default();
    store
        .update_provider(ProviderUpdate {
            id: provider.id,
            name: "edge",
            protocol: ProviderProtocol::OpenAI,
            endpoint: "http://slow-target.test/v1",
            models: &models,
            group: "official",
            enabled: true,
            plugin_id: None,
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &rewrite,
        })
        .await
        .unwrap();
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    store
        .set_setting("first_byte_timeout_seconds", &json!(1))
        .await
        .unwrap();
    // One attempt only, so the single timeout is observed in isolation.
    store.set_setting("max_attempts", &json!(1)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    {
        let seen = proxy_hits.0.lock().unwrap();
        assert_eq!(seen.len(), 1, "the proxy must have forwarded the request");
    }
    // The proxy forwarded; a slow upstream must leave its health untouched.
    let entries = store.proxy_entries(pool.id).await.unwrap();
    let health = store.proxy_health(pool.id).await.unwrap();
    // No row at all means no failure was recorded; a row with streak 0 and no
    // cooldown would also be acceptable. Either way the proxy was never ejected.
    match health.get(&entries[0].id) {
        None => {}
        Some(entry_health) => {
            assert_eq!(
                entry_health.consecutive_failures, 0,
                "a first-byte timeout must never count against a healthy proxy"
            );
            assert!(entry_health.cooldown_until.is_none());
        }
    }
}

/// A subscription feed server whose body can be swapped between refreshes.
async fn feed_server(body: Arc<Mutex<String>>) -> SocketAddr {
    serve(
        Router::new()
            .fallback(any(
                move |State(body): State<Arc<Mutex<String>>>| async move {
                    body.lock().unwrap().clone()
                },
            ))
            .with_state(body),
    )
    .await
}

#[tokio::test]
async fn subscription_refresh_preserves_tunnel_ids_and_health_across_scheme_case_changes() {
    use base64::{Engine, engine::general_purpose::STANDARD};

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("case.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let vmess = STANDARD.encode(r#"{"add":"vm.example","port":443,"id":"CaseSensitive"}"#);
    let ss = STANDARD.encode("aes-128-gcm:Example");
    // The plain proxy keeps the feed non-empty even if both tunnels are lost.
    let list = |vm: &str, shadowsocks: &str| {
        format!("http://plain.example:8080\n{vm}://{vmess}\n{shadowsocks}://{ss}@ss.example:8388")
    };
    let body = Arc::new(Mutex::new(list("vmess", "ss")));
    let feed = feed_server(body.clone()).await;
    let subscription = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}/sub"), "raw", 3600, true)
        .await
        .unwrap();
    let client = sepia_gateway::proxy_feed::feed_client().unwrap();
    let original = store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    assert_eq!((original.last_imported, original.last_skipped), (3, 0));
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 3);
    for entry in &entries {
        store
            .record_proxy_outcome(entry.id, false, 5, "test", 3, 60)
            .await
            .unwrap();
    }

    *body.lock().unwrap() = list("VMESS", "Ss");
    let refreshed = store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    assert_eq!((refreshed.last_imported, refreshed.last_skipped), (3, 0));
    let current = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(current.len(), entries.len());
    let health = store.proxy_health(pool.id).await.unwrap();
    for entry in entries {
        let kept = current.iter().find(|node| node.id == entry.id).unwrap();
        assert_eq!(kept.scheme, entry.scheme);
        assert_eq!(kept.local_port, entry.local_port);
        assert_eq!(health[&entry.id].consecutive_failures, 1);
    }
}

#[tokio::test]
async fn subscription_refresh_merges_by_identity_and_removal_keeps_static_entries() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("subs.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let body = Arc::new(Mutex::new(
        "http://u:p@127.0.0.1:8080\nsocks5://127.0.0.1:1080\nvmess://eyJhZGQiOiJ4In0=\n"
            .to_string(),
    ));
    let feed = feed_server(body.clone()).await;
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    // A static entry must survive every subscription refresh and removal.
    let static_entry = store
        .add_proxy_entry(pool.id, "http", "static.example", 3128, "", None, &keys)
        .await
        .unwrap();
    let subscription = store
        .create_proxy_subscription(
            pool.id,
            &format!("http://{feed}/sub?token=secret"),
            "auto",
            3600,
            true,
        )
        .await
        .unwrap();
    // The wire shape masks the token-bearing URL.
    assert!(!subscription.url_masked.contains("secret"));
    assert!(!subscription.url_masked.contains("token"));

    let client = sepia_gateway::proxy_feed::feed_client().unwrap();
    let refreshed = store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    assert_eq!(refreshed.last_imported, 2);
    assert_eq!(
        refreshed.last_skipped, 1,
        "the vmess tunnel node is skipped and counted"
    );
    assert!(refreshed.last_error.is_empty());
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 3);
    let http_entry = entries
        .iter()
        .find(|e| e.host == "127.0.0.1" && e.port == 8080)
        .unwrap();
    assert_eq!(http_entry.source, "subscription");
    assert_eq!(http_entry.subscription_id, Some(subscription.id));
    assert!(http_entry.has_secret);
    let http_id = http_entry.id;
    // Give the imported entry a failure streak; identity merge must keep it.
    store
        .record_proxy_outcome(http_id, false, 5, "boom", 3, 60)
        .await
        .unwrap();

    // Second refresh: same http node with a rotated password, socks node gone,
    // one new node. Identity (scheme,host,port,username) keeps the entry id and
    // health; the vanished node is removed; the new node is appended.
    *body.lock().unwrap() = "http://u:p2@127.0.0.1:8080\nsocks5h://127.0.0.1:1081\n".to_string();
    let refreshed = store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    assert_eq!(refreshed.last_imported, 2);
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 3, "static + rotated http + new socks5h");
    assert!(
        entries.iter().any(|e| e.id == http_id),
        "identity keeps the entry id"
    );
    assert!(
        entries.iter().all(|e| e.port != 1080),
        "vanished node removed"
    );
    assert!(
        entries
            .iter()
            .any(|e| e.scheme == "socks5h" && e.port == 1081)
    );
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&http_id].consecutive_failures, 1,
        "health survives the identity merge"
    );

    // A failed fetch records last_error and leaves entries untouched.
    *body.lock().unwrap() = String::new();
    let dead = store
        .create_proxy_subscription(pool.id, "http://127.0.0.1:1/dead", "raw", 3600, true)
        .await
        .unwrap();
    // A failed fetch reports Err (never a false success) and leaves entries
    // untouched; last_error records the URL-free classification.
    let failure = store
        .refresh_proxy_subscription(
            dead.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap_err();
    assert!(failure.contains("connection failed"), "{failure}");
    let dead = store.proxy_subscription(pool.id, dead.id).await.unwrap();
    assert!(!dead.last_error.is_empty());
    assert_eq!(store.proxy_entries(pool.id).await.unwrap().len(), 3);
    store
        .delete_proxy_subscription(pool.id, dead.id)
        .await
        .unwrap();

    // Deleting the subscription removes only its own entries.
    store
        .delete_proxy_subscription(pool.id, subscription.id)
        .await
        .unwrap();
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].id, static_entry.id);
}

#[tokio::test]
async fn subscription_admin_api_round_trips_and_masks_the_url() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("subs-api.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let pool: Value = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"edge"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pool_id = pool["id"].as_i64().unwrap();

    // Invalid URL / format / interval are 400.
    for bad in [
        json!({"url":"ftp://x/y"}),
        json!({"url":"http://x/y","format":"yaml"}),
        json!({"url":"http://x/y","refresh_seconds":5}),
        json!({}),
    ] {
        let denied = client
            .post(format!("{base}/api/v1/proxy-pools/{pool_id}/subscriptions"))
            .header("cookie", &cookie)
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 400, "bad input: {bad}");
    }

    let body = Arc::new(Mutex::new("http://127.0.0.1:8080\n".to_string()));
    let feed = feed_server(body).await;
    let created: Value = client
        .post(format!("{base}/api/v1/proxy-pools/{pool_id}/subscriptions"))
        .header("cookie", &cookie)
        .json(&json!({"url":format!("http://{feed}/sub?token=secret"),"format":"auto","refresh_seconds":3600}))
        .send().await.unwrap().json().await.unwrap();
    let sub_id = created["id"].as_i64().unwrap();
    assert!(
        !created.to_string().contains("token=secret"),
        "wire never exposes the feed token"
    );

    // Manual refresh runs as a job; its result imports the node and reports
    // the counts.
    let refreshed = refresh_to_end(&client, &base, &cookie, pool_id, sub_id).await;
    assert_eq!(refreshed["result"]["last_imported"], json!(1));
    assert_eq!(refreshed["result"]["last_skipped"], json!(0));

    // Omitting url on update keeps the stored link; the entry survives.
    client
        .put(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/subscriptions/{sub_id}"
        ))
        .header("cookie", &cookie)
        .json(&json!({"format":"raw","refresh_seconds":7200,"enabled":true}))
        .send()
        .await
        .unwrap();
    let refreshed = refresh_to_end(&client, &base, &cookie, pool_id, sub_id).await;
    assert_eq!(
        refreshed["result"]["last_imported"],
        json!(1),
        "kept URL still fetches"
    );

    // Anonymous mutations are rejected.
    let anonymous = reqwest::Client::new()
        .post(format!("{base}/api/v1/proxy-pools/{pool_id}/subscriptions"))
        .json(&json!({"url":"http://x/y"}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    // Deleting the subscription removes its imported entries.
    client
        .delete(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/subscriptions/{sub_id}"
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    let entries: Value = client
        .get(format!("{base}/api/v1/proxy-pools/{pool_id}/entries"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(entries.as_array().unwrap().is_empty());
}

/// POSTs the manual refresh and follows its job until it ends (the gateway
/// answers `202` at once and the job runs off the request); returns the final
/// snapshot, whose `result` carries the refreshed subscription.
async fn refresh_to_end(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    pool_id: i64,
    sub_id: i64,
) -> Value {
    let path = format!("{base}/api/v1/proxy-pools/{pool_id}/subscriptions/{sub_id}/refresh");
    let response = client
        .post(&path)
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        202,
        "the refresh answers with its job at once"
    );
    follow_refresh(client, &path, cookie).await
}

/// Reads the subscription's newest refresh job until its phase is terminal
/// (at most 10 s) and returns that snapshot.
async fn follow_refresh(client: &reqwest::Client, path: &str, cookie: &str) -> Value {
    for _ in 0..100 {
        let snapshot: Value = client
            .get(path)
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if !matches!(
            snapshot["phase"].as_str(),
            Some("downloading" | "parsing" | "merging")
        ) {
            return snapshot;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the refresh job did not end within 10 s");
}

/// A feed server that sends the first part of its body at once and holds the
/// rest until released, so a refresh can be caught mid-download with a known
/// `Content-Length`.
#[derive(Clone)]
struct GatedFeed {
    first: &'static str,
    rest: &'static str,
    started: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
    release: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
}

async fn gated_feed(
    first: &'static str,
    rest: &'static str,
) -> (
    SocketAddr,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
) {
    use axum::body::{Body, Bytes};
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let state = GatedFeed {
        first,
        rest,
        started: Arc::new(Mutex::new(Some(started_tx))),
        release: Arc::new(tokio::sync::Mutex::new(Some(release_rx))),
    };
    let handler = any(move |State(state): State<GatedFeed>| async move {
        let length = (state.first.len() + state.rest.len()).to_string();
        let release = state.release.lock().await.take();
        let stream = futures_util::stream::unfold(
            (state, 0u8, release),
            |(state, step, mut release)| async move {
                match step {
                    // The first part lands at once; the rest waits for the release.
                    0 => {
                        if let Some(started) = state.started.lock().unwrap().take() {
                            let _ = started.send(());
                        }
                        Some((
                            Ok::<_, std::convert::Infallible>(Bytes::from_static(
                                state.first.as_bytes(),
                            )),
                            (state, 1, release),
                        ))
                    }
                    1 => {
                        if let Some(release) = release.as_mut() {
                            let _ = release.await;
                        }
                        Some((
                            Ok(Bytes::from_static(state.rest.as_bytes())),
                            (state, 2, None),
                        ))
                    }
                    _ => None,
                }
            },
        );
        (
            [
                (axum::http::header::CONTENT_TYPE, "text/plain".to_string()),
                (axum::http::header::CONTENT_LENGTH, length),
            ],
            Body::from_stream(stream),
        )
    });
    (
        serve(Router::new().fallback(handler).with_state(state)).await,
        started_rx,
        release_tx,
    )
}

/// The console's manual refresh is a job: `POST` answers `202` at once while
/// the feed is slow, `GET` follows the download bytes and phases, and
/// `DELETE` cancels without touching the subscription's stored state or
/// entries. A refresh that runs to the end merges the nodes.
#[tokio::test]
async fn manual_refresh_runs_as_a_job_with_progress_and_can_be_cancelled() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("refresh-job.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let pool: Value = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"edge"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pool_id = pool["id"].as_i64().unwrap();
    let first = "http://u:p@127.0.0.1:8080\n";
    let rest = "socks5://127.0.0.1:1080\nvmess://eyJhZGQiOiJ4In0=\n";
    let (feed, started, release) = gated_feed(first, rest).await;
    let created: Value = client
        .post(format!("{base}/api/v1/proxy-pools/{pool_id}/subscriptions"))
        .header("cookie", &cookie)
        .json(&json!({"url":format!("http://{feed}/sub?token=secret"),"format":"auto","refresh_seconds":3600}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sub_id = created["id"].as_i64().unwrap();
    let path = format!("{base}/api/v1/proxy-pools/{pool_id}/subscriptions/{sub_id}/refresh");

    // Before any manual refresh there is no job and nothing can be cancelled.
    let none: Value = client
        .get(&path)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(none.is_null(), "{none}");
    let conflict = client
        .delete(&path)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), 409);
    // A subscription id from another pool never starts a job.
    let other: Value = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"other"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let foreign = client
        .post(format!(
            "{base}/api/v1/proxy-pools/{}/subscriptions/{sub_id}/refresh",
            other["id"].as_i64().unwrap()
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), 404);
    assert!(
        state.proxy_refresh_jobs.get(sub_id).is_none(),
        "a foreign pool id must not start a job"
    );

    use tokio::sync::broadcast::error::TryRecvError;
    let mut events = state.events.subscribe();

    // POST answers at once while the feed holds the rest of its body.
    let accepted = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.post(&path).header("cookie", &cookie).send(),
    )
    .await
    .expect("POST must answer while the feed is slow")
    .unwrap();
    assert_eq!(accepted.status(), 202);
    let job: Value = accepted.json().await.unwrap();
    assert_eq!(job["phase"], json!("downloading"), "{job}");
    assert_eq!(job["subscription_id"], json!(sub_id));
    assert_eq!(job["pool_id"], json!(pool_id));
    assert!(job["result"].is_null() && job["error"].is_null());
    started.await.unwrap();
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    let maintenance = state.maintenance();
    assert!(
        maintenance
            .enter(std::time::Duration::from_millis(20))
            .await
            .is_err()
    );
    // GET follows the download: the bytes read so far and the known total.
    let mut snapshot = Value::Null;
    for _ in 0..50 {
        snapshot = client
            .get(&path)
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if snapshot["bytes_done"] == json!(first.len()) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(snapshot["phase"], json!("downloading"), "{snapshot}");
    assert_eq!(snapshot["bytes_done"], json!(first.len()));
    assert_eq!(snapshot["bytes_total"], json!(first.len() + rest.len()));
    assert_eq!(snapshot["started_at"], job["started_at"]);

    // DELETE cancels: the job ends cancelled and nothing was stored.
    let cancelled = client
        .delete(&path)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), 202);
    let ended = follow_refresh(&client, &path, &cookie).await;
    assert_eq!(ended["phase"], json!("cancelled"), "{ended}");
    assert_eq!(
        ended["error"],
        json!("proxy subscription refresh cancelled")
    );
    assert!(ended["result"].is_null());
    maintenance
        .enter(std::time::Duration::from_secs(1))
        .await
        .unwrap();
    let subscription = store.proxy_subscription(pool_id, sub_id).await.unwrap();
    assert_eq!(subscription.last_error, "", "a cancel records no error");
    assert!(
        subscription.last_refreshed_at.is_none(),
        "a cancel does not count as a refresh"
    );
    assert!(
        store.proxy_entries(pool_id).await.unwrap().is_empty(),
        "a cancelled refresh must not merge"
    );

    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    // The cancelled fetch closed the feed side; a second refresh is not held
    // and ends done with the merged nodes and the counts on its result.
    drop(release);
    let done = refresh_to_end(&client, &base, &cookie, pool_id, sub_id).await;
    assert_eq!(done["phase"], json!("done"), "{done}");
    assert!(done["error"].is_null());
    assert_eq!(done["result"]["last_imported"], json!(2));
    assert_eq!(done["result"]["last_skipped"], json!(1));
    assert_eq!(done["result"]["last_error"], json!(""));
    let subscription = store.proxy_subscription(pool_id, sub_id).await.unwrap();
    assert!(subscription.last_refreshed_at.is_some());
    assert_eq!(subscription.last_imported, 2);
    assert_eq!(store.proxy_entries(pool_id).await.unwrap().len(), 2);

    let domains = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(domains, ["providers", "routes"]);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    // Deleting the subscription forgets its finished job: a reused id never
    // reports the deleted feed's outcome.
    let removed = client
        .delete(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/subscriptions/{sub_id}"
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 200);
    let forgotten: Value = client
        .get(&path)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(forgotten.is_null(), "{forgotten}");
    assert!(
        state.proxy_refresh_jobs.get(sub_id).is_none(),
        "a deleted subscription keeps no refresh job"
    );
}
#[tokio::test]
async fn paste_import_creates_static_nodes_and_is_idempotent() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("import.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();

    // A valid vmess share link (v2rayN base64 JSON), a trojan link, a plain
    // http proxy URI, and an unsupported scheme that must be skipped.
    let vmess_json = json!({"add":"node.example","port":443,"id":"b831381d-6324-4d53-ad4f-8cda48b30811","aid":0,"scy":"auto","net":"tcp","tls":""});
    use base64::Engine;
    let vmess = format!(
        "vmess://{}",
        base64::engine::general_purpose::STANDARD.encode(vmess_json.to_string())
    );
    let body = format!(
        "{vmess}\ntrojan://pass@edge.example:8443\nhttp://u:p@127.0.0.1:8080\nftp://nope/x\n"
    );
    let (imported, skipped) = store
        .import_proxy_nodes(pool.id, &body, &keys)
        .await
        .unwrap();
    assert_eq!(imported, 3);
    assert_eq!(skipped, 1);

    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 3);
    let tunnel = entries
        .iter()
        .find(|entry| entry.scheme == "vmess")
        .unwrap();
    assert!(tunnel.is_tunnel);
    assert_eq!(tunnel.source, "static");
    assert_eq!(tunnel.subscription_id, None);
    assert!(tunnel.local_port.is_some(), "inlet port assigned at import");
    let spec = tunnel.tunnel_spec(&keys).unwrap().unwrap();
    assert_eq!(spec["type"], "vmess");
    assert_eq!(spec["server"], "node.example");
    let plain = entries.iter().find(|entry| entry.scheme == "http").unwrap();
    assert!(!plain.is_tunnel);
    assert!(plain.has_secret);

    // Re-pasting the same links is idempotent: same identity, nothing new.
    let (imported_again, _) = store
        .import_proxy_nodes(pool.id, &body, &keys)
        .await
        .unwrap();
    assert_eq!(imported_again, 0);
    assert_eq!(store.proxy_entries(pool.id).await.unwrap().len(), 3);

    // Empty body is rejected; unknown pool is rejected.
    assert!(
        store
            .import_proxy_nodes(pool.id, "   ", &keys)
            .await
            .is_err()
    );
    assert!(store.import_proxy_nodes(9999, &body, &keys).await.is_err());
}

#[tokio::test]
async fn paste_import_admin_api_round_trips_and_requires_admin() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("import-api.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let pool: Value = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"airport"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pool_id = pool["id"].as_i64().unwrap();

    let body = "trojan://pass@edge.example:8443\nhttp://127.0.0.1:8080\nhttp://two.example:0\n";
    let anonymous = reqwest::Client::new()
        .post(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/entries/import"
        ))
        .json(&json!({"body":body}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    let imported: Value = client
        .post(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/entries/import"
        ))
        .header("cookie", &cookie)
        .json(&json!({"body":body}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imported["imported"], json!(2));
    assert_eq!(imported["skipped"], json!(1));

    let entries: Value = client
        .get(format!("{base}/api/v1/proxy-pools/{pool_id}/entries"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let array = entries.as_array().unwrap();
    assert_eq!(array.len(), 2);
    let tunnel = array
        .iter()
        .find(|entry| entry["scheme"] == "trojan")
        .unwrap();
    assert_eq!(tunnel["is_tunnel"], json!(true));
    assert_eq!(tunnel["source"], "static");
    assert!(tunnel["local_port"].as_i64().unwrap() >= 19000);
    assert!(tunnel.get("tunnel_nonce").is_none(), "spec never exposed");

    // Empty body is a 400.
    let empty = client
        .post(format!(
            "{base}/api/v1/proxy-pools/{pool_id}/entries/import"
        ))
        .header("cookie", &cookie)
        .json(&json!({"body":"  "}))
        .send()
        .await
        .unwrap();
    assert_eq!(empty.status(), 400);
}

/// Bind a single-key OpenAI provider (one route candidate) to a pool. The
/// endpoint target need not be reachable: proxied requests never connect to it.
async fn single_key_provider_on_pool(
    store: &Store,
    keys: &KeyStore,
    endpoint: &str,
    pool_id: Option<i64>,
) -> (i64, String) {
    let provider = store
        .create_provider(
            NewProvider {
                name: "edge".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: endpoint.into(),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            keys,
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
            list_members: true,
            candidates: vec![(provider.id, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let plaintext = store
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
    let models = vec!["upstream-model".to_string()];
    let rewrite = Default::default();
    store
        .update_provider(ProviderUpdate {
            id: provider.id,
            name: "edge",
            protocol: ProviderProtocol::OpenAI,
            endpoint,
            models: &models,
            group: "official",
            enabled: true,
            plugin_id: None,
            mode: "single",
            proxy_pool_id: pool_id,
            rewrite: &rewrite,
        })
        .await
        .unwrap();
    (provider.id, plaintext)
}

#[tokio::test]
async fn proxy_connect_failure_rotates_nodes_without_cooling_the_single_key() {
    // The first pool entry points at 127.0.0.1:1, which always refuses (nothing
    // binds a privileged port; tests only bind ephemeral :0 ports). The second
    // is a live forward proxy. With ONE provider key, cooling the key on the
    // proxy's connect failure would strand the request for 60 s (the next leg
    // finds no usable key) and the pool's redundancy would be useless. The
    // gated skip must let the very next leg rotate to the healthy node.
    let (proxy_addr, proxy_hits) = forward_proxy().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("rotate.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let dead_entry = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 1, "", None, &keys)
        .await
        .unwrap();
    let live_entry = store
        .add_proxy_entry(
            pool.id,
            "http",
            "127.0.0.1",
            proxy_addr.port() as i64,
            "",
            None,
            &keys,
        )
        .await
        .unwrap();
    let (_, plaintext) =
        single_key_provider_on_pool(&store, &keys, "http://rotate-target.test/v1", Some(pool.id))
            .await;
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let started = Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "the second node must serve the request"
    );
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "proxied");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "rotation must be immediate, not a 60 s key cooldown wait"
    );
    // The dead entry's connect failure was recorded against the entry; the
    // live node then served the request on the very next leg (the Responses
    // leg, since an OpenAI provider tries Chat then Responses).
    {
        let seen = proxy_hits.0.lock().unwrap();
        assert_eq!(seen.len(), 1, "only the healthy node forwards");
        assert!(seen[0].starts_with("http://rotate-target.test/v1/responses"));
    }
    let health = store.proxy_health(pool.id).await.unwrap();
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(health[&dead_entry.id].consecutive_failures, 1);
    assert_eq!(health[&live_entry.id].consecutive_failures, 0);
    // The single key was never cooled: both attempts ran back to back.
    assert!(state.key_health.lock().await.cooldowns.is_empty());
    assert_eq!(attempts.len(), 2, "retry leg + success, no cooldown gap");
    assert_eq!(attempts[0].status, "retry");
    assert_eq!(attempts[1].status, "success");
}

#[tokio::test]
async fn direct_connect_failure_still_cools_the_key() {
    // No proxy binding: a connection-level failure keeps the existing key
    // cooldown semantics (the gate must not change direct behavior).
    // Port 1 is a privileged loopback port nothing binds: a deterministic
    // connection refusal, immune to ephemeral-port reuse by parallel tests.
    let dead: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("direct.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let endpoint = format!("http://{dead}");
    let (provider_id, plaintext) =
        single_key_provider_on_pool(&store, &keys, &endpoint, None).await;
    store.set_setting("max_attempts", &json!(1)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let health = state.key_health.lock().await;
    let keys = store.provider_keys(provider_id).await.unwrap();
    assert_eq!(keys.len(), 1);
    assert!(
        health.cooldowns.contains_key(&keys[0].id),
        "a direct connect failure must still cool the key"
    );
}

/// A pool entry answering 407 (proxy auth required) must rotate to the next
/// node, not terminate the client request. The dead entry's 407 is charged to
/// its health; the live node then serves the request.
#[tokio::test]
async fn pool_407_rotates_to_the_next_node() {
    let auth_hits = Hits::default();
    let auth_handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            hits.0.lock().unwrap().push(request.uri().to_string());
            (
                axum::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                axum::Json(json!({"error":"proxy auth"})),
            )
                .into_response()
        },
    );
    let auth_proxy = serve(
        Router::new()
            .fallback(auth_handler)
            .with_state(auth_hits.clone()),
    )
    .await;
    let (live_addr, live_hits) = forward_proxy().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("p407.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let auth_entry = store
        .add_proxy_entry(
            pool.id,
            "http",
            "127.0.0.1",
            auth_proxy.port() as i64,
            "",
            None,
            &keys,
        )
        .await
        .unwrap();
    let live_entry = store
        .add_proxy_entry(
            pool.id,
            "http",
            "127.0.0.1",
            live_addr.port() as i64,
            "",
            None,
            &keys,
        )
        .await
        .unwrap();
    let (_, plaintext) =
        single_key_provider_on_pool(&store, &keys, "http://rotate-target.test/v1", Some(pool.id))
            .await;
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        200,
        "the 407 node must not terminate the request"
    );
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "proxied");
    // The 407 was charged to the auth entry; the live node cleared its streak.
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(health[&auth_entry.id].consecutive_failures, 1);
    assert_eq!(health[&live_entry.id].consecutive_failures, 0);
    assert_eq!(auth_hits.0.lock().unwrap().len(), 1);
    assert_eq!(live_hits.0.lock().unwrap().len(), 1);
}

/// A direct upstream's own 407 is terminal per endpoint (the retry gate is
/// pool-entry-only): the walk still advances the remaining dual-endpoint leg
/// once, then fails the request. It must never be retried as a proxy fault.
#[tokio::test]
async fn direct_upstream_407_is_not_retried_as_a_proxy_fault() {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            hits.0
                .lock()
                .unwrap()
                .push(request.uri().path().to_string());
            (
                axum::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                axum::Json(json!({"error":"upstream proxy auth"})),
            )
                .into_response()
        },
    );
    let upstream = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("d407.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let (_, plaintext) =
        single_key_provider_on_pool(&store, &keys, &format!("http://{upstream}/v1"), None).await;
    store.set_setting("max_attempts", &json!(4)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503, "a direct 407 earns no extra round");
    // Two calls are the PRE-EXISTING dual-endpoint legs (Chat then Responses):
    // a direct 407 is not in the retry set, so a non-last leg still advances
    // to the other endpoint. It must never enter the 407 proxy-fault retry
    // loop (budget 4 would allow more rounds); the exhausted walk then ends.
    assert_eq!(hits.0.lock().unwrap().len(), 2);
}

/// A failed subscription fetch must never leak the account token embedded in
/// the URL into `last_error` (readable by every role via GET subscriptions).
#[tokio::test]
async fn subscription_fetch_error_never_leaks_the_url_token() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("suberr.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    // Port 1 refuses deterministically; the URL carries a secret account token.
    let secret_url = "http://127.0.0.1:1/feed?token=SUPERSECRETTOKEN123";
    let subscription = store
        .create_proxy_subscription(pool.id, secret_url, "auto", 3600, true)
        .await
        .unwrap();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .unwrap();
    let failure = store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap_err();
    assert!(failure.contains("connection failed"), "{failure}");
    assert!(
        !failure.contains("SUPERSECRETTOKEN123"),
        "error leaked the token: {failure}"
    );
    assert!(
        !failure.contains("127.0.0.1"),
        "error leaked the host: {failure}"
    );
    let refreshed = store
        .proxy_subscription(pool.id, subscription.id)
        .await
        .unwrap();
    assert!(
        !refreshed.last_error.is_empty(),
        "a failure must be recorded"
    );
    assert!(
        !refreshed.last_error.contains("SUPERSECRETTOKEN123"),
        "last_error leaked the token: {}",
        refreshed.last_error
    );
    assert!(
        !refreshed.last_error.contains("127.0.0.1"),
        "last_error leaked the host: {}",
        refreshed.last_error
    );
    assert!(refreshed.last_error.contains("connection failed"));
}

/// Deleting a subscription while its refresh is in flight must not resurrect
/// its entries as orphans: the merge re-checks existence inside its transaction.
#[tokio::test]
async fn deleting_a_subscription_mid_refresh_leaves_no_orphan_entries() {
    // A feed server that delays its response so the deletion lands first.
    let body = "http://127.0.0.1:8080\nsocks5://127.0.0.1:1080\n";
    let handler = any(move || async move {
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        body
    });
    let feed = serve(Router::new().fallback(handler)).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("orphan.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let subscription = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}/feed"), "raw", 3600, true)
        .await
        .unwrap();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let refresh_store = store.clone();
    let refresh_keys = keys.clone();
    let sub_id = subscription.id;
    let handle = tokio::spawn(async move {
        refresh_store
            .refresh_proxy_subscription(
                sub_id,
                &client,
                &refresh_keys,
                None,
                &sepia_gateway::traffic::TrafficMeter::new(),
            )
            .await
    });
    // Let the fetch start, then delete the subscription before the merge.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    store
        .delete_proxy_subscription(pool.id, subscription.id)
        .await
        .unwrap();
    let result = handle.await.unwrap();
    assert!(
        result.is_err(),
        "refresh of a deleted subscription must fail"
    );
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert!(
        entries.is_empty(),
        "deleted subscription must leave no orphan entries, got {}",
        entries.len()
    );
}

#[tokio::test]
async fn concurrent_subscription_merges_serialize_on_one_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("concurrent-merge.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let feed = feed_server(Arc::new(Mutex::new("http://127.0.0.1:8080".into()))).await;
    let sub = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}"), "raw", 60, true)
        .await
        .unwrap();
    let client = reqwest::Client::new();
    let meter = sepia_gateway::traffic::TrafficMeter::new();
    let results = futures_util::future::join_all(
        (0..8).map(|_| store.refresh_proxy_subscription(sub.id, &client, &keys, None, &meter)),
    )
    .await;
    for result in results {
        result.unwrap();
    }
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].host, "127.0.0.1");
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("concurrent-merge.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER reject_merge BEFORE UPDATE ON proxy_entries BEGIN SELECT RAISE(FAIL, 'merge rejected'); END")
        .execute(&db)
        .await
        .unwrap();
    let failed = store
        .refresh_proxy_subscription(
            sub.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await;
    assert!(failed.is_err());
    assert!(
        store
            .proxy_subscription(pool.id, sub.id)
            .await
            .unwrap()
            .last_error
            .contains("merge rejected")
    );
}

/// Concurrent imports allocate distinct inlet ports (the allocation is one
/// atomic UPDATE, not a racy SELECT MAX + UPDATE).
#[tokio::test]
async fn concurrent_tunnel_imports_allocate_distinct_ports() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ports.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let mut handles = Vec::new();
    for index in 0..8 {
        let store = store.clone();
        let keys = keys.clone();
        handles.push(tokio::spawn(async move {
            let node = sepia_gateway::proxy_feed::FeedNode {
                scheme: "ss".into(),
                host: format!("n{index}.example"),
                port: 8388,
                username: String::new(),
                password: String::new(),
                tunnel: Some(json!({
                    "type":"socks","server":"127.0.0.1","server_port":1080,"version":"5"
                })),
            };
            store.add_tunnel_entry(pool.id, None, &node, &keys).await
        }));
    }
    let mut ports = Vec::new();
    for handle in handles {
        let entry = handle.await.unwrap().unwrap();
        ports.push(entry.local_port.unwrap());
    }
    ports.sort();
    let unique: std::collections::HashSet<_> = ports.iter().collect();
    assert_eq!(
        unique.len(),
        8,
        "duplicate inlet ports allocated: {ports:?}"
    );
    assert!(ports.iter().all(|port| *port >= 19000));
}

/// Creating an entry with enabled:false must persist disabled (the admin
/// create handler honors EntryInput.enabled, not the store's always-on default).
#[tokio::test]
async fn created_entry_honors_disabled_flag() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("disabled.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let (client, cookie) = admin(address, &state).await;
    let base = format!("http://{address}");
    let pool: Value = client
        .post(format!("{base}/api/v1/proxy-pools"))
        .header("cookie", &cookie)
        .json(&json!({"name":"edge","fail_threshold":3,"cooldown_seconds":60}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pool_id = pool["id"].as_i64().unwrap();
    let entry: Value = client
        .post(format!("{base}/api/v1/proxy-pools/{pool_id}/entries"))
        .header("cookie", &cookie)
        .json(&json!({"scheme":"http","host":"127.0.0.1","port":8080,"enabled":false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(entry["enabled"], json!(false));
    let stored = store.proxy_entries(pool_id).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert!(!stored[0].enabled, "disabled flag must persist on create");
}

/// An out-of-range route attempt budget must be rejected BEFORE any write:
/// a 400 must not leave a half-created route behind.
#[tokio::test]
async fn invalid_route_budget_is_rejected_before_any_write() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("budget.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let (provider_id, _) =
        single_key_provider_on_pool(&store, &keys, "http://127.0.0.1:1/v1", None).await;
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let (client, cookie) = admin(address, &state).await;
    let base = format!("http://{address}");
    let rejected = client
        .post(format!("{base}/api/v1/routes"))
        .header("cookie", &cookie)
        .json(&json!({
            "slug":"bad-budget","name":"bad","description":"","patterns":["bad-budget"],
            "candidates":[[provider_id,"upstream-model"]],"max_attempts":65
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let routes = store.routes().await.unwrap();
    assert!(
        !routes.iter().any(|route| route.slug == "bad-budget"),
        "a rejected budget must not create the route"
    );
}

/// M4: the plain entry API cannot carry an encrypted sing-box spec, so a
/// tunnel scheme is rejected on create; an existing entry can never switch
/// between the plain and tunnel classes, and a tunnel node's address is
/// owned by its subscription spec (editing host/port would diverge from it).
#[tokio::test]
async fn entry_api_rejects_tunnel_schemes_and_class_changes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("tunnel-api.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    // Create with a tunnel scheme is refused (no spec can be supplied here).
    let rejected = store
        .add_proxy_entry(pool.id, "vmess", "v.example.com", 443, "", None, &keys)
        .await
        .unwrap_err();
    assert!(
        rejected.contains("imported via subscriptions"),
        "{rejected}"
    );
    assert!(store.proxy_entries(pool.id).await.unwrap().is_empty());
    // A plain entry exists; turning it into a tunnel scheme is refused.
    let plain = store
        .add_proxy_entry(pool.id, "http", "p.example.com", 8080, "", None, &keys)
        .await
        .unwrap();
    let class_change = store
        .update_proxy_entry(
            pool.id,
            plain.id,
            "trojan",
            "p.example.com",
            8080,
            "",
            None,
            true,
            &keys,
        )
        .await
        .unwrap_err();
    assert!(
        class_change.contains("between plain and tunnel"),
        "{class_change}"
    );
    // A real tunnel node (imported via the feed path) cannot have its address
    // edited through the entry API, nor be converted back to a plain scheme.
    let node = sepia_gateway::proxy_feed::FeedNode {
        scheme: "ss".into(),
        host: "s.example.com".into(),
        port: 8388,
        username: String::new(),
        password: String::new(),
        tunnel: Some(
            json!({"type":"shadowsocks","server":"s.example.com","server_port":8388,"method":"aes-256-gcm","password":"pw"}),
        ),
    };
    let tunnel = store
        .add_tunnel_entry(pool.id, None, &node, &keys)
        .await
        .unwrap();
    assert!(tunnel.is_tunnel);
    let address_edit = store
        .update_proxy_entry(
            pool.id,
            tunnel.id,
            "ss",
            "other.example.com",
            8388,
            "",
            None,
            true,
            &keys,
        )
        .await
        .unwrap_err();
    assert!(
        address_edit.contains("owned by its subscription spec"),
        "{address_edit}"
    );
    let to_plain = store
        .update_proxy_entry(
            pool.id,
            tunnel.id,
            "http",
            "s.example.com",
            8388,
            "",
            None,
            true,
            &keys,
        )
        .await
        .unwrap_err();
    assert!(to_plain.contains("between plain and tunnel"), "{to_plain}");
}

/// L6: inlet ports are the LOWEST free ≥19000, so deleting a middle node
/// releases its port for reuse instead of monotonically climbing toward the
/// 65535 ceiling (which a long-lived gateway with churn would eventually hit).
#[tokio::test]
async fn tunnel_port_allocation_reuses_the_lowest_free_port() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("port-reuse.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let mut ids = Vec::new();
    for index in 0..3 {
        let node = sepia_gateway::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: format!("n{index}.example"),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(
                json!({"type":"shadowsocks","server":format!("n{index}.example"),"server_port":8388,"method":"aes-256-gcm","password":"pw"}),
            ),
        };
        let entry = store
            .add_tunnel_entry(pool.id, None, &node, &keys)
            .await
            .unwrap();
        ids.push(entry.id);
    }
    let entries = store.proxy_entries(pool.id).await.unwrap();
    let mut ports: Vec<i64> = entries.iter().map(|e| e.local_port.unwrap()).collect();
    ports.sort();
    assert!(ports.iter().all(|port| (19000..=65535).contains(port)));
    assert!(ports.windows(2).all(|pair| pair[0] != pair[1]));
    let released = entries
        .iter()
        .find(|entry| entry.id == ids[1])
        .unwrap()
        .local_port;
    // Deleting a middle node makes its port available again.
    store.delete_proxy_entry(pool.id, ids[1]).await.unwrap();
    let node = sepia_gateway::proxy_feed::FeedNode {
        scheme: "ss".into(),
        host: "new.example".into(),
        port: 8388,
        username: String::new(),
        password: String::new(),
        tunnel: Some(
            json!({"type":"shadowsocks","server":"new.example","server_port":8388,"method":"aes-256-gcm","password":"pw"}),
        ),
    };
    let reused = store
        .add_tunnel_entry(pool.id, None, &node, &keys)
        .await
        .unwrap();
    assert_eq!(reused.local_port, released, "released port must be reused");
}

#[tokio::test]
async fn occupied_tunnel_inlet_is_reallocated_before_startup() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("port-collision.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    store
        .import_proxy_nodes(pool.id, "trojan://pw@edge.example:443", &keys)
        .await
        .unwrap();
    let entry = store.proxy_entries(pool.id).await.unwrap().remove(0);
    let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let initial = occupied.local_addr().unwrap().port() as i64;
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("port-collision.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE proxy_entries SET local_port = ? WHERE id = ?")
        .bind(initial)
        .bind(entry.id)
        .execute(&db)
        .await
        .unwrap();
    let (recovered, reserved) = store.reserve_tunnel_port(entry.id).await.unwrap();
    assert_ne!(recovered, initial);
    assert_eq!(
        store.proxy_entries(pool.id).await.unwrap()[0].local_port,
        Some(recovered)
    );
    drop(reserved);
    drop(occupied);
}

/// N1: a parsed-but-empty feed (airport outage / all-unsupported types) must
/// report Err — never a false success — and must NOT wipe the existing nodes
/// through the vanished-node delete.
#[tokio::test]
async fn empty_feed_refresh_fails_and_keeps_existing_nodes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("empty-feed.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let body = Arc::new(Mutex::new("http://u:p@127.0.0.1:8080\n".to_string()));
    let feed = feed_server(body.clone()).await;
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    let subscription = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}/sub"), "raw", 3600, true)
        .await
        .unwrap();
    let client = sepia_gateway::proxy_feed::feed_client().unwrap();
    store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    let original = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(original.len(), 1);
    for invalid in ["http://two.example:0", "not-a-proxy://x"] {
        *body.lock().unwrap() = invalid.to_string();
        let failure = store
            .refresh_proxy_subscription(
                subscription.id,
                &client,
                &keys,
                None,
                &sepia_gateway::traffic::TrafficMeter::new(),
            )
            .await
            .unwrap_err();
        assert!(failure.contains("no usable nodes"), "{failure}");
        let entries = store.proxy_entries(pool.id).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, original[0].id);
        assert_eq!(entries[0].host, original[0].host);
        assert_eq!(entries[0].port, 8080);
        assert!(entries[0].enabled);
        let refreshed = store
            .proxy_subscription(pool.id, subscription.id)
            .await
            .unwrap();
        assert_eq!(refreshed.last_error, failure);
    }
}

/// M3: catalog discovery through a pool records proxy health against the
/// entry that served. A connection-level fault charges the dead entry; the
/// provider's single key is NOT cooled (the proxy failed, not the key).
#[tokio::test]
async fn discovery_connect_fault_charges_the_proxy_entry_not_the_key() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("discovery-health.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("edge", 3, 60).await.unwrap();
    // Port 1 refuses deterministically (nothing binds a privileged port).
    let dead = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 1, "", None, &keys)
        .await
        .unwrap();
    let (provider_id, _) = single_key_provider_on_pool(
        &store,
        &keys,
        "http://discovery-target.test/v1",
        Some(pool.id),
    )
    .await;
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let (client, cookie) = admin(address, &state).await;
    let base = format!("http://{address}");
    let response = client
        .post(format!("{base}/api/v1/providers/{provider_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        502,
        "discovery through a dead proxy fails"
    );
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&dead.id].consecutive_failures, 1,
        "the connect fault must charge the proxy entry"
    );
    // The provider key was never cooled: the proxy, not the key, failed.
    assert!(state.key_health.lock().await.cooldowns.is_empty());
}

#[tokio::test]
async fn candidates_respect_subscription_and_entry_switches_independently() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("pool.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let pool = store.create_proxy_pool("routing", 2, 60).await.unwrap();
    let manual = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 8080, "", None, &keys)
        .await
        .unwrap();
    let feed = feed_server(Arc::new(Mutex::new("http://127.0.0.1:8081".into()))).await;
    let subscription = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}/"), "raw", 3600, true)
        .await
        .unwrap();
    let client = sepia_gateway::proxy_feed::feed_client().unwrap();
    store
        .refresh_proxy_subscription(
            subscription.id,
            &client,
            &keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    let imported = store
        .proxy_entries(pool.id)
        .await
        .unwrap()
        .into_iter()
        .find(|entry| entry.subscription_id == Some(subscription.id))
        .unwrap();
    let candidate_ids = async || {
        store
            .candidates(pool.id, &keys, &Default::default())
            .await
            .unwrap()
            .into_iter()
            .map(|entry| entry.entry_id)
            .collect::<Vec<_>>()
    };
    assert_eq!(candidate_ids().await, [manual.id, imported.id]);

    store
        .update_proxy_subscription(pool.id, subscription.id, None, "raw", 3600, false)
        .await
        .unwrap();
    assert_eq!(candidate_ids().await, [manual.id]);
    assert_eq!(store.proxy_entries(pool.id).await.unwrap().len(), 2);
    store
        .set_proxy_entry_enabled(pool.id, manual.id, false)
        .await
        .unwrap();
    assert!(candidate_ids().await.is_empty());

    store
        .update_proxy_subscription(pool.id, subscription.id, None, "raw", 3600, true)
        .await
        .unwrap();
    assert_eq!(candidate_ids().await, [imported.id]);
    store
        .set_proxy_entry_enabled(pool.id, imported.id, false)
        .await
        .unwrap();
    assert!(candidate_ids().await.is_empty());
}

#[tokio::test]
async fn scheduled_plain_rotation_advances_version_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("scheduled.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store).await;
    scheduled_proxy::assert_scheduled_merges(&state).await;
}

#[tokio::test]
async fn scheduled_merge_rolls_back_on_update_failure_and_repairs_unreadable_values() {
    use scheduled_proxy::plain_node;
    use sepia_gateway::proxy_refresh::refresh_scheduled_subscription;
    use tokio::sync::broadcast::error::TryRecvError;

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("rollback.db");
    let store = Store::connect(&path).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let database = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let pool = store.create_proxy_pool("Rollback", 3, 60).await.unwrap();
    let pair = |revision| format!("{}\nhttp://127.0.0.1:8002", plain_node(revision));
    let body = Arc::new(Mutex::new(pair(1)));
    let feed = feed_server(body.clone()).await;
    let sub = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}"), "raw", 3600, true)
        .await
        .unwrap();
    store
        .refresh_proxy_subscription(
            sub.id,
            &client,
            &state.keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    let id = store.proxy_entries(pool.id).await.unwrap()[0].id;

    let check = async |input: String, expected: Option<bool>, present: bool| {
        *body.lock().unwrap() = input;
        let mut events = state.events.subscribe();
        let before = store.config_version().await.unwrap();
        let result = refresh_scheduled_subscription(&state, sub.id, &client).await;
        assert_eq!(result.ok(), expected);
        let entries = store.proxy_entries(pool.id).await.unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, id);
        assert_eq!(entries[0].has_secret, present);
        let status = store.proxy_subscription(pool.id, sub.id).await.unwrap();
        assert_eq!(status.last_error.is_empty(), expected.is_some());
        let after = store.config_version().await.unwrap();
        if expected == Some(true) {
            assert_eq!(after, before + 1);
            assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
        } else {
            assert_eq!(after, before);
        }
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    };
    check(String::new(), None, true).await;
    // Abort the second update after the first node has lost its value.
    sqlx::query("CREATE TRIGGER stop_merge BEFORE UPDATE ON proxy_entries WHEN OLD.port = 8002 BEGIN SELECT RAISE(ABORT, 'stop merge'); END")
        .execute(&database).await.unwrap();
    check(pair(0), None, true).await;
    sqlx::query("DROP TRIGGER stop_merge")
        .execute(&database)
        .await
        .unwrap();
    check(pair(0), Some(true), false).await;
    check(pair(1), Some(true), true).await;
    sqlx::query("UPDATE proxy_entries SET secret_ciphertext = '' WHERE id = ?")
        .bind(id)
        .execute(&database)
        .await
        .unwrap();
    check(pair(1), Some(true), true).await;
    check(pair(1), Some(false), true).await;
}

#[tokio::test]
async fn stale_or_deleted_scheduled_download_cannot_publish() {
    use sepia_gateway::proxy_refresh::refresh_scheduled_subscription;
    use tokio::sync::broadcast::error::TryRecvError;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("stale.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let pool = store.create_proxy_pool("Stale", 3, 60).await.unwrap();
    for delete in [false, true] {
        let (feed, started, release) = paused_feed("http://127.0.0.1:8001").await;
        let sub = store
            .create_proxy_subscription(pool.id, &format!("http://{feed}"), "raw", 3600, true)
            .await
            .unwrap();
        let mut events = state.events.subscribe();
        let before = store.config_version().await.unwrap();
        let (result, ()) = tokio::join!(
            refresh_scheduled_subscription(&state, sub.id, &client),
            async {
                tokio::time::timeout(std::time::Duration::from_secs(5), started)
                    .await
                    .unwrap()
                    .unwrap();
                if delete {
                    store
                        .delete_proxy_subscription(pool.id, sub.id)
                        .await
                        .unwrap();
                } else {
                    store
                        .update_proxy_subscription(pool.id, sub.id, None, "raw", 7200, true)
                        .await
                        .unwrap();
                }
                release.send(()).unwrap();
            }
        );
        assert!(result.is_err());
        assert!(store.proxy_entries(pool.id).await.unwrap().is_empty());
        if !delete {
            let current = store.proxy_subscription(pool.id, sub.id).await.unwrap();
            assert_eq!(current.refresh_seconds, 7200);
            assert!(current.last_error.is_empty() && current.last_refreshed_at.is_none());
        }
        assert_eq!(store.config_version().await.unwrap(), before);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }
}

#[tokio::test]
async fn scheduled_tunnel_reencryption_keeps_health_and_spec_changes_publish() {
    use sepia_gateway::proxy_refresh::refresh_scheduled_subscription;
    use tokio::sync::broadcast::error::TryRecvError;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("tunnel-merge.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let pool = store.create_proxy_pool("Tunnel", 3, 60).await.unwrap();
    let node = |revision| {
        let mut url = url::Url::parse("trojan://127.0.0.1:8100").unwrap();
        url.set_username(&format!("row{revision}")).unwrap();
        url.to_string()
    };
    let body = Arc::new(Mutex::new(node(1)));
    let feed = feed_server(body.clone()).await;
    let sub = store
        .create_proxy_subscription(pool.id, &format!("http://{feed}"), "raw", 3600, true)
        .await
        .unwrap();
    store
        .refresh_proxy_subscription(
            sub.id,
            &client,
            &state.keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    let original = store.proxy_entries(pool.id).await.unwrap().remove(0);
    assert!(original.is_tunnel);
    store
        .record_proxy_outcome(original.id, false, 5, "offline", 3, 60)
        .await
        .unwrap();
    let mut events = state.events.subscribe();
    let before = store.config_version().await.unwrap();
    assert!(
        !refresh_scheduled_subscription(&state, sub.id, &client)
            .await
            .unwrap()
    );
    let same = store.proxy_entries(pool.id).await.unwrap().remove(0);
    assert_eq!(
        (same.id, same.local_port),
        (original.id, original.local_port)
    );
    assert_eq!(
        store.proxy_health(pool.id).await.unwrap()[&same.id].consecutive_failures,
        1
    );
    assert_eq!(store.config_version().await.unwrap(), before);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    *body.lock().unwrap() = node(2);
    assert!(
        refresh_scheduled_subscription(&state, sub.id, &client)
            .await
            .unwrap()
    );
    let entries = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_ne!(entries[0].id, original.id);
    assert_eq!(store.config_version().await.unwrap(), before + 1);
    assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}
