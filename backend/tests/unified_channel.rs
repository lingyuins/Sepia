use axum::{
    Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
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

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<Vec<(String, String)>>>);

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

fn chat_reply() -> Value {
    json!({"id":"chat_1","model":"upstream-model","choices":[{"index":0,"message":{"role":"assistant","content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})
}

// An upstream that fails every inference leg with 500 but can serve a model
// catalog, recording the bearer secret of every hit.
async fn failing_upstream() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = get(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let secret = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().path().to_string(), secret));
            axum::Json(json!({"data":[{"id":"upstream-model"}]})).into_response()
        },
    );
    let inference = post(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let secret = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().path().to_string(), secret));
            axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response()
        },
    );
    let address = serve(
        Router::new()
            .fallback(inference)
            .route("/v1/models", handler)
            .with_state(hits.clone()),
    )
    .await;
    (address, hits)
}

async fn healthy_upstream() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = get(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let secret = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().path().to_string(), secret));
            axum::Json(json!({"data":[{"id":"upstream-model"}]})).into_response()
        },
    );
    let inference = post(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let secret = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().path().to_string(), secret));
            axum::Json(chat_reply()).into_response()
        },
    );
    let address = serve(
        Router::new()
            .fallback(inference)
            .route("/v1/models", handler)
            .with_state(hits.clone()),
    )
    .await;
    (address, hits)
}

// Keep the TempDir alive in the caller while pooled connections use the files.
async fn unified_store(
    db: &str,
    first: SocketAddr,
    second: SocketAddr,
) -> (Store, String, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join(db)).await.unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "unified".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{first}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "unified".into(),
                rewrite: Default::default(),
            },
            "first-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let second_endpoint = store
        .append_provider_endpoint(provider.id, &format!("http://{second}"))
        .await
        .unwrap();
    store
        .add_provider_key(
            provider.id,
            "second-secret",
            None,
            Some(second_endpoint),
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
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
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
    (store, key, directory)
}

async fn gateway(store: &Store) -> SocketAddr {
    serve(app(AppState::for_testing(store.clone()).await)).await
}

#[tokio::test]
async fn unified_channel_fails_over_to_the_second_address() {
    let (first, first_hits) = failing_upstream().await;
    let (second, second_hits) = healthy_upstream().await;
    let (store, key, _directory) = unified_store("failover.db", first, second).await;
    let address = gateway(&store).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "recovered"
    );
    // The first address's key fails both legs; the second address's own key
    // (not the first address's) serves the recovered reply.
    {
        let first = first_hits.0.lock().unwrap();
        assert!(!first.is_empty());
        assert!(
            first
                .iter()
                .all(|(_, secret)| secret == "Bearer first-secret")
        );
    }
    {
        let second = second_hits.0.lock().unwrap();
        assert!(
            second
                .iter()
                .any(|(_, secret)| secret == "Bearer second-secret")
        );
    }
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.last().unwrap().status, "success");
    assert!(attempts.iter().any(|attempt| attempt.status == "retry"));
}

#[tokio::test]
async fn terminal_http_error_tries_the_next_address_after_both_legs() {
    let first = serve(Router::new().fallback(post(|| async {
        axum::http::StatusCode::UNPROCESSABLE_ENTITY
    })))
    .await;
    let (second, hits) = healthy_upstream().await;
    let (store, key, _directory) = unified_store("terminal-address.db", first, second).await;
    let address = gateway(&store).await;
    let result = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(hits.0.lock().unwrap().len(), 1);
    let attempts = store
        .attempts(&store.requests().await.unwrap()[0].id)
        .await
        .unwrap();
    assert_eq!(attempts.len(), 3);
    assert_eq!(attempts[2].status, "success");
}

