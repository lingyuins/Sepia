use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::get};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store,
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

async fn admin(client: &reqwest::Client, address: SocketAddr) -> String {
    let base = format!("http://{address}/api/v1");
    let account = json!({"username":"admin","password":"model-sync-test-password"});
    assert_eq!(
        client
            .post(format!("{base}/auth/bootstrap"))
            .json(&json!({"username":"admin","password":"model-sync-test-password","token":"test"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let response = client
        .post(format!("{base}/auth/login"))
        .json(&account)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn provider_model_sync_merges_the_keys_that_answer_and_reports_failed_keys() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let failing_all = Arc::new(AtomicBool::new(false));
    let upstream_failing_all = failing_all.clone();
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(move |headers: HeaderMap| async move {
            if upstream_failing_all.load(Ordering::SeqCst) {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error":"temporary failure"})),
                )
                    .into_response();
            }
            match headers.get("authorization").unwrap().to_str().unwrap() {
                "Bearer first-key" => (
                    axum::http::StatusCode::UNAUTHORIZED,
                    Json(json!({"error":"invalid api key"})),
                )
                    .into_response(),
                "Bearer second-key" => {
                    Json(json!({"data":[{"id":"gpt-new"},{"id":"shared"}]})).into_response()
                }
                _ => Json(json!({"data":[{"id":"claude-new"},{"id":"shared"}]})).into_response(),
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-sync-partial-failure.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "failing key".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-old".into(), "shared".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "first-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "second-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "third-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "kept-route".into(),
            name: "kept-route".into(),
            description: String::new(),
            patterns: vec!["gpt-*".into()],
            provider_id: provider.id,
            model: "gpt-old".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "gpt-old".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let response = client
        .post(format!(
            "http://{address}/api/v1/providers/{}/models/sync",
            provider.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body: Value = response.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    // One revoked key must not block the catalog the other keys report: the
    // union of the keys that answer replaces the catalog, and the failed key
    // is named in the result.
    assert_eq!(body["added_models"], 2);
    assert_eq!(body["removed_models"], 1);
    assert_eq!(
        body["key_errors"],
        json!([{
            "key_index": 1,
            "message": "provider returned HTTP 401 Unauthorized: invalid api key"
        }])
    );
    assert_eq!(body["models"], json!(["claude-new", "gpt-new", "shared"]));
    // The response carries the status the console translates for this sync.
    assert_eq!(
        body["status"],
        json!({"kind":"partial","answered":2,"total":3,"failed":[1]})
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-new", "gpt-new", "shared"]
    );
    let routes = store.routes().await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].id, route.id);
    assert_eq!(routes[0].candidates, [(provider.id, "gpt-new".into())]);
    // The stored status names the failing key without the upstream message.
    assert_eq!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .2,
        "synced from 2 of 3 keys; key 1 failed discovery"
    );
    let listed: Value = client
        .get(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed[0]["model_sync_last_error"],
        "synced from 2 of 3 keys; key 1 failed discovery"
    );
    assert_eq!(
        listed[0]["model_sync_status"],
        json!({"kind":"partial","answered":2,"total":3,"failed":[1]})
    );

    // When no key answers at all the catalog stays untouched, as before.
    failing_all.store(true, Ordering::SeqCst);
    let response = client
        .post(format!(
            "http://{address}/api/v1/providers/{}/models/sync",
            provider.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-new", "gpt-new", "shared"]
    );
    assert_eq!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .2,
        "model discovery failed"
    );
    let listed: Value = client
        .get(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed[0]["model_sync_status"], json!({"kind":"failed"}));
}

#[tokio::test]
async fn provider_model_sync_reconciles_removed_and_matching_models() {
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            let key = headers.get("authorization").unwrap().to_str().unwrap();
            let models = if key == "Bearer first-key" {
                vec![json!({"id":"gpt-new"}), json!({"id":"existing"})]
            } else {
                vec![json!({"id":"claude-new"})]
            };
            Json(json!({"data":models}))
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("model-sync.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "catalog source".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["existing".into(), "gpt-old".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "first-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "second-key", None, None, &KeyStore::testing())
        .await
        .unwrap();
    let mut route_ids = Vec::new();
    for (slug, pattern) in [
        ("gpt-route", "gpt-*"),
        ("claude-route", "claude-*"),
        ("unmatched-route", "gemini-*"),
    ] {
        let route = store
            .create_route(NewRoute {
                slug: slug.into(),
                name: slug.into(),
                description: String::new(),
                patterns: vec![pattern.into()],
                provider_id: provider.id,
                model: "existing".into(),
                is_default: false,
                list_members: false,
                candidates: if slug == "gpt-route" {
                    vec![
                        (provider.id, "existing".into()),
                        (provider.id, "gpt-old".into()),
                    ]
                } else {
                    vec![(provider.id, "existing".into())]
                },
                rewrite: Default::default(),
            })
            .await
            .unwrap();
        route_ids.push(route.id);
    }
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let base = format!("http://{address}/api/v1/providers/{}", provider.id);

    // The same sync must expand an explicit wildcard and leave a manual route alone.
    for (slug, patterns) in [("manual", json!([])), ("all-models", json!(["*"]))] {
        let created = client
            .post(format!("http://{address}/api/v1/routes"))
            .header("cookie", &cookie)
            .json(&json!({
                "slug": slug, "name": slug, "description": "", "patterns": patterns,
                "candidates": [[provider.id, "existing"]]
            }))
            .send()
            .await
            .unwrap();
        assert!(
            created.status().is_success(),
            "{slug}: {}",
            created.status()
        );
    }

    let before: Value = client
        .get(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before[0]["auto_sync_models"], false);
    assert!(store.due_provider_model_syncs().await.unwrap().is_empty());
    let enabled = client
        .put(format!("{base}/model-sync"))
        .header("cookie", &cookie)
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), 200);
    assert_eq!(
        store.due_provider_model_syncs().await.unwrap(),
        vec![provider.id]
    );

    let synced = client
        .post(format!("{base}/models/sync"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(synced.status(), 200);
    let sync_result: Value = synced.json().await.unwrap();
    assert_eq!(sync_result["key_errors"], json!([]));
    assert_eq!(sync_result["status"], Value::Null);
    assert_eq!(sync_result["added_models"], 2);
    assert_eq!(sync_result["removed_models"], 1);
    assert_eq!(sync_result["added_candidates"], 4);
    assert_eq!(sync_result["removed_candidates"], 1);
    let provider_after = store.provider(provider.id).await.unwrap();
    assert_eq!(provider_after.models, ["claude-new", "existing", "gpt-new"]);
    assert!(
        store
            .provider_model_sync_state(provider.id)
            .await
            .unwrap()
            .0
    );
    let routes = store.routes().await.unwrap();
    assert_eq!(
        routes
            .iter()
            .find(|route| route.id == route_ids[0])
            .unwrap()
            .candidates,
        [
            (provider.id, "existing".into()),
            (provider.id, "gpt-new".into())
        ]
    );
    assert_eq!(
        routes
            .iter()
            .find(|route| route.id == route_ids[1])
            .unwrap()
            .candidates,
        [
            (provider.id, "existing".into()),
            (provider.id, "claude-new".into())
        ]
    );
    assert_eq!(
        routes
            .iter()
            .find(|route| route.id == route_ids[2])
            .unwrap()
            .candidates,
        [(provider.id, "existing".into())]
    );

    let repeated = client
        .post(format!("{base}/models/sync"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(repeated.status(), 200);
    let repeated_result: Value = repeated.json().await.unwrap();
    assert_eq!(repeated_result["added_models"], 0);
    assert_eq!(repeated_result["removed_models"], 0);
    assert_eq!(repeated_result["added_candidates"], 0);
    assert_eq!(repeated_result["removed_candidates"], 0);
    let routes = store.routes().await.unwrap();
    let manual = routes.iter().find(|route| route.slug == "manual").unwrap();
    assert!(manual.patterns.is_empty());
    assert_eq!(manual.candidates, [(provider.id, "existing".into())]);
    let all = routes
        .iter()
        .find(|route| route.slug == "all-models")
        .unwrap();
    assert_eq!(all.patterns, ["*"]);
    assert_eq!(all.candidates.len(), 3);
    for model in &provider_after.models {
        assert!(all.candidates.contains(&(provider.id, model.clone())));
    }
    assert_eq!(
        routes
            .iter()
            .map(|route| route.candidates.len())
            .sum::<usize>(),
        9
    );
    assert_eq!(provider_after.models, ["claude-new", "existing", "gpt-new"]);
    assert!(store.due_provider_model_syncs().await.unwrap().is_empty());
}

#[tokio::test]
async fn gemini_model_sync_reads_every_page_and_aborts_without_pruning_on_page_failure() {
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let failing = Arc::new(AtomicBool::new(false));
    let upstream_failing = failing.clone();
    let upstream = serve(
        Router::new().fallback(get(move |request: axum::extract::Request| {
            let failing = upstream_failing.clone();
            async move {
                let query: HashMap<String, String> =
                    url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                        .map(|(key, value)| (key.into_owned(), value.into_owned()))
                        .collect();
                if query.get("pageToken").map(String::as_str) == Some("page-2") {
                    if failing.load(Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error":"page two failed"})),
                        )
                            .into_response();
                    }
                    return Json(json!({"models":[{"name":"models/page-two"}]})).into_response();
                }
                Json(json!({
                    "models":[{"name":"models/page-one"}],
                    "nextPageToken":"page-2"
                }))
                .into_response()
            }
        })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("gemini-pages.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "gemini pages".into(),
                protocol: ProviderProtocol::Gemini,
                endpoint: format!("http://{upstream}/v1beta"),
                models: vec!["page-one".into(), "page-two".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gemini-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "page-two", 1000, 2000, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "gemini-pages".into(),
            name: "gemini pages".into(),
            description: String::new(),
            patterns: vec!["page-two".into()],
            provider_id: provider.id,
            model: "page-two".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "page-two".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let result = sepia_gateway::model_sync::sync_provider(&state, provider.id)
        .await
        .unwrap();
    assert_eq!(result.added_models, 0);
    assert_eq!(result.removed_models, 0);
    assert_eq!(result.removed_candidates, 0);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["page-one", "page-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "page-two"),
        Some((provider.id, "page-two".to_string(), 1000, 2000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "page-two".into())]
    );

    failing.store(true, Ordering::SeqCst);
    assert!(
        sepia_gateway::model_sync::sync_provider(&state, provider.id)
            .await
            .is_err()
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["page-one", "page-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "page-two"),
        Some((provider.id, "page-two".to_string(), 1000, 2000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "page-two".into())]
    );
}

#[tokio::test]
async fn anthropic_model_sync_reads_every_page_and_aborts_without_pruning_on_page_failure() {
    use axum::routing::get;
    use std::collections::HashMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let failing = Arc::new(AtomicBool::new(false));
    let upstream_failing = failing.clone();
    let upstream = serve(
        Router::new().fallback(get(move |request: axum::extract::Request| {
            let failing = upstream_failing.clone();
            async move {
                let query: HashMap<String, String> =
                    url::form_urlencoded::parse(request.uri().query().unwrap_or("").as_bytes())
                        .map(|(key, value)| (key.into_owned(), value.into_owned()))
                        .collect();
                if query.get("after_id").map(String::as_str) == Some("cursor-2") {
                    if failing.load(Ordering::SeqCst) {
                        return (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({"error":"page two failed"})),
                        )
                            .into_response();
                    }
                    return Json(json!({
                        "data":[{"id":"claude-two"}],
                        "has_more":false,
                        "last_id":"cursor-2"
                    }))
                    .into_response();
                }
                Json(json!({
                    "data":[{"id":"claude-one"}],
                    "has_more":true,
                    "last_id":"cursor-2"
                }))
                .into_response()
            }
        })),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("anthropic-pages.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "anthropic pages".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: format!("http://{upstream}"),
                models: vec!["claude-one".into(), "claude-two".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "anthropic-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "claude-two", 3000, 4000, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "anthropic-pages".into(),
            name: "anthropic pages".into(),
            description: String::new(),
            patterns: vec!["claude-two".into()],
            provider_id: provider.id,
            model: "claude-two".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "claude-two".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let result = sepia_gateway::model_sync::sync_provider(&state, provider.id)
        .await
        .unwrap();
    assert_eq!(result.removed_models, 0);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-one", "claude-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "claude-two"),
        Some((provider.id, "claude-two".to_string(), 3000, 4000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "claude-two".into())]
    );

    failing.store(true, Ordering::SeqCst);
    assert!(
        sepia_gateway::model_sync::sync_provider(&state, provider.id)
            .await
            .is_err()
    );
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["claude-one", "claude-two"]
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "claude-two"),
        Some((provider.id, "claude-two".to_string(), 3000, 4000, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "claude-two".into())]
    );
}

#[tokio::test]
async fn provider_model_sync_discards_result_when_configuration_changes_during_discovery() {
    use axum::routing::get;
    use std::sync::Arc;
    use tokio::sync::Notify;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let upstream_started = started.clone();
    let upstream_release = release.clone();
    let hanging_upstream = serve(Router::new().fallback(get(
        move |request: axum::extract::Request| {
            let started = upstream_started.clone();
            let release = upstream_release.clone();
            async move {
                if request.uri().path() == "/v1/models" {
                    started.notify_one();
                    release.notified().await;
                    return Json(json!({"data":[{"id":"from-old-address"}]})).into_response();
                }
                (
                    axum::http::StatusCode::NOT_FOUND,
                    Json(json!({"error":"not found"})),
                )
                    .into_response()
            }
        },
    )))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("moving-provider.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "moving provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{hanging_upstream}/v1"),
                models: vec!["old-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "old-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let cookie = admin(&client, address).await;
    let sync_url = format!(
        "http://{address}/api/v1/providers/{}/models/sync",
        provider.id
    );
    let sync_client = client.clone();
    let sync_cookie = cookie.clone();
    let sync_task = tokio::spawn(async move {
        sync_client
            .post(sync_url)
            .header("cookie", sync_cookie)
            .send()
            .await
            .unwrap()
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let saved = client
        .put(format!("http://{address}/api/v1/providers/{}", provider.id))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"moving provider",
            "protocol":"openai",
            "endpoint":"http://127.0.0.1:9/v1",
            "models":["new-model"],
            "secret":"",
            "secrets":[]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
    store
        .set_model_price(provider.id, "new-model", 1234, 5678, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "new-model-route".into(),
            name: "new model route".into(),
            description: String::new(),
            patterns: vec!["new-*".into()],
            provider_id: provider.id,
            model: "new-model".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "new-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    release.notify_one();
    let sync_response = sync_task.await.unwrap();
    assert_eq!(sync_response.status(), axum::http::StatusCode::BAD_GATEWAY);
    let stored_provider = store.provider(provider.id).await.unwrap();
    assert_eq!(stored_provider.models, ["new-model"]);
    assert_eq!(
        store.provider_endpoints(provider.id).await.unwrap()[0].endpoint,
        "http://127.0.0.1:9/v1"
    );
    assert_eq!(
        store
            .channel_price_rows()
            .await
            .unwrap()
            .into_iter()
            .find(|(id, model, ..)| *id == provider.id && model.as_str() == "new-model"),
        Some((provider.id, "new-model".to_string(), 1234, 5678, 0, 0))
    );
    assert_eq!(
        store
            .routes()
            .await
            .unwrap()
            .into_iter()
            .find(|stored| stored.id == route.id)
            .unwrap()
            .candidates,
        [(provider.id, "new-model".into())]
    );
}
