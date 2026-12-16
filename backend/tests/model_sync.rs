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
async fn provider_model_sync_does_not_prune_when_any_key_catalog_fails() {
    let upstream = serve(Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            if headers.get("authorization").unwrap().to_str().unwrap() == "Bearer second-key" {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"error":"temporary failure"})),
                )
                    .into_response();
            }
            Json(json!({"data":[{"id":"gpt-new"}]})).into_response()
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
                name: "catalog partial failure".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-old".into()],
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
        .header("cookie", cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::BAD_GATEWAY);
    assert_eq!(
        store.provider(provider.id).await.unwrap().models,
        ["gpt-old"]
    );
    let routes = store.routes().await.unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].id, route.id);
    assert_eq!(routes[0].candidates, [(provider.id, "gpt-old".into())]);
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
    assert_eq!(sync_result["added_models"], 2);
    assert_eq!(sync_result["removed_models"], 1);
    assert_eq!(sync_result["added_candidates"], 2);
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
    assert_eq!(
        routes
            .iter()
            .map(|route| route.candidates.len())
            .sum::<usize>(),
        5
    );
    assert_eq!(provider_after.models, ["claude-new", "existing", "gpt-new"]);
    assert!(store.due_provider_model_syncs().await.unwrap().is_empty());
}