#[tokio::test]
async fn unified_channel_rotates_keys_within_an_address() {
    // The first address rejects every key with 401; its two keys rotate within
    // the leg before the request fails over to the healthy second address.
    let unauthorized = {
        let hits = Hits::default();
        let handler = post(
            move |State(hits): State<Hits>, request: axum::extract::Request| async move {
                let secret = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                hits.0
                    .lock()
                    .unwrap()
                    .push((request.uri().path().to_string(), secret));
                axum::http::StatusCode::UNAUTHORIZED.into_response()
            },
        );
        let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
        (address, hits)
    };
    let (second, _) = healthy_upstream().await;
    let (store, key, _directory) = unified_store("rotate.db", unauthorized.0, second).await;
    let provider = store.providers().await.unwrap()[0].id;
    let first_endpoint = store.provider_endpoints(provider).await.unwrap()[0].id;
    store
        .add_provider_key(
            provider,
            "first-extra",
            None,
            Some(first_endpoint),
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    // Both legs of the first address rotate through two keys (4 attempts);
    // raise the budget so the second address still gets a turn.
    store.set_setting("max_attempts", &json!(8)).await.unwrap();
    let address = gateway(&store).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let hits = unauthorized.1.0.lock().unwrap();
    let secrets: Vec<&str> = hits.iter().map(|(_, secret)| secret.as_str()).collect();
    assert!(secrets.contains(&"Bearer first-secret"));
    assert!(secrets.contains(&"Bearer first-extra"));
}

#[tokio::test]
async fn sync_provider_endpoints_preserves_keys_and_cascades_removed_addresses() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sync.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "unified".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://a.test/v1".into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "unified".into(),
                rewrite: Default::default(),
            },
            "a-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let b = store
        .append_provider_endpoint(provider.id, "http://b.test/v1")
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "b-secret", None, Some(b), &keys)
        .await
        .unwrap();
    let before = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(before.len(), 2);
    // Reorder/replace addresses by position: the first row keeps its id (and
    // its key), the second row's address changes but its key survives, and a
    // removed third address would cascade-delete its keys.
    let synced = store
        .sync_provider_endpoints(
            provider.id,
            &["http://a.test/v1".into(), "http://c.test/v1".into()],
        )
        .await
        .unwrap();
    assert_eq!(synced.len(), 2);
    assert_eq!(synced[0].id, before[0].id);
    assert_eq!(synced[1].id, before[1].id);
    assert_eq!(synced[1].endpoint, "http://c.test/v1");
    let keys_after = store.provider_keys(provider.id).await.unwrap();
    assert_eq!(keys_after.len(), 2);
    assert!(
        keys_after
            .iter()
            .any(|key| key.endpoint_id == Some(before[1].id))
    );
    // providers.endpoint mirrors the first address.
    let mirrored = store.providers().await.unwrap()[0].endpoint.clone();
    assert_eq!(mirrored, "http://a.test/v1");
    // Shrinking to one address removes the second row and its key.
    let shrunk = store
        .sync_provider_endpoints(provider.id, &["http://a.test/v1".into()])
        .await
        .unwrap();
    assert_eq!(shrunk.len(), 1);
    let keys_shrunk = store.provider_keys(provider.id).await.unwrap();
    assert_eq!(keys_shrunk.len(), 1);
    assert_eq!(keys_shrunk[0].endpoint_id, Some(before[0].id));
}

#[tokio::test]
async fn unified_channel_management_creates_addresses_and_detects_only_the_first() {
    let (first, first_hits) = failing_upstream().await;
    let (second, second_hits) = healthy_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("admin.db"))
        .await
        .unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.bootstrap_token = "bootstrap".into();
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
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
    let created = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"Unified admin",
            "protocol":"openai",
            "endpoint":format!("http://{first}"),
            "models":["upstream-model"],
            "secret":"first-secret",
            "mode":"unified",
            "endpoints":[
                {"endpoint":format!("http://{first}"),"secrets":["first-secret"]},
                {"endpoint":format!("http://{second}"),"secrets":["second-secret"]}
            ],
            "group_id":"official",
            "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let provider_id = created.json::<Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let providers: Value = client
        .get(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(providers[0]["mode"], "unified");
    assert_eq!(providers[0]["endpoints"].as_array().unwrap().len(), 2);
    assert_eq!(providers[0]["keys"].as_array().unwrap().len(), 2);
    // Detection targets the first address only: key_index 0 resolves to the
    // first address's key and never touches the second address.
    let detected = client
        .post(url(&format!("/api/v1/providers/{provider_id}/test")))
        .header("cookie", &cookie)
        .json(&json!({"key_index":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(detected.status(), 200);
    assert_eq!(
        detected.json::<Value>().await.unwrap()["models"][0],
        "upstream-model"
    );
    let first = first_hits.0.lock().unwrap();
    assert!(
        first
            .iter()
            .all(|(_, secret)| secret == "Bearer first-secret")
    );
    assert!(!first.is_empty());
    assert!(second_hits.0.lock().unwrap().is_empty());
}

#[tokio::test]
async fn unified_save_persists_new_keys_once_and_single_conversion_cascades() {
    // Issue #7 review: a unified PUT already persists every address's entered
    // keys via endpoints[].secrets, so the console must not POST them again
    // (that doubled key_count). Converting unified→single cascades the dropped
    // address's keys, after which their explicit DELETE is a harmless 404.
    let (first, _first_hits) = failing_upstream().await;
    let (second, _second_hits) = healthy_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("unified-save.db"))
        .await
        .unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.bootstrap_token = "bootstrap".into();
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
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
    let created = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"unified save","protocol":"openai",
            "endpoint":format!("http://{first}"),
            "models":["upstream-model"],"secret":"first-secret","mode":"unified",
            "endpoints":[
                {"endpoint":format!("http://{first}"),"secrets":["first-secret"]},
                {"endpoint":format!("http://{second}"),"secrets":["second-secret"]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let provider_id = created.json::<Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    let listed: Value = client
        .get(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == provider_id)
        .unwrap();
    assert_eq!(row["key_count"], 2);
    let second_key_id = row["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["endpoint_id"] == row["endpoints"][1]["id"])
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    // The dialog adds one new key to the first address and saves: the unified
    // PUT carries only the entered key in endpoints[0].secrets (stored keys
    // have no plaintext to resend); no extra POST is issued, so it lands once.
    let updated = client
        .put(url(&format!("/api/v1/providers/{provider_id}")))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"unified save","protocol":"openai",
            "endpoint":format!("http://{first}"),
            "models":["upstream-model"],"secret":"","mode":"unified",
            "endpoints":[
                {"endpoint":format!("http://{first}"),"secrets":["first-new"]},
                {"endpoint":format!("http://{second}"),"secrets":[]}
            ]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200, "{}", updated.text().await.unwrap());
    let listed: Value = client
        .get(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == provider_id)
        .unwrap();
    assert_eq!(
        row["key_count"], 3,
        "a unified save persists each entered key exactly once"
    );
    // Converting to single keeps only the first address; the second address's
    // key is cascade-deleted by the endpoint reconciliation inside the PUT.
    let converted = client
        .put(url(&format!("/api/v1/providers/{provider_id}")))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"unified save","protocol":"openai",
            "endpoint":format!("http://{first}"),
            "models":["upstream-model"],"secret":"","secrets":[],"mode":"single"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        converted.status(),
        200,
        "{}",
        converted.text().await.unwrap()
    );
    let listed: Value = client
        .get(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == provider_id)
        .unwrap();
    assert_eq!(row["mode"], "single");
    assert_eq!(row["endpoints"].as_array().unwrap().len(), 1);
    assert_eq!(
        row["key_count"], 2,
        "the dropped address's key cascades away"
    );
    // The console still submits the removed second-address key id; it is
    // already gone, so the DELETE returns 404 and the save treats it as done.
    let removed = client
        .delete(url(&format!(
            "/api/v1/providers/{provider_id}/keys/{second_key_id}"
        )))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(removed.status(), 404);
}

#[tokio::test]
async fn imported_key_scopes_update_every_matching_address_without_adding_keys() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("imported-scopes.db"))
        .await
        .unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.bootstrap_token = "bootstrap".into();
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let body = json!({
        "name":"scope import", "protocol":"openai", "mode":"unified",
        "endpoint":"https://first.example/v1", "models":["m1", "m2"],
        "secret":"shared", "endpoints":[
            {"endpoint":"https://first.example/v1", "secrets":["shared", "other"]},
            {"endpoint":"https://second.example/v1", "secrets":["shared"]}
        ]
    });
    let created: Value = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let before = store.provider_keys(id).await.unwrap();
    assert_eq!(before.len(), 3);
    let mut update = body;
    update["secret"] = json!("");
    for entry in update["endpoints"].as_array_mut().unwrap() {
        entry["secrets"] = json!([]);
    }
    update["key_models"] = json!([{"secret":"shared", "models":["m2"]}]);
    let test_keys = KeyStore::testing();
    for _ in 0..2 {
        let response = client
            .put(url(&format!("/api/v1/providers/{id}")))
            .header("cookie", &cookie)
            .json(&update)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
        let keys = store.provider_keys(id).await.unwrap();
        assert_eq!(keys.len(), before.len(), "re-import never adds keys");
        for (key, old) in keys.iter().zip(&before) {
            assert_eq!((key.id, key.endpoint_id), (old.id, old.endpoint_id));
            let secret = store
                .upstream_key_by_id(id, key.id, &test_keys)
                .await
                .unwrap();
            let expected = if secret == "shared" {
                Some(vec!["m2".to_string()])
            } else {
                None
            };
            assert_eq!(
                key.models, expected,
                "both addresses must receive the scope"
            );
        }
    }
}

#[tokio::test]
async fn add_provider_key_rejects_endpoint_ids_from_other_providers() {
    // A dialog-local or foreign endpoint id must never bind a key to another
    // channel's address row (silent misrouting) or slip past the FK.
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("foreign-endpoint.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let make = |name: &str| NewProvider {
        name: name.into(),
        protocol: ProviderProtocol::OpenAI,
        endpoint: "http://a.test/v1".into(),
        models: vec!["m".into()],
        plugin_id: None,
        mode: "single".into(),
        rewrite: Default::default(),
    };
    let first = store
        .create_provider(make("first"), "a-secret", &[], &keys)
        .await
        .unwrap();
    let second = store
        .create_provider(make("second"), "b-secret", &[], &keys)
        .await
        .unwrap();
    let foreign = store.provider_endpoints(second.id).await.unwrap()[0].id;
    let error = store
        .add_provider_key(first.id, "x", None, Some(foreign), &keys)
        .await
        .unwrap_err();
    assert_eq!(error, "endpoint does not belong to this provider");
    let error = store
        .add_provider_key(first.id, "x", None, Some(999_999), &keys)
        .await
        .unwrap_err();
    assert_eq!(error, "endpoint does not belong to this provider");
    assert_eq!(store.provider_keys(first.id).await.unwrap().len(), 1);
    // None still resolves to the provider's own first address row.
    let own = store.provider_endpoints(first.id).await.unwrap()[0].id;
    store
        .add_provider_key(first.id, "new-secret", None, None, &keys)
        .await
        .unwrap();
    let stored = store.provider_keys(first.id).await.unwrap();
    assert_eq!(stored.len(), 2);
    assert!(stored.iter().all(|key| key.endpoint_id == Some(own)));
}

#[tokio::test]
async fn rejected_provider_save_rolls_back_addresses_keys_and_metadata() {
    let (first, _) = failing_upstream().await;
    let (second, _) = healthy_upstream().await;
    let (store, _, _directory) = unified_store("atomic-provider.db", first, second).await;
    let keys = KeyStore::testing();
    let provider = store.providers().await.unwrap()[0].clone();
    store
        .create_provider(
            NewProvider {
                name: "taken".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://unused.test".into(),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "other-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let before_endpoints = store.provider_endpoints(provider.id).await.unwrap();
    let before_keys = store.provider_keys(provider.id).await.unwrap();
    let address = gateway(&store).await;
    let client = reqwest::Client::new();
    client
        .post(format!("http://{address}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"root","password":"atomic-test-password","token":"test"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let login = client
        .post(format!("http://{address}/api/v1/auth/login"))
        .json(&json!({"username":"root","password":"atomic-test-password"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let url = format!("http://{address}/api/v1/providers/{}", provider.id);
    let failed = client
        .put(&url)
        .header("cookie", &cookie)
        .json(&json!({
            "name":"taken","protocol":"openai","endpoint":"http://changed.test",
            "models":["changed-model"],"mode":"single","secret":""
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(
        store.provider(provider.id).await.unwrap().name,
        provider.name
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        provider.models
    );
    let after = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(
        after
            .iter()
            .map(|entry| (entry.id, &entry.endpoint))
            .collect::<Vec<_>>(),
        before_endpoints
            .iter()
            .map(|entry| (entry.id, &entry.endpoint))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        store
            .provider_keys(provider.id)
            .await
            .unwrap()
            .iter()
            .map(|key| key.id)
            .collect::<Vec<_>>(),
        before_keys.iter().map(|key| key.id).collect::<Vec<_>>()
    );
    let first_id = before_keys[0].id;
    let scope = vec!["upstream-model".to_owned()];
    store
        .set_provider_key_models(provider.id, first_id, Some(&scope))
        .await
        .unwrap();
    let payload = |secret: &str| {
        json!({
            "name":"unified", "protocol":"openai", "mode":"unified", "models":provider.models,
            "endpoint":provider.endpoint,"secret":"",
            "endpoints":before_endpoints.iter().map(|e|json!({"id":e.id,"endpoint":e.endpoint})).collect::<Vec<_>>(),
            "key_replacements":[{"key_id":first_id,"secret":secret}]
        })
    };
    let saved = client
        .put(&url)
        .header("cookie", &cookie)
        .json(&payload("rotated"))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    assert_eq!(
        store
            .upstream_key_by_id(provider.id, first_id, &keys)
            .await
            .unwrap(),
        "rotated"
    );
    assert_eq!(
        store.provider_keys(provider.id).await.unwrap()[0]
            .models
            .as_ref(),
        Some(&scope)
    );
    let mut duplicate = payload("duplicate");
    duplicate["name"] = json!("rollback");
    duplicate["endpoints"][0]["secrets"] = json!(["duplicate"]);
    let rejected = client
        .put(&url)
        .header("cookie", &cookie)
        .json(&duplicate)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    assert_eq!(
        store.provider_keys(provider.id).await.unwrap().len(),
        before_keys.len()
    );
    assert_eq!(
        store
            .upstream_key_by_id(provider.id, first_id, &keys)
            .await
            .unwrap(),
        "rotated"
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().name,
        provider.name
    );
    let connection = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        _directory.path().join("atomic-provider.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("CREATE TRIGGER reject_provider_key BEFORE INSERT ON provider_keys BEGIN SELECT RAISE(FAIL, 'key rejected'); END")
        .execute(&connection).await.unwrap();
    let failed = client
        .put(&url)
        .header("cookie", &cookie)
        .json(&json!({
            "name":"changed","protocol":"openai","endpoint":"http://changed.test",
            "models":["changed-model"],"mode":"unified","secret":"",
            "endpoints":[{"endpoint":"http://changed.test","secrets":["new-secret"]}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 400);
    assert_eq!(
        store.provider(provider.id).await.unwrap().name,
        provider.name
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        provider.models
    );
    let after = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(
        after
            .iter()
            .map(|entry| (entry.id, &entry.endpoint))
            .collect::<Vec<_>>(),
        before_endpoints
            .iter()
            .map(|entry| (entry.id, &entry.endpoint))
            .collect::<Vec<_>>()
    );
    assert_eq!(
        store
            .provider_keys(provider.id)
            .await
            .unwrap()
            .iter()
            .map(|key| key.id)
            .collect::<Vec<_>>(),
        before_keys.iter().map(|key| key.id).collect::<Vec<_>>()
    );
    assert_eq!(
        store
            .upstream_key_by_id(provider.id, before_keys[1].id, &keys)
            .await
            .unwrap()
            .as_str(),
        "second-secret"
    );
}

#[tokio::test]
async fn explicit_endpoint_identity_preserves_credentials_across_edits() {
    let (first, _) = failing_upstream().await;
    let (second, _) = healthy_upstream().await;
    let (store, _, _directory) = unified_store("endpoint-identity.db", first, second).await;
    let keys = KeyStore::testing();
    let provider = store.providers().await.unwrap()[0].clone();
    let third = store
        .append_provider_endpoint(provider.id, "http://c.test/v1")
        .await
        .unwrap();
    let third_key = store
        .add_provider_key(
            provider.id,
            "third-secret",
            Some(&["upstream-model".into()]),
            Some(third),
            &keys,
        )
        .await
        .unwrap();
    let before = store.provider_endpoints(provider.id).await.unwrap();
    let original_keys = store.provider_keys(provider.id).await.unwrap();
    let foreign = store
        .create_provider(
            NewProvider {
                name: "foreign identity".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://foreign.test/v1".into(),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "foreign-secret",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let foreign_endpoint = store.provider_endpoints(foreign.id).await.unwrap()[0].id;
    let address = gateway(&store).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"root","password":"EndpointTest-4835!","token":"test"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"root","password":"EndpointTest-4835!"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let save = |mode: &str, entries: Value| {
        json!({
            "name":"identity saved", "protocol":"openai", "endpoint":"http://unused.test",
            "models":["upstream-model"], "secret":"", "mode":mode, "endpoints":entries
        })
    };
    let provider_url = url(&format!("/api/v1/providers/{}", provider.id));
    // Supplied ids never transfer ownership or silently fall back to position.
    for entries in [
        json!([{"id":before[0].id,"endpoint":"http://changed.test"},{"id":before[0].id,"endpoint":"http://duplicate.test"}]),
        json!([{"id":foreign_endpoint,"endpoint":"http://foreign.test"}]),
        json!([{"id":before[0].id,"endpoint":"http://changed.test"},{"endpoint":"http://missing-id.test"}]),
        json!([{"id":null,"endpoint":"http://new.test"},{"endpoint":"http://missing-id.test"}]),
        json!([{"id":0,"endpoint":"http://zero.test"}]),
        json!([{"id":-1,"endpoint":"http://draft.test"}]),
    ] {
        let response = client
            .put(&provider_url)
            .header("cookie", &cookie)
            .json(&save("unified", entries))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            400,
            "invalid endpoint identities must be rejected"
        );
        assert_eq!(
            store.provider(provider.id).await.unwrap().name,
            provider.name
        );
        assert_eq!(
            store
                .provider_endpoints(provider.id)
                .await
                .unwrap()
                .iter()
                .map(|entry| (entry.id, entry.endpoint.clone()))
                .collect::<Vec<_>>(),
            before
                .iter()
                .map(|entry| (entry.id, entry.endpoint.clone()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            store
                .provider_keys(provider.id)
                .await
                .unwrap()
                .iter()
                .map(|key| key.id)
                .collect::<Vec<_>>(),
            original_keys.iter().map(|key| key.id).collect::<Vec<_>>()
        );
    }
    let mut invalid_create = save(
        "single",
        json!([{"id":foreign_endpoint,"endpoint":"http://new.test","secrets":["new-secret"]}]),
    );
    invalid_create["name"] = json!("must not be created");
    invalid_create["secret"] = json!("new-secret");
    let response = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&invalid_create)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(store.providers().await.unwrap().len(), 2);

    // Remove the middle address and edit C without sending its stored secret.
    let response = client
        .put(&provider_url)
        .header("cookie", &cookie)
        .json(&save(
            "unified",
            json!([
                {"id":before[0].id,"endpoint":before[0].endpoint,"secrets":[]},
                {"id":third,"endpoint":"http://c-edited.test/v1","secrets":[]}
            ]),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let saved = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(
        saved.iter().map(|entry| entry.id).collect::<Vec<_>>(),
        vec![before[0].id, third]
    );
    assert_eq!(saved[1].endpoint, "http://c-edited.test/v1");
    assert_eq!(
        store
            .upstream_key_by_id(provider.id, third_key, &keys)
            .await
            .unwrap()
            .as_str(),
        "third-secret"
    );
    assert!(
        store
            .provider_keys(provider.id)
            .await
            .unwrap()
            .iter()
            .all(|key| key.endpoint_id != Some(before[1].id))
    );

    // Reorder C first and add a new address with an explicit null identity.
    let response = client.put(&provider_url).header("cookie", &cookie)
        .json(&save("unified", json!([
            {"id":third,"endpoint":"http://c-edited.test/v1","secrets":[]},
            {"id":null,"endpoint":"http://new.test/v1","secrets":["new-secret"],"key_models":[{"secret":"new-secret","models":["upstream-model"]}]},
            {"id":before[0].id,"endpoint":before[0].endpoint,"secrets":[]}
        ]))).send().await.unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let reordered = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(reordered[0].id, third);
    assert!(!before.iter().any(|entry| entry.id == reordered[1].id));
    assert_eq!(reordered[2].id, before[0].id);
    let new_key = store
        .provider_keys(provider.id)
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.endpoint_id == Some(reordered[1].id))
        .unwrap();
    assert_eq!(new_key.models, Some(vec!["upstream-model".into()]));
    assert_eq!(
        store
            .upstream_key_by_id(provider.id, new_key.id, &keys)
            .await
            .unwrap()
            .as_str(),
        "new-secret"
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().endpoint,
        "http://c-edited.test/v1"
    );

    // Single mode can retain a non-first original id, not the old position 0.
    let response = client
        .put(&provider_url)
        .header("cookie", &cookie)
        .json(&save(
            "single",
            json!([{"id":before[0].id,"endpoint":"http://a-retained.test/v1","secrets":[]}]),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let single = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(single.len(), 1);
    assert_eq!(single[0].id, before[0].id);
    let single_keys = store.provider_keys(provider.id).await.unwrap();
    assert_eq!(single_keys.len(), 1);
    assert_eq!(single_keys[0].id, original_keys[0].id);
    assert_eq!(
        store
            .upstream_key_by_id(provider.id, single_keys[0].id, &keys)
            .await
            .unwrap()
            .as_str(),
        "first-secret"
    );
}

#[tokio::test]
async fn explicit_null_creates_fresh_addresses_without_inheriting_credentials() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("new-endpoint-identity.db"))
        .await
        .unwrap();
    let address = gateway(&store).await;
    let client = reqwest::Client::new();
    let base = format!("http://{address}/api/v1");
    client
        .post(format!("{base}/auth/bootstrap"))
        .json(
            &json!({"username":"root","password":"endpoint-identity-test-password","token":"test"}),
        )
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let login = client
        .post(format!("{base}/auth/login"))
        .json(&json!({"username":"root","password":"endpoint-identity-test-password"}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let cookie = login.headers()["set-cookie"]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let mut input = json!({"name":"new identity","protocol":"openai","endpoint":"http://same.test/v1",
        "models":["upstream-model"],"secret":"old-secret","mode":"unified",
        "endpoints":[{"id":null,"endpoint":"http://same.test/v1","secrets":["old-secret"]},
            {"endpoint":"http://second.test/v1","secrets":["second-secret"]}]});
    let invalid = client
        .post(format!("{base}/providers"))
        .header("cookie", &cookie)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(
        invalid.status(),
        400,
        "null and omitted identities cannot be mixed on create"
    );
    assert!(store.providers().await.unwrap().is_empty());
    input["endpoints"][1]["id"] = Value::Null;
    let created = client
        .post(format!("{base}/providers"))
        .header("cookie", &cookie)
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let old_endpoints = store.provider_endpoints(id).await.unwrap();
    let old_keys = store.provider_keys(id).await.unwrap();
    input["mode"] = json!("single");
    input["endpoints"] =
        json!([{"id":null,"endpoint":"http://same.test/v1","secrets":["fresh-secret"]}]);
    let provider_url = format!("{base}/providers/{id}");
    client
        .put(&provider_url)
        .header("cookie", &cookie)
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    let endpoints = store.provider_endpoints(id).await.unwrap();
    assert_eq!(endpoints.len(), 1);
    assert!(old_endpoints.iter().all(|old| old.id != endpoints[0].id));
    let keys = store.provider_keys(id).await.unwrap();
    assert_eq!(keys.len(), 1);
    assert!(old_keys.iter().all(|old| old.id != keys[0].id));
    assert_eq!(keys[0].endpoint_id, Some(endpoints[0].id));
    assert_eq!(
        store
            .upstream_key_by_id(id, keys[0].id, &KeyStore::testing())
            .await
            .unwrap()
            .as_str(),
        "fresh-secret"
    );
    // Re-saving an entered key in single mode must not duplicate it.
    input["endpoints"][0]["id"] = json!(endpoints[0].id);
    client
        .put(&provider_url)
        .header("cookie", &cookie)
        .json(&input)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    assert_eq!(store.provider_keys(id).await.unwrap()[0].id, keys[0].id);
    assert_eq!(store.provider_keys(id).await.unwrap().len(), 1);
}
