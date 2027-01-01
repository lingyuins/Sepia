#[path = "support/group_events.rs"]
mod group_events;

use axum::Json;
use sepia_gateway::{
    KeyStore, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

#[tokio::test]
async fn management_requires_session_and_client_secret_is_returned_once() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("admin.db"))
        .await
        .unwrap();
    let state = AppState {
        store: store.clone(),
        keys: KeyStore::testing(),
        http: std::sync::Arc::new(std::sync::Mutex::new((10, reqwest::Client::new()))),
        bootstrap_token: "bootstrap".into(),
        data_directory: directory.path().to_path_buf(),
        frontend_directory: "frontend/dist".into(),
        snapshots: std::sync::Arc::new(
            sepia_gateway::snapshot::Snapshots::load(&store)
                .await
                .unwrap(),
        ),
        ai_concurrency: Default::default(),
        key_health: Default::default(),
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        live: Default::default(),
        response_tasks: Default::default(),
        secure_cookie: false,
        trusted_proxy: false,
        metadata_source: sepia_gateway::metadata::DEFAULT_SOURCE.into(),
        litellm_source: String::new(),
        openrouter_source: String::new(),
        plugins: sepia_gateway::plugin::shared(
            sepia_gateway::plugin::PluginRuntime::new().unwrap(),
        ),
        ..AppState::for_testing(store.clone()).await
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let denied = client
        .post(url("/api/v1/providers"))
        .json(&json!({"name":"private"}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);
    let status = client
        .get(url("/api/v1/auth/status"))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(status["initialized"], false);
    let invalid_token = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"invalid"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid_token.status(), 400);
    let invalid_body: Value = invalid_token.json().await.unwrap();
    assert_eq!(invalid_body["error"]["message"], "invalid bootstrap token");
    let initialized = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    assert_eq!(initialized.status(), 200);
    let repeated = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"replacement","password":"replacement password","token":"invalid after initialization"}))
        .send()
        .await
        .unwrap();
    assert_eq!(repeated.status(), 200);
    let repeated_body: Value = repeated.json().await.unwrap();
    assert_eq!(repeated_body["initialized"], true);
    let replaced_login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"replacement","password":"replacement password"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replaced_login.status(), 401);
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let login_cookie = login.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(!login_cookie.split(';').any(|part| part.trim() == "Secure"));
    let cookie = login_cookie.split(';').next().unwrap().to_string();
    let created_provider = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"Protocol update",
            "protocol":"openai",
            "endpoint":"http://127.0.0.1:9000/v1",
            "models":["model"],
            "secret":"upstream-secret",
            "group_id":"official",
            "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created_provider.status(), 200);
    let created_provider: Value = created_provider.json().await.unwrap();
    let provider_id = created_provider["id"].as_i64().unwrap();
    let updated_provider = client
        .put(url(&format!("/api/v1/providers/{provider_id}")))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"Protocol update",
            "protocol":"anthropic",
            "endpoint":"http://127.0.0.1:9000/v1",
            "models":["model"],
            "secret":"upstream-secret",
            "group_id":"official",
            "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(updated_provider.status(), 200);
    let providers: Value = client
        .get(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(providers[0]["protocol"], "anthropic");
    let secret = "client-test-custom-credential";
    let created = client.post(url("/api/v1/keys")).header("cookie", &cookie).json(&json!({"name":"client","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":secret})).send().await.unwrap();
    assert_eq!(created.status(), 200);
    let body: Value = created.json().await.unwrap();
    assert_eq!(body.as_object().unwrap().len(), 1);
    assert!(body["id"].is_i64());
    assert!(store.authenticate_client(secret).await.unwrap().is_some());
    let list = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert!(list[0].get("plaintext").is_none());
    assert!(list[0].get("token_hash").is_none());
    assert_eq!(list[0]["copyable"], true);
    assert_eq!(list[0]["token_hint"], Value::Null);
    let revoked = client
        .post(url(&format!("/api/v1/keys/{}/revoke", body["id"])))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(revoked.status(), 200);
    assert!(store.authenticate_client(secret).await.unwrap().is_none());
    let requests = client
        .get(url("/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(requests.status(), 200);
}

#[tokio::test]
async fn secure_cookie_mode_marks_session_cookie_secure() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("secure-cookie.db"))
        .await
        .unwrap();
    let mut state = AppState::for_testing(store).await;
    state.bootstrap_token = "bootstrap".into();
    state.secure_cookie = true;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let initialized = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    assert_eq!(initialized.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let cookie = login.headers().get("set-cookie").unwrap().to_str().unwrap();
    assert!(cookie.split(';').any(|part| part.trim() == "Secure"));
}

#[tokio::test]
async fn provider_creation_discovers_models_before_persisting() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("discovery-create.db"))
        .await
        .unwrap();
    store
        .bootstrap("admin", "correct horse", "bootstrap", "bootstrap")
        .await
        .unwrap();
    let (session, _) = store.login("admin", "correct horse").await.unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}/v1", upstream.local_addr().unwrap());
    let request_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let upstream_count = request_count.clone();
    tokio::spawn(
        axum::serve(
            upstream,
            axum::Router::new().route(
                "/v1/models",
                axum::routing::get(move |headers: axum::http::HeaderMap| {
                    let count = upstream_count.clone();
                    async move {
                        let stage = count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let expected = if stage == 2 {
                            "Bearer replacement-secret"
                        } else {
                            "Bearer initial-secret"
                        };
                        if headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            != Some(expected)
                        {
                            return (
                                axum::http::StatusCode::UNAUTHORIZED,
                                Json(json!({"error":"wrong credential"})),
                            );
                        }
                        (
                            axum::http::StatusCode::OK,
                            Json(json!({"data":[{"id":"discovered-model"}]})),
                        )
                    }
                }),
            ),
        )
        .into_future(),
    );
    let state = AppState {
        store: store.clone(),
        keys: KeyStore::testing(),
        http: std::sync::Arc::new(std::sync::Mutex::new((10, reqwest::Client::new()))),
        bootstrap_token: "bootstrap".into(),
        data_directory: directory.path().to_path_buf(),
        frontend_directory: "frontend/dist".into(),
        snapshots: std::sync::Arc::new(
            sepia_gateway::snapshot::Snapshots::load(&store)
                .await
                .unwrap(),
        ),
        ai_concurrency: Default::default(),
        key_health: Default::default(),
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        live: Default::default(),
        response_tasks: Default::default(),
        secure_cookie: false,
        trusted_proxy: false,
        metadata_source: sepia_gateway::metadata::DEFAULT_SOURCE.into(),
        litellm_source: String::new(),
        openrouter_source: String::new(),
        plugins: sepia_gateway::plugin::shared(
            sepia_gateway::plugin::PluginRuntime::new().unwrap(),
        ),
        ..AppState::for_testing(store.clone()).await
    };
    let mut events = state.events.subscribe();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let mut invalid = url::Url::parse(&upstream_url).unwrap();
    invalid
        .set_username(&uuid::Uuid::new_v4().to_string())
        .unwrap();
    let value = uuid::Uuid::new_v4().to_string();
    let primary = json!({
        "name":"invalid", "protocol":"openai", "endpoint":invalid.as_str(),
        "models":[], "secret":value,
    });
    let unified = json!({
        "name":"invalid", "protocol":"openai", "endpoint":upstream_url,
        "mode":"unified", "models":[], "secret":value,
        "endpoints":[
            {"endpoint":upstream_url, "secrets":[value]},
            {"endpoint":invalid.as_str(), "secrets":[value]},
        ],
    });
    for (path, input) in [
        ("providers/test", &primary),
        ("providers", &primary),
        ("providers", &unified),
    ] {
        let response = client
            .post(format!("http://{address}/api/v1/{path}"))
            .header("cookie", format!("sepia_session={session}"))
            .json(input)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let body: Value = response.json().await.unwrap();
        assert!(body["error"]["message"] == "provider endpoint must not contain user information");
    }
    assert_eq!(request_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(store.providers().await.unwrap().is_empty());
    assert!(events.try_recv().is_err());

    let preview = client
        .post(format!("http://{address}/api/v1/providers/test"))
        .header("cookie", format!("sepia_session={session}"))
        .json(&json!({"protocol":"openai","endpoint":upstream_url,"secret":"initial-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        preview.status(),
        200,
        "preview: {}",
        preview.text().await.unwrap()
    );
    assert!(store.providers().await.unwrap().is_empty());
    let created = client.post(format!("http://{address}/api/v1/providers"))
        .header("cookie", format!("sepia_session={session}"))
        .json(&json!({"name":"Discovered","protocol":"openai","endpoint":upstream_url,"models":[],"secret":"initial-secret","secrets":["initial-secret"],"group_id":"official","enabled":true}))
        .send().await.unwrap();
    assert_eq!(
        created.status(),
        200,
        "create: {}",
        created.text().await.unwrap()
    );
    let providers = store.providers().await.unwrap();
    assert_eq!(providers.len(), 1);
    assert_eq!(providers[0].models, vec!["discovered-model"]);
    let retested = client
        .post(format!(
            "http://{address}/api/v1/providers/{}/test",
            providers[0].id
        ))
        .header("cookie", format!("sepia_session={session}"))
        .json(&json!({"endpoint":upstream_url,"secret":"replacement-secret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        retested.status(),
        200,
        "retest: {}",
        retested.text().await.unwrap()
    );
    let models: Value = retested.json().await.unwrap();
    assert_eq!(models["models"][0], "discovered-model");
    let fallback = client
        .post(format!(
            "http://{address}/api/v1/providers/{}/test",
            providers[0].id
        ))
        .header("cookie", format!("sepia_session={session}"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        fallback.status(),
        200,
        "fallback: {}",
        fallback.text().await.unwrap()
    );
}

#[tokio::test]
async fn model_normalize_settings_round_trip_and_unknown_key_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("normalize.db"))
        .await
        .unwrap();
    let state = AppState {
        store: store.clone(),
        keys: KeyStore::testing(),
        http: std::sync::Arc::new(std::sync::Mutex::new((10, reqwest::Client::new()))),
        bootstrap_token: "bootstrap".into(),
        data_directory: directory.path().to_path_buf(),
        frontend_directory: "frontend/dist".into(),
        snapshots: std::sync::Arc::new(
            sepia_gateway::snapshot::Snapshots::load(&store)
                .await
                .unwrap(),
        ),
        ai_concurrency: Default::default(),
        key_health: Default::default(),
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        live: Default::default(),
        response_tasks: Default::default(),
        secure_cookie: false,
        trusted_proxy: false,
        metadata_source: sepia_gateway::metadata::DEFAULT_SOURCE.into(),
        litellm_source: String::new(),
        openrouter_source: String::new(),
        plugins: sepia_gateway::plugin::shared(
            sepia_gateway::plugin::PluginRuntime::new().unwrap(),
        ),
        ..AppState::for_testing(store.clone()).await
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let password = "normalize test password";
    let bootstrap = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":password,"token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":password}))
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
    let rules = json!({
        "model_normalize_router_prefixes": ["dmxapi-", "[官B]-"],
        "model_normalize_functional_suffixes": [
            "-cc", "-\\d{8}", "(?x)-[ ]mini$)]$|-vip$", "(?x) -[ab] mini $ | -vip $",
            "-[ab]mini$|-vip$", "-[a-z&&[ab]]mini$|-vip$", r"-(?:a|b)mini\z", "-super(?:mini$|vip$)"
        ],
        "model_normalize_explicit_mappings": [{"variant":"claude-opus-4-6","canonical":"claude-opus-4.6"}],
    });
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&rules)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "save: {}", saved.text().await.unwrap());
    let loaded: Value = client
        .get(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for (key, value) in rules.as_object().unwrap() {
        assert_eq!(&loaded[key], value, "setting {key} did not round-trip");
    }
    // Clearing a list persists an empty array (frontend falls back to builtins).
    let cleared = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"model_normalize_router_prefixes": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(cleared.status(), 200);
    let loaded: Value = client
        .get(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(loaded["model_normalize_router_prefixes"], json!([]));
    // The storage boundary now enforces the console editor's rule contract:
    // protected tokens, context sizes and unstable mappings are rejected
    // server-side, not only by the frontend validator.
    for bad in [
        json!({"model_normalize_functional_suffixes": ["-mini"]}),
        json!({"model_normalize_functional_suffixes": ["-mini$|-vip$"]}),
        json!({"model_normalize_functional_suffixes": ["-mi(?:ni$|cro$)|-vip$"]}),
        json!({"model_normalize_functional_suffixes": [r"-\bmini$|-vip$"]}),
        json!({"model_normalize_functional_suffixes": [r"-mini\b$|-vip$"]}),
        json!({"model_normalize_functional_suffixes": ["-mi(?i)ni$|-vip$"]}),
        json!({"model_normalize_functional_suffixes": ["-\\d+k"]}),
        json!({"model_normalize_router_prefixes": ["no-separator"]}),
        json!({"model_normalize_explicit_mappings": [{"variant":"a-cc","canonical":"b-cc"}]}),
        json!({"model_normalize_router_prefixes": "not-an-array"}),
    ] {
        let rejected = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&bad)
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400, "accepted bad rules: {bad}");
    }
    // The rejected writes never touched the stored suffix list.
    let loaded: Value = client
        .get(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        loaded["model_normalize_functional_suffixes"],
        rules["model_normalize_functional_suffixes"]
    );
    // Verify each regex against the persisted setting, including the error
    // reason and the previous value after every rejected write.
    let setting = "model_normalize_functional_suffixes";
    let mut expected = rules[setting].clone();
    for (suffix, protected) in [
        (r"-(?:mi|zz-)\b(?:ni|-[ab])$|-vip$", false),
        (r"-mi\b(?:ni|-[ab])$|-vip$", false),
        (r"-mi(?:\bni|crox)$|-vip$", false),
        ("-mi-[ab]$|-zz-ni$|-vip$", false),
        ("-(?:mi|ni){1,2}$|-vip$", true),
        ("-m[i-n]{2,3}$|-vip$", true),
        ("-m[ni]{1,3}$|-vip$", true),
        ("-(?:mi|ni)(?:mi|ni)?$|-vip$", true),
        ("-m[i-n]{2}[i-n]?$|-vip$", true),
        ("-m[ni][ni]?[ni]?$|-vip$", true),
        (r"-\bmini$|-vip$", true),
        (r"-mini\b$|-vip$", true),
        // Compare each assertion-heavy rule with its feasible branches.
        (r"-(?:mi\B|zz\b)-mini$|-vip$", true),
        ("-zz-mini$|-vip$", true),
        (r"-(?:mi\B|zz\b){1,2}-mini$|-vip$", true),
        ("-zz-mini$|-mizz-mini$|-vip$", true),
        (r"-zz\B(?:-mini$|x$)|-vip$", false),
        ("-zzx$|-vip$", false),
        (r"-mi(?:ni-\B[ab]$|crox$)|-vip$", false),
        ("-mi(?:$ni|crox)$|-vip$", false),
        (r"-mi(?:\zni|crox)$|-vip$", false),
        ("-microx$|-vip$", false),
        ("-m[ni]+$|-vip$", false),
        ("-(?:mi|ni){1,}$|-vip$", false),
    ] {
        let response = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&json!({(setting): [suffix]}))
            .send()
            .await
            .unwrap();
        if protected {
            assert_eq!(response.status(), 400, "{suffix}");
            assert!(
                response
                    .text()
                    .await
                    .unwrap()
                    .contains("protected model token 'mini'"),
                "{suffix}"
            );
        } else {
            assert_eq!(response.status(), 200, "{suffix}");
            expected = json!([suffix]);
        }
        let current: Value = client
            .get(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(current[setting], expected, "{suffix}");
    }
    let rejected = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"model_normalize_unknown": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
}

/// A multi-key settings POST carries the whole normalize rule set: it must be
/// validated as ONE merged candidate before any write. A request whose new
/// suffix list is fine alone but conflicts with the NEW mappings must be
/// rejected without persisting any of its keys — never a half-applied set.
#[tokio::test]
async fn multi_key_normalize_settings_validate_the_whole_set_before_writing() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("normalize-set.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    let url = |path: &str| format!("{base}{path}");
    let password = "normalize set password";
    assert_eq!(
        client
            .post(url("/api/v1/auth/bootstrap"))
            .json(&json!({"username":"admin","password":password,"token":"test"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":password}))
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
    // Stored baseline: -cc suffixes, no mappings.
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({
            "model_normalize_router_prefixes": [],
            "model_normalize_functional_suffixes": ["-cc"],
            "model_normalize_explicit_mappings": [],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
    // Whole-set replacement: -zz alone is valid, but the new mapping's
    // canonical b-zz is unstable under it. Whichever key the HashMap yields
    // first, the request must fail with NOTHING written.
    let rejected = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({
            "model_normalize_functional_suffixes": ["-zz"],
            "model_normalize_explicit_mappings": [{"variant":"a","canonical":"b-zz"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let loaded: Value = client
        .get(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        loaded["model_normalize_functional_suffixes"],
        json!(["-cc"]),
        "a rejected multi-key write must not persist any of its keys"
    );
    assert_eq!(loaded["model_normalize_explicit_mappings"], json!([]));
    // The valid whole-set replacement of the same shape succeeds.
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({
            "model_normalize_functional_suffixes": ["-zz"],
            "model_normalize_explicit_mappings": [{"variant":"a-zz","canonical":"b"}],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
}

/// A legal whole-set replacement whose mapping-first intermediate state is
/// invalid must still succeed: stored suffix -old with no mappings → new
/// suffix -new plus canonical foo-old. Writing mappings first leaves foo-old
/// unstable under the stored -old; suffixes-first happens to pass. The old
/// per-key path therefore rejected this legal swap at random (HashMap order);
/// validating the FINAL merged set once and writing it in one transaction
/// accepts it in any key order.
#[tokio::test]
async fn legal_normalize_replacement_with_invalid_intermediate_states_succeeds() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("normalize-swap.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    let url = |path: &str| format!("{base}{path}");
    let password = "normalize swap password";
    assert_eq!(
        client
            .post(url("/api/v1/auth/bootstrap"))
            .json(&json!({"username":"admin","password":password,"token":"test"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":password}))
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
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({
            "model_normalize_router_prefixes": [],
            "model_normalize_functional_suffixes": ["-old"],
            "model_normalize_explicit_mappings": [],
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
    // Repeat: HashMap iteration order is randomized per process, and the
    // mapping-first order is an invalid intermediate — every attempt must pass.
    for attempt in 0..8 {
        let saved = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&json!({
                "model_normalize_functional_suffixes": ["-new"],
                "model_normalize_explicit_mappings": [{"variant":"foo","canonical":"foo-old"}],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(
            saved.status(),
            200,
            "attempt {attempt}: {}",
            saved.text().await.unwrap()
        );
        // Restore the baseline for the next attempt (also a cross-invalid swap).
        let restored = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&json!({
                "model_normalize_functional_suffixes": ["-old"],
                "model_normalize_explicit_mappings": [],
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(restored.status(), 200, "{}", restored.text().await.unwrap());
    }
}

#[tokio::test]
async fn workspace_and_gateway_address_settings_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("gateway-settings.db"))
        .await
        .unwrap();
    let state = AppState {
        store: store.clone(),
        keys: KeyStore::testing(),
        http: std::sync::Arc::new(std::sync::Mutex::new((10, reqwest::Client::new()))),
        bootstrap_token: "bootstrap".into(),
        data_directory: directory.path().to_path_buf(),
        frontend_directory: "frontend/dist".into(),
        snapshots: std::sync::Arc::new(
            sepia_gateway::snapshot::Snapshots::load(&store)
                .await
                .unwrap(),
        ),
        ai_concurrency: Default::default(),
        key_health: Default::default(),
        routing_stats: sepia_gateway::strategy::RoutingStats::shared(),
        proxies: sepia_gateway::proxy::ProxyRuntime::shared(),
        tunnels: sepia_gateway::tunnel::shared(),
        events: Default::default(),
        live: Default::default(),
        response_tasks: Default::default(),
        secure_cookie: false,
        trusted_proxy: false,
        metadata_source: sepia_gateway::metadata::DEFAULT_SOURCE.into(),
        litellm_source: String::new(),
        openrouter_source: String::new(),
        plugins: sepia_gateway::plugin::shared(
            sepia_gateway::plugin::PluginRuntime::new().unwrap(),
        ),
        ..AppState::for_testing(store.clone()).await
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let password = "gateway settings password";
    let bootstrap = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"root","password":password,"token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"root","password":password}))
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
    let settings = json!({
        "workspace_name": "Team console",
        "gateway_deployment": "cloud",
        "gateway_protocol": "https",
        "gateway_host": "ai.example.com",
        "gateway_port": "8443",
    });
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&settings)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "save: {}", saved.text().await.unwrap());
    let loaded: Value = client
        .get(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for (key, value) in settings.as_object().unwrap() {
        assert_eq!(&loaded[key], value, "setting {key} did not round-trip");
    }
}

#[tokio::test]
async fn delete_all_routes_is_admin_only_and_clears_candidates() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("bulk-routes.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let provider: Value = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({"name":"Bulk","protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":["m"],"secret":"upstream-secret","group_id":"official","enabled":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let provider_id = provider["id"].as_i64().unwrap();
    for slug in ["bulk-a", "bulk-b"] {
        let created = client
            .post(url("/api/v1/routes"))
            .header("cookie", &cookie)
            .json(&json!({"slug":slug,"name":slug,"description":"","patterns":[slug],"candidates":[[provider_id,"m"]]}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200);
    }
    client
        .post(url("/api/v1/users"))
        .header("cookie", &cookie)
        .json(&json!({"username":"editor","password":"password123","role":"editor"}))
        .send()
        .await
        .unwrap();
    let editor_login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"editor","password":"password123"}))
        .send()
        .await
        .unwrap();
    let editor_cookie = editor_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let denied = client
        .delete(url("/api/v1/routes"))
        .header("cookie", &editor_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let deleted = client
        .delete(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let body: Value = deleted.json().await.unwrap();
    assert_eq!(body["deleted"], 2);
    let routes: Value = client
        .get(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(routes.as_array().unwrap().len(), 0);
    assert!(store.routes().await.unwrap().is_empty());
}

#[tokio::test]
async fn provider_model_removal_prunes_route_candidates_and_empty_routes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("prune-routes.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let provider = |name: &str, models: Value| json!({"name":name,"protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":models,"secret":"upstream-secret","group_id":"official","enabled":true});
    let first: Value = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&provider("Prune A", json!(["m-a", "m-b"])))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let second: Value = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&provider("Prune B", json!(["m-a"])))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_id = first["id"].as_i64().unwrap();
    let second_id = second["id"].as_i64().unwrap();
    for (slug, candidates) in [
        ("mixed", json!([[first_id, "m-b"], [second_id, "m-a"]])),
        ("doomed", json!([[first_id, "m-b"]])),
        ("untouched-empty", json!([[second_id, "m-a"]])),
    ] {
        let created = client
            .post(url("/api/v1/routes"))
            .header("cookie", &cookie)
            .json(&json!({"slug":slug,"name":slug,"description":"","patterns":[slug],"candidates":candidates}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200);
    }
    // A pre-existing empty route (update_route accepts an empty candidate
    // list) must survive an unrelated provider's model-list save.
    let routes: Value = client
        .get(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let empty_id = routes
        .as_array()
        .unwrap()
        .iter()
        .find(|route| route["slug"] == "untouched-empty")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let emptied = client
        .put(url(&format!("/api/v1/routes/{empty_id}")))
        .header("cookie", &cookie)
        .json(&json!({"slug":"untouched-empty","name":"untouched-empty","description":"","patterns":["untouched-empty"],"candidates":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(emptied.status(), 200);
    let updated = client
        .put(url(&format!("/api/v1/providers/{first_id}")))
        .header("cookie", &cookie)
        .json(&provider("Prune A", json!(["m-a"])))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    let routes: Value = client
        .get(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let routes = routes.as_array().unwrap();
    assert_eq!(
        routes.len(),
        2,
        "route with only removed models must be deleted; the unrelated empty route must survive"
    );
    let mixed = routes
        .iter()
        .find(|route| route["slug"] == "mixed")
        .unwrap();
    assert_eq!(
        mixed["candidates"],
        json!([[second_id, "m-a"]]),
        "only the pruned provider's candidate is removed"
    );
    let empty = routes
        .iter()
        .find(|route| route["slug"] == "untouched-empty")
        .unwrap();
    assert_eq!(empty["candidates"], json!([]));
}

#[tokio::test]
async fn provider_save_carries_the_monitor_toggle_and_omission_preserves_it() {
    // Issue #62: the console used to follow every provider save with a second
    // monitor PUT, rebuilding the runtime twice. The toggle now rides on the
    // save itself; a save that omits it must leave the monitor row alone.
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("provider-monitor-save.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    // Created the way callers that predate the field do: no monitor toggle.
    let created = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({"name":"Monitored","protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":["m"],"secret":"upstream-secret","group_id":"official","enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let provider_id: i64 = store.providers().await.unwrap()[0].id;
    let monitor_enabled = || async {
        let providers: Value = client
            .get(url("/api/v1/providers"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        providers
            .as_array()
            .unwrap()
            .iter()
            .find(|provider| provider["id"] == provider_id)
            .unwrap()["monitor"]["enabled"]
            .as_bool()
            .unwrap()
    };
    assert!(!monitor_enabled().await, "monitor starts off");
    async fn save(
        client: &reqwest::Client,
        cookie: &str,
        url: String,
        name: &str,
        monitor: Option<bool>,
    ) -> reqwest::Response {
        let mut body = json!({"name":name,"protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":["m"],"secret":"","group_id":"official","enabled":true});
        if let Some(enabled) = monitor {
            body["monitor"] = json!(enabled);
        }
        client
            .put(url)
            .header("cookie", cookie)
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    let save_url = || url(&format!("/api/v1/providers/{provider_id}"));
    let enabled = save(&client, &cookie, save_url(), "Monitored", Some(true)).await;
    assert_eq!(enabled.status(), 200, "{}", enabled.text().await.unwrap());
    assert!(monitor_enabled().await, "the save turned the monitor on");
    // Omitted toggle: the provider changes, the monitor row does not.
    let omitted = save(&client, &cookie, save_url(), "Renamed", None).await;
    assert_eq!(omitted.status(), 200, "{}", omitted.text().await.unwrap());
    assert!(
        monitor_enabled().await,
        "an omitted toggle keeps the monitor on"
    );
    assert_eq!(
        store.providers().await.unwrap()[0].name,
        "Renamed",
        "the omission still saved the provider"
    );
    let disabled = save(&client, &cookie, save_url(), "Monitored", Some(false)).await;
    assert_eq!(disabled.status(), 200, "{}", disabled.text().await.unwrap());
    assert!(!monitor_enabled().await, "the save turned the monitor off");
}

#[tokio::test]
async fn client_key_update_edits_metadata_and_preserves_secret() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("key-edit.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let created: Value = client
        .post(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .json(&json!({"name":"before","models":["m"],"token_limit":0,"max_amount_micros":0,"rpm":10,"tpm":0,"secret":"client-metadata-test-credential"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let plaintext = "client-metadata-test-credential".to_string();
    let policy = client
        .post(url(&format!("/api/v1/keys/{id}/policy")))
        .header("cookie", &cookie)
        .json(&json!({"ip_whitelist":["10.0.0.1"],"model_quotas":{"m":{"rpm":2,"tpm":50}},"allowed_groups":["official"],"excluded_providers":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(policy.status(), 200);
    client
        .post(url("/api/v1/users"))
        .header("cookie", &cookie)
        .json(&json!({"username":"editor","password":"password123","role":"editor"}))
        .send()
        .await
        .unwrap();
    let editor_login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"editor","password":"password123"}))
        .send()
        .await
        .unwrap();
    let editor_cookie = editor_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let denied = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &editor_cookie)
        .json(&json!({"name":"hijacked","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let expired = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .json(&json!({"name":"after","models":["m"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"expires_at":"2020-01-01T00:00"}))
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), 400);
    let before: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rejected = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .json(&json!({"name":"should-not-save","models":["*"],"token_limit":9000,"max_amount_micros":9000000,"rpm":100,"tpm":2000,"mcp_enabled":false,"mcp_write":true}))
        .send().await.unwrap();
    assert_eq!(rejected.status(), 400);
    let after: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after, before, "rejected MCP grant changed key metadata");
    let updated = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .json(&json!({"name":"after","models":["m","extra"],"token_limit":5000,"max_amount_micros":1500000,"rpm":60,"tpm":1000,"secret":"{{SECRET_363i2053}}"}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    let keys: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let record = keys
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["id"] == id)
        .unwrap();
    assert_eq!(record["name"], "after");
    assert_eq!(record["models"], json!(["m", "extra"]));
    assert_eq!(record["token_limit"], 5000);
    assert_eq!(record["max_amount_micros"], 1500000);
    assert_eq!(record["rpm"], 60);
    assert_eq!(record["tpm"], 1000);
    assert_eq!(record["ip_whitelist"], json!(["10.0.0.1"]));
    assert_eq!(record["model_quotas"], json!({"m":{"rpm":2,"tpm":50}}));
    assert_eq!(record["allowed_groups"], json!(["official"]));
    assert_eq!(record["excluded_providers"], json!([]));
    assert_eq!(record["model_groups"], json!([]));
    assert!(record.get("plaintext").is_none());
    assert!(record.get("token_hash").is_none());
    let authenticated = store.authenticate_client(&plaintext).await.unwrap();
    assert_eq!(
        authenticated.unwrap().id,
        id,
        "original plaintext stays valid"
    );
    // Round-trip: setting a future expiry then editing again with the same
    // echoed value succeeds (a stored expiry is not re-validated).
    let expiring = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .json(&json!({"name":"after","models":["m","extra"],"token_limit":5000,"max_amount_micros":1500000,"rpm":60,"tpm":1000,"expires_at":"2099-01-01T00:00"}))
        .send()
        .await
        .unwrap();
    assert_eq!(expiring.status(), 200);
    let keys: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stored_expiry = keys
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["id"] == id)
        .unwrap()["expires_at"]
        .as_str()
        .unwrap()
        .to_string();
    let echoed = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .json(&json!({"name":"renamed-again","models":["m","extra"],"token_limit":5000,"max_amount_micros":1500000,"rpm":60,"tpm":1000,"expires_at":stored_expiry}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        echoed.status(),
        200,
        "unchanged expiry round-trips through edit"
    );
    let missing = client
        .put(url("/api/v1/keys/999999"))
        .header("cookie", &cookie)
        .json(&json!({"name":"ghost","models":[],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 400);
}

#[tokio::test]
async fn client_key_delete_removes_key_policy_and_reservations() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("key-delete.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let created: Value = client
        .post(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .json(&json!({"name":"doomed","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":"client-deletion-test-credential"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();
    let plaintext = "client-deletion-test-credential".to_string();
    let policy = client
        .post(url(&format!("/api/v1/keys/{id}/policy")))
        .header("cookie", &cookie)
        .json(&json!({"ip_whitelist":["10.0.0.1"],"model_quotas":{},"allowed_groups":[],"excluded_providers":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(policy.status(), 200);
    // An open reservation (no CASCADE) must not block the delete.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("key-delete.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("INSERT INTO quota_reservations (id, client_key_id, model, token_estimate, amount_micros, created_at) VALUES ('res-1', ?, 'm', 100, 0, '2026-01-01T00:00:00+00:00')")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    // A recorded request (no ON DELETE rule) must survive with a NULL key.
    sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES ('req-1', ?, 'openai', 'm', 'success', '2026-01-01T00:00:00+00:00')")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    client
        .post(url("/api/v1/users"))
        .header("cookie", &cookie)
        .json(&json!({"username":"editor","password":"password123","role":"editor"}))
        .send()
        .await
        .unwrap();
    let editor_login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"editor","password":"password123"}))
        .send()
        .await
        .unwrap();
    let editor_cookie = editor_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let denied = client
        .delete(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &editor_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let deleted = client
        .delete(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    // The key is staged at once and removed on a background task (issue #23);
    // wait for the row to go before checking what cascaded from it.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM client_keys WHERE id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
        if left == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the staged key removal did not finish"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let keys: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(keys.as_array().unwrap().iter().all(|key| key["id"] != id));
    assert!(
        store
            .authenticate_client(&plaintext)
            .await
            .unwrap()
            .is_none()
    );
    let reservations: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM quota_reservations WHERE client_key_id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reservations, 0);
    let policies: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM client_key_policies WHERE client_key_id = ?")
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(policies, 0);
    let history: Option<i64> =
        sqlx::query_scalar("SELECT client_key_id FROM requests WHERE id = 'req-1'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        history, None,
        "request history survives with a NULL key reference"
    );
    let missing = client
        .delete(url("/api/v1/keys/999999"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn new_route_auto_grants_keys_that_selected_all_routes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("auto-grant.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let provider: Value = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({"name":"Grant","protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":["m"],"secret":"upstream-secret","group_id":"official","enabled":true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let provider_id = provider["id"].as_i64().unwrap();
    let create_route = |slug: &'static str, enabled: bool| {
        let client = client.clone();
        let cookie = cookie.clone();
        async move {
            let response = client
                .post(url("/api/v1/routes"))
                .header("cookie", &cookie)
                .json(&json!({"slug":slug,"name":slug,"description":"","patterns":[slug],"candidates":[[provider_id,"m"]],"enabled":enabled}))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
        }
    };
    let create_key = |name: &'static str, models: Value| {
        let client = client.clone();
        let cookie = cookie.clone();
        async move {
            let created: Value = client
                .post(url("/api/v1/keys"))
                .header("cookie", &cookie)
                .json(&json!({"name":name,"models":models,"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            created["id"].as_i64().unwrap()
        }
    };
    // First route: no key may be extended (empty selection is ambiguous).
    let early = create_key("early", json!([])).await;
    create_route("alpha", true).await;
    let keys_after_first = store.client_keys().await.unwrap();
    assert!(
        keys_after_first
            .iter()
            .find(|key| key.id == early)
            .unwrap()
            .models
            .is_empty()
    );
    create_route("beta", true).await;
    create_route("disabled-route", false).await;
    let all = create_key("all", json!(["alpha", "beta"])).await;
    let partial = create_key("partial", json!(["alpha"])).await;
    let wildcard = create_key("wildcard", json!(["*"])).await;
    let grouped = create_key("grouped", json!([])).await;
    let group: Value = client
        .post(url("/api/v1/model-groups"))
        .header("cookie", &cookie)
        .json(&json!({"name":"Group","members":["alpha","beta"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let group_id = group["id"].as_i64().unwrap();
    let group_policy = client
        .post(url(&format!("/api/v1/keys/{grouped}/policy")))
        .header("cookie", &cookie)
        .json(&json!({"ip_whitelist":[],"model_quotas":{},"allowed_groups":[],"excluded_providers":[],"model_groups":[group_id]}))
        .send()
        .await
        .unwrap();
    assert_eq!(group_policy.status(), 200);
    let disabled_key = create_key("disabled-key", json!(["alpha", "beta"])).await;
    let disabled = client
        .post(url(&format!("/api/v1/keys/{disabled_key}/enabled")))
        .header("cookie", &cookie)
        .json(&json!({"enabled":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), 200);
    create_route("gamma", true).await;
    let keys = store.client_keys().await.unwrap();
    let models_of = |id: i64| keys.iter().find(|key| key.id == id).unwrap().models.clone();
    assert_eq!(models_of(all), vec!["alpha", "beta", "gamma"]);
    assert_eq!(models_of(partial), vec!["alpha"]);
    assert_eq!(models_of(wildcard), vec!["*"]);
    assert!(
        models_of(grouped).is_empty(),
        "model-group keys are never extended"
    );
    assert!(models_of(early).is_empty());
    // The disabled key keeps its stored scope: auto-grant only touches enabled keys.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("auto-grant.db").display()
        ))
        .await
        .unwrap();
    let disabled_models: String = sqlx::query_scalar("SELECT models FROM client_keys WHERE id = ?")
        .bind(disabled_key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        disabled_models,
        serde_json::to_string(&json!(["alpha", "beta"])).unwrap()
    );
    // A second new route only extends keys that now cover every enabled route.
    create_route("delta", true).await;
    let keys = store.client_keys().await.unwrap();
    assert_eq!(
        keys.iter().find(|key| key.id == all).unwrap().models,
        vec!["alpha", "beta", "gamma", "delta"]
    );
    assert_eq!(
        keys.iter().find(|key| key.id == partial).unwrap().models,
        vec!["alpha"]
    );
}

#[tokio::test]
async fn single_address_save_updates_the_inference_endpoint_and_key_removal_persists() {
    // Issue #7: a single-address save only rewrote `providers.endpoint` while
    // inference read the stale `provider_endpoints` row, and removing keys in
    // the dialog never submitted a delete. Both must persist end to end.
    use axum::response::IntoResponse;
    use axum::routing::any;
    use sepia_gateway::{NewProvider, NewRoute, ProviderProtocol, UpsertClientKey};
    async fn upstream(tag: &'static str, accept: &'static str) -> std::net::SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(
            axum::serve(
                listener,
                axum::Router::new().fallback(any(move |request: axum::extract::Request| async move {
                    if request.uri().path().ends_with("/models") {
                        return Json(json!({"data":[{"id":"m"}]})).into_response();
                    }
                    let secret = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("");
                    if secret != accept {
                        return (
                            axum::http::StatusCode::UNAUTHORIZED,
                            Json(json!({"error":{"message":"bad key"}})),
                        )
                            .into_response();
                    }
                    Json(json!({"id":"chat","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":tag},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).into_response()
                })),
            )
            .into_future(),
        );
        address
    }
    let old_upstream = upstream("old-address", "Bearer old-key-1").await;
    // Address B only accepts the newly entered key, proving inference uses it
    // (a stale old key would be rejected with 401).
    let new_upstream = upstream("new-address", "Bearer new-key").await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("single-save.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "single".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{old_upstream}/v1"),
                models: vec!["m".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "old-key-1",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let old_key_2 = store
        .add_provider_key(provider.id, "old-key-2", None, None, &keys)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "m".into(),
            name: "m".into(),
            description: String::new(),
            patterns: vec!["m".into()],
            provider_id: provider.id,
            model: "m".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "m".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store.set_route_enabled(route.id, true).await.unwrap();
    let plaintext = store
        .create_client_key(UpsertClientKey {
            name: "single-save".into(),
            models: vec!["m".into()],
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
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    // Record history against the doomed key so its delete must not cascade it.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("single-save.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("INSERT INTO requests (id, protocol, model, status, created_at) VALUES ('req-old', 'openai', 'm', 'success', '2026-01-01T00:00:00+00:00')")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO attempts (request_id, provider_id, provider_key_id, model, status, created_at) VALUES ('req-old', ?, ?, 'm', 'success', '2026-01-01T00:00:00+00:00')")
        .bind(provider.id)
        .bind(old_key_2)
        .execute(&pool)
        .await
        .unwrap();
    // The dialog's save: address A -> B, old keys removed, one new key entered.
    let saved = client
        .put(url(&format!("/api/v1/providers/{}", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"name":"single","protocol":"openai","endpoint":format!("http://{new_upstream}/v1"),"models":["m"],"secret":"","secrets":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "{}", saved.text().await.unwrap());
    let stored_endpoints = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(stored_endpoints.len(), 1);
    assert_eq!(
        stored_endpoints[0].endpoint,
        format!("http://{new_upstream}/v1"),
        "single-address save must update the endpoint row inference reads"
    );
    // Both stored old keys are removed exactly as the dialog submits them.
    let old_key_1 = store.provider_keys(provider.id).await.unwrap()[0].id;
    for key_id in [old_key_1, old_key_2] {
        let removed = client
            .delete(url(&format!(
                "/api/v1/providers/{}/keys/{key_id}",
                provider.id
            )))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(removed.status(), 200);
    }
    // Single-mode saves submit newly entered keys through the key endpoint.
    let added = client
        .post(url(&format!("/api/v1/providers/{}/keys", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"secret":"new-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(added.status(), 200, "{}", added.text().await.unwrap());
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
        .find(|item| item["id"] == provider.id)
        .unwrap();
    assert_eq!(row["endpoint"], format!("http://{new_upstream}/v1"));
    assert_eq!(row["key_count"], 1, "only the newly entered key remains");
    let key_ids: Vec<i64> = row["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| key["id"].as_i64().unwrap())
        .collect();
    assert!(!key_ids.contains(&old_key_2));
    // Real inference now relays to address B, never the stale row.
    let chat = client
        .post(url("/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    let body: Value = chat.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "new-address");
    // History keeps its attempt even though the key row is gone.
    let attempts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM attempts WHERE request_id = 'req-old'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(attempts, 1);
    let missing = client
        .delete(url(&format!(
            "/api/v1/providers/{}/keys/999999",
            provider.id
        )))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn client_key_creation_does_not_disclose_generated_secret_or_hint() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("key-hint.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let created: Value = client
        .post(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .json(&json!({"name":"hinted","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(created.get("plaintext").is_none());
    let id = created["id"].as_i64().unwrap();
    let list: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["id"] == id)
        .unwrap();
    assert_eq!(row["copyable"], true);
    assert_eq!(row["token_hint"], Value::Null);
    assert!(row.get("plaintext").is_none());
    assert!(row.get("token_hash").is_none());
    let updated = client
        .put(url(&format!("/api/v1/keys/{id}")))
        .header("cookie", &cookie)
        .json(&json!({"name":"renamed","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    let list: Value = client
        .get(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["id"] == id)
        .unwrap();
    assert_eq!(row["copyable"], true);
    assert_eq!(row["token_hint"], Value::Null);
}

#[tokio::test]
async fn client_key_copy_can_disable_and_restore_the_totp_requirement() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("key-copy-totp.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let password = "copy setting password";
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":password,"token":"test"}))
        .send()
        .await
        .unwrap();
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":password}))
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
    let secret = "abcdefghijklmnop.qrstuvwx";
    let created: Value = client
        .post(url("/api/v1/keys"))
        .header("cookie", &cookie)
        .json(&json!({"name":"copyable","models":["*"],"token_limit":0,"max_amount_micros":0,"rpm":0,"tpm":0,"secret":secret}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = created["id"].as_i64().unwrap();

    let denied_without_code = client
        .post(url(&format!("/api/v1/keys/{id}/copy")))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_without_code.status(), 400);

    let disabled = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"require_totp_for_key_copy":false}))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), 200);
    let copied: Value = client
        .post(url(&format!("/api/v1/keys/{id}/copy")))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(copied["secret"], secret);

    let enabled = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"require_totp_for_key_copy":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), 200);
    let denied_again = client
        .post(url(&format!("/api/v1/keys/{id}/copy")))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_again.status(), 400);
}

#[tokio::test]
async fn short_custom_secret_hint_never_reveals_the_full_plaintext() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("short-hint.db"))
        .await
        .unwrap();
    // User-supplied secrets of any length are accepted; the hint is readable
    // by EVERY authenticated role (GET /keys), so a short secret must never
    // collapse to its full plaintext.
    for secret in ["short-key", "ab", "a", "十五字符以内的密钥"] {
        let created = store
            .create_client_key(UpsertClientKey {
                name: format!("short-{secret}"),
                models: vec!["*".into()],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: Some(secret.into()),
            })
            .await
            .unwrap();
        assert_eq!(created.plaintext, secret);
        let stored = store.client_keys().await.unwrap();
        let stored = stored.iter().find(|key| key.id == created.id).unwrap();
        let hint = stored.token_hint.as_deref().unwrap();
        assert!(hint.ends_with('…'));
        // The visible head must be a STRICT prefix of the secret: a 1–4
        // character secret may never collapse to its full plaintext (the
        // trailing ellipsis alone does not hide anything).
        let head = hint.trim_end_matches('…');
        assert!(secret.starts_with(head));
        assert!(
            head.chars().count() < secret.chars().count(),
            "hint leaked the full secret: {secret}"
        );
        let keep = (secret.chars().count() / 2).min(4);
        let expected: String = secret.chars().take(keep).collect();
        assert_eq!(hint, format!("{expected}…"));
    }
}

#[tokio::test]
async fn key_usage_reports_period_totals_and_quota_counters() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("key-usage.db");
    let store = Store::connect(&path).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    let key_input = |name: &str| sepia_gateway::UpsertClientKey {
        name: name.into(),
        models: vec!["*".into()],
        token_limit: 0,
        max_amount_micros: 0,
        rpm: 0,
        tpm: 0,
        expires_at: None,
        secret: None,
    };
    let busy = store.create_client_key(key_input("busy")).await.unwrap();
    let idle = store.create_client_key(key_input("idle")).await.unwrap();
    // Two in-window requests for the busy key: one success, one failure.
    let ok = store
        .begin_request(busy.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&ok, "success", 100, 50, Some(900), 20, 0, 0)
        .await
        .unwrap();
    let bad = store
        .begin_request(busy.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&bad, "failed", 10, 5, Some(100), 5, 0, 0)
        .await
        .unwrap();
    // One request outside the 30-day window: never counted in period usage.
    let old = store
        .begin_request(busy.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request_with_cost(&old, "success", 7, 7, Some(7), 7, 0, 0)
        .await
        .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE requests SET created_at = strftime('%Y-%m-%dT%H:%M:%S+00:00', 'now', '-40 days') WHERE id = ?")
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    // Quota counters: an all-time minute bucket, today's day bucket and the
    // current minute bucket, each with distinct values.
    for (period, requests, tokens, amount) in [
        ("202001010000", 9i64, 500i64, 0i64),
        (&chrono::Utc::now().format("%Y%m%d").to_string(), 0, 0, 77),
        (
            &chrono::Utc::now().format("%Y%m%d%H%M").to_string(),
            3,
            1200,
            0,
        ),
    ] {
        sqlx::query("INSERT INTO quota_usage (client_key_id, period, requests, tokens, amount_micros) VALUES (?, ?, ?, ?, ?)")
            .bind(busy.id)
            .bind(period)
            .bind(requests)
            .bind(tokens)
            .bind(amount)
            .execute(&pool)
            .await
            .unwrap();
    }
    pool.close().await;
    let response = client
        .get(url("/api/v1/keys/usage?period=30 days"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let keys = body["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 2);
    let busy_row = keys.iter().find(|key| key["key_id"] == busy.id).unwrap();
    assert_eq!(busy_row["requests"], 2);
    assert_eq!(busy_row["successful"], 1);
    assert_eq!(busy_row["tokens"], 165);
    assert_eq!(busy_row["cost_micros"], 1000);
    assert_eq!(busy_row["token_limit_used"], 1700);
    assert_eq!(busy_row["amount_used_today_micros"], 77);
    assert_eq!(busy_row["rpm_used"], 3);
    assert_eq!(busy_row["tpm_used"], 1200);
    // The idle key reports zeros for every counter, never omitted keys.
    let idle_row = keys.iter().find(|key| key["key_id"] == idle.id).unwrap();
    for field in [
        "requests",
        "successful",
        "tokens",
        "cost_micros",
        "token_limit_used",
        "amount_used_today_micros",
        "rpm_used",
        "tpm_used",
    ] {
        assert_eq!(idle_row[field], 0, "idle.{field}");
    }
    // `all` includes the out-of-window request.
    let all: Value = client
        .get(url("/api/v1/keys/usage?period=all"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let busy_all = all["keys"]
        .as_array()
        .unwrap()
        .iter()
        .find(|key| key["key_id"] == busy.id)
        .unwrap();
    assert_eq!(busy_all["requests"], 3);
    assert_eq!(busy_all["tokens"], 179);
    // Invalid periods are rejected like the analytics endpoint.
    let bad_period = client
        .get(url("/api/v1/keys/usage?period=bogus"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_period.status(), 400);
}
#[tokio::test]
async fn provider_test_and_probe_use_draft_static_headers_without_persisting() {
    use axum::{
        Router,
        http::HeaderMap,
        routing::{get, post},
    };
    use sepia_gateway::server::app;
    use std::sync::{Arc, Mutex};

    type RecordedDraftHeaders = Arc<Mutex<Vec<(String, String, String, String)>>>;

    fn header(headers: &HeaderMap, name: &str) -> String {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string()
    }
    fn last_recorded(recorded: &RecordedDraftHeaders) -> (String, String, String, String) {
        recorded.lock().unwrap().last().cloned().unwrap()
    }

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("provider-test-headers.db"))
        .await
        .unwrap();
    store
        .bootstrap("admin", "admin-pass", "test", "test")
        .await
        .unwrap();
    let (session, _) = store.login("admin", "admin-pass").await.unwrap();

    let recorded = Arc::new(Mutex::new(Vec::<(String, String, String, String)>::new()));
    let models_recorded = recorded.clone();
    let probe_recorded = recorded.clone();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_address = upstream.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            upstream,
            Router::new()
                .route(
                    "/v1/models",
                    get(move |headers: HeaderMap| {
                        let recorded = models_recorded.clone();
                        async move {
                            recorded.lock().unwrap().push((
                                "models".into(),
                                header(&headers, "user-agent"),
                                header(&headers, "x-draft"),
                                header(&headers, "authorization"),
                            ));
                            Json(json!({"data":[{"id":"m"}]}))
                        }
                    }),
                )
                .route(
                    "/v1/chat/completions",
                    post(move |headers: HeaderMap| {
                        let recorded = probe_recorded.clone();
                        async move {
                            recorded.lock().unwrap().push((
                                "probe".into(),
                                header(&headers, "user-agent"),
                                header(&headers, "x-draft"),
                                header(&headers, "authorization"),
                            ));
                            Json(json!({
                                "id":"chat-probe",
                                "object":"chat.completion",
                                "model":"m",
                                "choices":[{"index":0,"message":{"role":"assistant","content":"pong"},"finish_reason":"stop"}],
                                "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
                            }))
                        }
                    }),
                ),
        )
        .into_future(),
    );

    let state = AppState::for_testing(store.clone()).await;
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_address = gateway.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            gateway,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let base = format!("http://{gateway_address}");
    let cookie = format!("sepia_session={session}");
    let endpoint = format!("http://{upstream_address}/v1");

    let created = client
        .post(format!("{base}/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"Header draft",
            "protocol":"openai",
            "endpoint":endpoint,
            "models":["m"],
            "secret":"saved-secret",
            "group_id":"official",
            "enabled":true,
            "headers":[{"name":"User-Agent","value":"stored-agent"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let provider_id = created.json::<Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();

    // New-provider preview uses the draft header; the stored provider is
    // created only by the explicit POST above, never by preview.
    let preview = client
        .post(format!("{base}/api/v1/providers/test"))
        .header("cookie", &cookie)
        .json(&json!({
            "protocol":"openai",
            "endpoint":endpoint,
            "secret":"preview-secret",
            "headers":[{"name":"X-Draft","value":"preview"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(preview.status(), 200, "{}", preview.text().await.unwrap());
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "models");
    assert_ne!(last.1, "stored-agent");
    assert_eq!(last.2, "preview");
    assert_eq!(last.3, "Bearer preview-secret");

    let before_reject = recorded.lock().unwrap().len();
    let rejected = client
        .post(format!("{base}/api/v1/providers/test"))
        .header("cookie", &cookie)
        .json(&json!({
            "protocol":"openai",
            "endpoint":endpoint,
            "secret":"preview-secret",
            "headers":[{"name":"Authorization","value":"Bearer override"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    assert_eq!(recorded.lock().unwrap().len(), before_reject);

    // Saved provider discovery: omitted headers keep the stored static header.
    let saved_omitted = client
        .post(format!("{base}/api/v1/providers/{provider_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        saved_omitted.status(),
        200,
        "{}",
        saved_omitted.text().await.unwrap()
    );
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "models");
    assert_eq!(last.1, "stored-agent");
    assert_eq!(last.2, "");
    assert_eq!(last.3, "Bearer saved-secret");

    // A draft header replaces the stored list for this test only.
    let saved_draft = client
        .post(format!("{base}/api/v1/providers/{provider_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({"headers":[{"name":"X-Draft","value":"saved-draft"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        saved_draft.status(),
        200,
        "{}",
        saved_draft.text().await.unwrap()
    );
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "models");
    assert_ne!(last.1, "stored-agent");
    assert_eq!(last.2, "saved-draft");
    assert_eq!(last.3, "Bearer saved-secret");

    // An explicit empty list clears stored headers for this test.
    let saved_cleared = client
        .post(format!("{base}/api/v1/providers/{provider_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({"headers":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        saved_cleared.status(),
        200,
        "{}",
        saved_cleared.text().await.unwrap()
    );
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "models");
    assert_ne!(last.1, "stored-agent");
    assert_eq!(last.2, "");
    assert_eq!(last.3, "Bearer saved-secret");

    let before_reject = recorded.lock().unwrap().len();
    let saved_rejected = client
        .post(format!("{base}/api/v1/providers/{provider_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({"headers":[{"name":"X-Api-Key","value":"leak"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved_rejected.status(), 400);
    assert_eq!(recorded.lock().unwrap().len(), before_reject);

    // Inference probe: draft headers apply, omitted keeps stored, empty clears.
    let probe_draft = client
        .post(format!("{base}/api/v1/providers/{provider_id}/probe"))
        .header("cookie", &cookie)
        .json(&json!({
            "model":"m",
            "headers":[{"name":"X-Draft","value":"probe-draft"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        probe_draft.status(),
        200,
        "{}",
        probe_draft.text().await.unwrap()
    );
    let probe_body: Value = probe_draft.json().await.unwrap();
    assert_eq!(probe_body["result"]["ok"], true, "{probe_body}");
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "probe");
    assert_ne!(last.1, "stored-agent");
    assert_eq!(last.2, "probe-draft");
    assert_eq!(last.3, "Bearer saved-secret");

    let probe_omitted = client
        .post(format!("{base}/api/v1/providers/{provider_id}/probe"))
        .header("cookie", &cookie)
        .json(&json!({"model":"m"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        probe_omitted.status(),
        200,
        "{}",
        probe_omitted.text().await.unwrap()
    );
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "probe");
    assert_eq!(last.1, "stored-agent");
    assert_eq!(last.2, "");
    assert_eq!(last.3, "Bearer saved-secret");

    let probe_cleared = client
        .post(format!("{base}/api/v1/providers/{provider_id}/probe"))
        .header("cookie", &cookie)
        .json(&json!({"model":"m","headers":[]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        probe_cleared.status(),
        200,
        "{}",
        probe_cleared.text().await.unwrap()
    );
    let last = last_recorded(&recorded);
    assert_eq!(last.0, "probe");
    assert_ne!(last.1, "stored-agent");
    assert_eq!(last.2, "");
    assert_eq!(last.3, "Bearer saved-secret");

    let before_reject = recorded.lock().unwrap().len();
    let probe_rejected = client
        .post(format!("{base}/api/v1/providers/{provider_id}/probe"))
        .header("cookie", &cookie)
        .json(&json!({
            "model":"m",
            "headers":[{"name":"Authorization","value":"Bearer override"}]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(probe_rejected.status(), 400);
    assert_eq!(recorded.lock().unwrap().len(), before_reject);

    // Draft overrides never persist to the stored provider.
    let listed: Value = client
        .get(format!("{base}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed[0]["headers"],
        json!([{"name":"User-Agent","value":"stored-agent"}])
    );
}

#[tokio::test]
async fn channel_groups_rename_and_delete_protect_builtin_and_references() {
    use sepia_gateway::UpsertClientKey;
    use sepia_gateway::policy::ClientPolicy;
    use sepia_gateway::server::app;

    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("channel-groups.db"))
        .await
        .unwrap();
    store
        .bootstrap("admin", "admin-pass", "test", "test")
        .await
        .unwrap();
    let (session, _) = store.login("admin", "admin-pass").await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let gateway = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gateway_address = gateway.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            gateway,
            app(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let base = format!("http://{gateway_address}");
    let cookie = format!("sepia_session={session}");

    let created = client
        .post(format!("{base}/api/v1/groups"))
        .header("cookie", &cookie)
        .json(&json!({"id":"group-custom","name":"Shared","description":"team"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    for (id, name) in [("group-upper", "SHARED"), ("official", "Official copy")] {
        let rejected = client
            .post(format!("{base}/api/v1/groups"))
            .header("cookie", &cookie)
            .json(&json!({"id":id,"name":name,"description":""}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400, "create {id}/{name}");
    }

    let provider = client
        .post(format!("{base}/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"Grouped",
            "protocol":"openai",
            "endpoint":"http://127.0.0.1:9/v1",
            "models":["m"],
            "secret":"upstream-secret",
            "group_id":"group-custom",
            "enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(provider.status(), 200, "{}", provider.text().await.unwrap());
    let provider_id = provider.json::<Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    group_events::channel_group_action_names_publish_after_commit(&state, &cookie, provider_id)
        .await;
    let key = store
        .create_client_key(UpsertClientKey {
            name: "policy-key".into(),
            models: vec![],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let policy = ClientPolicy {
        allowed_groups: vec!["group-custom".to_string()],
        ..Default::default()
    };
    store.set_client_policy(key.id, &policy).await.unwrap();
    assert!(store.provider_allowed(key.id, provider_id).await.unwrap());

    // Renaming keeps the id, so provider membership and key-policy grants
    // continue to mean the same group.
    let mut events = state.events.subscribe();
    let renamed = client
        .put(format!("{base}/api/v1/groups/group-custom"))
        .header("cookie", &cookie)
        .json(&json!({"name":"Shared renamed","description":"updated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(renamed.status(), 200);
    let renamed: Value = renamed.json().await.unwrap();
    assert_eq!(renamed["id"], "group-custom");
    assert_eq!(renamed["name"], "Shared renamed");
    assert_eq!(renamed["description"], "updated");
    let domains = tokio::time::timeout(std::time::Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(domains, vec!["groups"]);
    assert_eq!(
        store.provider(provider_id).await.unwrap().group_id,
        "group-custom"
    );
    assert_eq!(
        store.client_policy(key.id).await.unwrap().allowed_groups,
        vec!["group-custom".to_string()]
    );
    assert!(store.provider_allowed(key.id, provider_id).await.unwrap());

    for (method, path) in [
        (reqwest::Method::PUT, "/api/v1/groups/official"),
        (reqwest::Method::DELETE, "/api/v1/groups/official"),
        (reqwest::Method::PUT, "/api/v1/groups/free"),
        (reqwest::Method::DELETE, "/api/v1/groups/team"),
    ] {
        let request = if method == reqwest::Method::PUT {
            client
                .put(format!("{base}{path}"))
                .header("cookie", &cookie)
                .json(&json!({"name":"Renamed built-in","description":""}))
        } else {
            client
                .delete(format!("{base}{path}"))
                .header("cookie", &cookie)
        };
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 400, "{method} {path}");
    }
    let missing_update = client
        .put(format!("{base}/api/v1/groups/missing"))
        .header("cookie", &cookie)
        .json(&json!({"name":"Missing","description":""}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_update.status(), 404);
    let missing_delete = client
        .delete(format!("{base}/api/v1/groups/missing"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_delete.status(), 404);

    // A provider reference blocks deletion.
    let referenced = client
        .delete(format!("{base}/api/v1/groups/group-custom"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(referenced.status(), 409);
    let listed: Value = client
        .get(format!("{base}/api/v1/groups"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .any(|group| group["id"] == "group-custom")
    );

    // Moving the provider away leaves the client-key policy pinning the
    // group: deletion stays rejected instead of leaving a dangling grant.
    store
        .set_provider_group(provider_id, "official")
        .await
        .unwrap();
    let policy_referenced = client
        .delete(format!("{base}/api/v1/groups/group-custom"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(policy_referenced.status(), 409);

    store
        .set_client_policy(key.id, &ClientPolicy::default())
        .await
        .unwrap();
    let deleted = client
        .delete(format!("{base}/api/v1/groups/group-custom"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let listed: Value = client
        .get(format!("{base}/api/v1/groups"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .all(|group| group["id"] != "group-custom")
    );
}

/// The administrator can make one theme the theme of the whole gateway: it is
/// stored through `/settings`, the public status answers it so the sign-in
/// page shows it too, and every part is validated on its own.
#[tokio::test]
async fn shared_theme_round_trips_is_public_and_validates_each_part() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("shared-theme.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let base = format!("http://{address}");
    let client = reqwest::Client::new();
    let url = |path: &str| format!("{base}{path}");
    let public_theme = || async {
        client
            .get(url("/api/v1/auth/status"))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap()["theme"]
            .clone()
    };
    // Nothing is shared until an administrator turns it on.
    assert_eq!(public_theme().await, Value::Null);
    let password = "shared theme password";
    assert_eq!(
        client
            .post(url("/api/v1/auth/bootstrap"))
            .json(&json!({"username":"admin","password":password,"token":"test"}))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    let login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"admin","password":password}))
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
    // A client key has no business choosing the console theme.
    let theme = json!({
        "shared_theme_enabled": true,
        "shared_theme_skin": "octopus",
        "shared_theme_mode": "light",
        "shared_theme_accent": "Sky",
        "shared_theme_log_style": "sepia",
        "shared_theme_nav_layout": "octopus",
        "shared_theme_sidebar_width": 288,
    });
    assert_eq!(
        client
            .post(url("/api/v1/settings"))
            .json(&theme)
            .send()
            .await
            .unwrap()
            .status(),
        401
    );
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&theme)
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200, "save: {}", saved.text().await.unwrap());
    let loaded: Value = client
        .get(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    for (key, value) in theme.as_object().unwrap() {
        assert_eq!(&loaded[key], value, "setting {key} did not round-trip");
    }
    // The shared theme is public: the sign-in page needs it without a session.
    assert_eq!(
        public_theme().await,
        json!({
            "skin": "octopus",
            "mode": "light",
            "accent": "Sky",
            "log_style": "sepia",
            "nav_layout": "octopus",
            "sidebar_width": 288,
        })
    );

    // Every part is validated on its own; a rejected save stores nothing.
    for (key, value, needle) in [
        ("shared_theme_enabled", json!("yes"), "must be a boolean"),
        (
            "shared_theme_skin",
            json!("neon"),
            "shared_theme_skin must be one of",
        ),
        (
            "shared_theme_mode",
            json!("taupe"),
            "shared_theme_mode must be one of",
        ),
        (
            "shared_theme_accent",
            json!("Mint"),
            "shared_theme_accent must be one of",
        ),
        (
            "shared_theme_log_style",
            json!("cards"),
            "shared_theme_log_style must be one of",
        ),
        (
            "shared_theme_nav_layout",
            json!("rail"),
            "shared_theme_nav_layout must be one of",
        ),
        (
            "shared_theme_sidebar_width",
            json!(250),
            "shared_theme_sidebar_width must be one of",
        ),
    ] {
        let rejected = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&json!({ key: value }))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400, "{key}");
        assert!(rejected.text().await.unwrap().contains(needle), "{key}");
    }
    let stored = store.settings().await.unwrap();
    assert_eq!(stored["shared_theme_sidebar_width"], 288);
    assert_eq!(stored["shared_theme_skin"], "octopus");

    // Turning the shared theme off stops the public answer; the stored parts
    // stay, so turning it on again keeps the last choice.
    let disabled = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"shared_theme_enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), 200);
    assert_eq!(public_theme().await, Value::Null);
    let stored = store.settings().await.unwrap();
    assert_eq!(stored["shared_theme_skin"], "octopus");

    // The flag saved on its own still answers a complete theme: the parts
    // missing from the store take the console defaults.
    let only_flag = tempfile::tempdir().unwrap();
    let fresh = Store::connect(&only_flag.path().join("flag-only.db"))
        .await
        .unwrap();
    fresh
        .set_setting("shared_theme_enabled", &json!(true))
        .await
        .unwrap();
    assert_eq!(
        Store::shared_theme_value(&fresh.settings().await.unwrap()),
        Some(json!({
            "skin": "sepia",
            "mode": "dark",
            "accent": "Sage",
            "log_style": "sepia",
            "nav_layout": "sepia",
            "sidebar_width": 216,
        }))
    );
}

#[tokio::test]
async fn provider_address_projection_is_read_only_and_requires_correction() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("addresses.db");
    let store = Store::connect(&path).await.unwrap();
    let account = uuid::Uuid::new_v4().to_string();
    let setup = uuid::Uuid::new_v4().to_string();
    store
        .bootstrap(&account, &uuid::Uuid::new_v4().to_string(), &setup, &setup)
        .await
        .unwrap();
    let session = store.login_token(&account).await.unwrap();
    let plugin = "plugin://adapter";
    let provider = store
        .create_provider_without_keys(sepia_gateway::NewProvider {
            name: "original".into(),
            protocol: sepia_gateway::ProviderProtocol::OpenAI,
            endpoint: plugin.into(),
            models: vec!["model".into()],
            plugin_id: Some("adapter".into()),
            mode: "single".into(),
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let id = provider.id;
    let mut invalid = url::Url::parse("https://example.org").unwrap();
    invalid
        .set_password(Some(&uuid::Uuid::new_v4().to_string()))
        .unwrap();
    let invalid = invalid.as_str();
    assert!(
        store
            .patch_provider(
                id,
                sepia_gateway::updates::ProviderPatch {
                    endpoint: Some(invalid),
                    ..Default::default()
                }
            )
            .await
            .is_err()
    );
    assert!(store.append_provider_endpoint(id, invalid).await.is_err());
    assert!(
        store
            .sync_provider_endpoints(id, &[plugin.into(), invalid.into()])
            .await
            .is_err()
    );
    let original = store.provider_endpoints(id).await.unwrap();
    assert_eq!(original.len(), 1);
    assert!(original[0].endpoint == plugin);

    // Seed legacy rows without passing through the current write validators.
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE providers SET endpoint = ?, mode = 'unified' WHERE id = ?")
        .bind(invalid)
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    let malformed = "https://[";
    let second = store.append_provider_endpoint(id, malformed).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let snapshots = state.snapshots.clone();
    let mut events = state.events.subscribe();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = format!("http://{address}/api/v1/providers");
    let cookie = format!("sepia_session={session}");
    let response = client
        .get(&url)
        .header("cookie", cookie.as_str())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body = response.text().await.unwrap();
    assert!(!body.contains(invalid) && !body.contains(malformed));
    let rows: Value = serde_json::from_str(&body).unwrap();
    let row = &rows[0];
    assert!(row["endpoint"] == "" && row["endpoint_requires_edit"] == true);
    let entries = &row["endpoints"];
    assert!(entries[0]["id"] == original[0].id && entries[0]["endpoint"] == plugin);
    assert!(entries[1]["id"] == second && entries[1]["endpoint"] == "");
    assert!(entries[1]["endpoint_requires_edit"] == true);
    assert!(snapshots.get().providers[0].endpoint == invalid);

    let put = |input: &Value| {
        client
            .put(format!("{url}/{id}"))
            .header("cookie", cookie.as_str())
            .json(input)
    };
    let mut input = json!({
        "name":"edited", "protocol":"openai", "models":["edited"], "secret":String::new(),
        "endpoint":row["endpoint"], "mode":"single",
    });
    // Neither the legacy plugin fallback nor an explicit blank may replace the hidden address.
    assert_eq!(put(&input).send().await.unwrap().status(), 400);
    input["endpoints"] = json!([{"id":original[0].id,"endpoint":""}]);
    assert_eq!(put(&input).send().await.unwrap().status(), 400);
    input["endpoints"] = json!([entries[1]]);
    assert_eq!(put(&input).send().await.unwrap().status(), 400);
    input["mode"] = json!("unified");
    input["endpoints"] = entries.clone();
    assert_eq!(put(&input).send().await.unwrap().status(), 400);
    input["endpoints"][1]["endpoint"] = json!(invalid);
    assert_eq!(put(&input).send().await.unwrap().status(), 400);
    let stored = store.provider(id).await.unwrap();
    assert!(stored.name == provider.name && stored.models == provider.models);
    assert!(stored.endpoint == invalid);
    assert!(store.provider_endpoints(id).await.unwrap()[1].endpoint == malformed);
    assert!(events.try_recv().is_err());

    let corrected = "https://example.org/path@part?q=@";
    input["endpoints"][1]["endpoint"] = json!(corrected);
    assert_eq!(put(&input).send().await.unwrap().status(), 200);
    assert!(store.provider(id).await.unwrap().endpoint == plugin);
    let saved = store.provider_endpoints(id).await.unwrap();
    assert!(saved[1].id == second && saved[1].endpoint == corrected);

    // Only the retained row is hidden. Neither an id nor legacy positional
    // reconciliation may clear it, even without the editor's hint.
    sqlx::query("UPDATE provider_endpoints SET endpoint = ? WHERE id = ?")
        .bind(invalid)
        .bind(saved[0].id)
        .execute(&pool)
        .await
        .unwrap();
    input["mode"] = json!("single");
    input["endpoint"] = json!("");
    for entry in [
        json!({"id":saved[0].id, "endpoint":""}),
        json!({"endpoint":"  "}),
    ] {
        input["endpoints"] = json!([entry]);
        assert_eq!(put(&input).send().await.unwrap().status(), 400);
        assert!(store.provider(id).await.unwrap().endpoint == plugin);
        let unchanged = store.provider_endpoints(id).await.unwrap();
        assert_eq!(unchanged.len(), 2);
        assert!(unchanged[0].id == saved[0].id && unchanged[0].endpoint == invalid);
    }
    // Explicitly dropping the hidden row still permits a blank plugin address.
    input["endpoints"] = json!([{"id":second, "endpoint":""}]);
    // The save must wait for a concurrent writer before reading the retained row.
    let mut writer = pool.begin().await.unwrap();
    sqlx::query("UPDATE provider_endpoints SET endpoint = ? WHERE id = ?")
        .bind(plugin)
        .bind(second)
        .execute(&mut *writer)
        .await
        .unwrap();
    let (response, ()) = tokio::join!(put(&input).send(), async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        writer.commit().await.unwrap();
    });
    assert_eq!(response.unwrap().status(), 200);
    let remaining = store.provider_endpoints(id).await.unwrap();
    assert_eq!(remaining.len(), 1);
    assert!(remaining[0].id == second && remaining[0].endpoint.is_empty());
}

#[tokio::test]
async fn provider_discovery_validates_the_selected_address_and_prefers_the_array() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("addresses.db");
    let store = Store::connect(&path).await.unwrap();
    let account = uuid::Uuid::new_v4().to_string();
    let setup = uuid::Uuid::new_v4().to_string();
    store
        .bootstrap(&account, &uuid::Uuid::new_v4().to_string(), &setup, &setup)
        .await
        .unwrap();
    let session = store.login_token(&account).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/v1/providers", listener.local_addr().unwrap());
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let cookie = format!("sepia_session={session}");
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/v1", upstream.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = requests.clone();
    let router = axum::Router::new().fallback(move |uri: axum::http::Uri| {
        counter.fetch_add(1, Ordering::SeqCst);
        async move {
            if uri.path() != "/v1/models" {
                return Err(axum::http::StatusCode::NOT_FOUND);
            }
            Ok(Json(json!({"data":[{"id":"model"}]})))
        }
    });
    tokio::spawn(axum::serve(upstream, router).into_future());

    // A nonempty, invalid legacy field is ignored when the array is present.
    let mut invalid = url::Url::parse(&endpoint).unwrap();
    invalid.set_path("/ignored");
    invalid
        .set_username(&uuid::Uuid::new_v4().to_string())
        .unwrap();
    let value = uuid::Uuid::new_v4().to_string();
    let mut input = json!({
        "name":"addresses", "protocol":"openai", "endpoint":invalid.as_str(),
        "models":[], "secret":String::new(), "endpoints":[{"endpoint":endpoint, "secrets":[value]}],
    });
    let created = client
        .post(&url)
        .header("cookie", &cookie)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let id = created.json::<Value>().await.unwrap()["id"]
        .as_i64()
        .unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(store.provider(id).await.unwrap().endpoint == endpoint);
    let address = store.provider_endpoints(id).await.unwrap().remove(0);
    assert!(address.endpoint == endpoint);
    let key_id = store.provider_keys(id).await.unwrap()[0].id;
    let post = |action: &str| {
        client
            .post(format!("{url}/{id}/{action}"))
            .header("cookie", &cookie)
    };
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();

    // A newly entered key falls back to the primary, even with a valid child row.
    sqlx::query("UPDATE providers SET endpoint = ? WHERE id = ?")
        .bind(invalid.as_str())
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    for action in ["test", "probe"] {
        let response = post(action)
            .json(&json!({"secret":value,"endpoint":" "}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
    }
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let draft = post("test")
        .json(&json!({"secret":value,"endpoint":endpoint}))
        .send()
        .await
        .unwrap();
    assert_eq!(draft.status(), 200);
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    // PUT follows the same first-entry contract as POST.
    let replacement = format!("{endpoint}/other");
    input["models"] = json!(["model"]);
    input["endpoints"] = json!([{"id":address.id,"endpoint":replacement}]);
    let updated = client
        .put(format!("{url}/{id}"))
        .header("cookie", &cookie)
        .json(&input)
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    assert!(store.provider(id).await.unwrap().endpoint == replacement);
    assert!(store.provider_endpoints(id).await.unwrap()[0].endpoint == replacement);

    // A saved key and manual sync use its address, even with a valid primary.
    sqlx::query("UPDATE provider_endpoints SET endpoint = ? WHERE id = ?")
        .bind(invalid.as_str())
        .bind(address.id)
        .execute(&pool)
        .await
        .unwrap();
    for action in ["test", "probe"] {
        for target in [json!({}), json!({"key_id":key_id})] {
            let response = post(action).json(&target).send().await.unwrap();
            assert_eq!(response.status(), 400);
        }
    }
    let sync = post("models/sync").send().await.unwrap();
    assert_eq!(sync.status(), 502);
    let body: Value = sync.json().await.unwrap();
    assert!(body["error"]["message"] == "provider endpoint must not contain user information");
    assert_eq!(requests.load(Ordering::SeqCst), 2);
    let override_test = post("test")
        .json(&json!({"key_id":key_id,"endpoint":endpoint}))
        .send()
        .await
        .unwrap();
    assert_eq!(override_test.status(), 200);
    assert_eq!(requests.load(Ordering::SeqCst), 3);
    assert!(store.provider_endpoints(id).await.unwrap()[0].endpoint == invalid.as_str());
}

#[tokio::test]
async fn stats_retention_days_validation_and_storage() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("stats-retention.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    for invalid in [json!(-1), json!(3651), json!("7"), json!(1.5)] {
        let rejected = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&json!({"stats_retention_days": invalid}))
            .send()
            .await
            .unwrap();
        assert_eq!(rejected.status(), 400, "accepted {invalid}");
    }
    for valid in [0, 7, 3650] {
        let saved = client
            .post(url("/api/v1/settings"))
            .header("cookie", &cookie)
            .json(&json!({"stats_retention_days": valid}))
            .send()
            .await
            .unwrap();
        assert_eq!(saved.status(), 200);
        let stored = store.settings().await.unwrap();
        assert_eq!(stored["stats_retention_days"], valid);
    }
    // The two retentions are independent settings.
    let saved = client
        .post(url("/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"body_retention_days": 30, "stats_retention_days": 90}))
        .send()
        .await
        .unwrap();
    assert_eq!(saved.status(), 200);
    let stored = store.settings().await.unwrap();
    assert_eq!(stored["body_retention_days"], 30);
    assert_eq!(stored["stats_retention_days"], 90);
}

#[tokio::test]
async fn clear_requests_keep_stats_is_admin_only_and_keeps_the_statistics() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("clear-admin.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"test"}))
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
    client
        .post(url("/api/v1/users"))
        .header("cookie", &cookie)
        .json(&json!({"username":"editor","password":"password123","role":"editor"}))
        .send()
        .await
        .unwrap();
    let editor_login = client
        .post(url("/api/v1/auth/login"))
        .json(&json!({"username":"editor","password":"password123"}))
        .send()
        .await
        .unwrap();
    let editor_cookie = editor_login
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let key = store
        .create_client_key(UpsertClientKey {
            name: "clear-admin".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let old = store
        .begin_request(key.id, sepia_gateway::ProviderProtocol::OpenAI, "m")
        .await
        .unwrap();
    store
        .finish_request(&old, "success", 10, 5, 1)
        .await
        .unwrap();
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("clear-admin.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE requests SET created_at = ? WHERE id = ?")
        .bind((chrono::Utc::now() - chrono::Duration::days(2)).to_rfc3339())
        .bind(&old)
        .execute(&pool)
        .await
        .unwrap();
    while store.maintain_usage_rollup_step().await.unwrap() {}

    // A non-administrator cannot start either clear mode.
    let denied = client
        .delete(url("/api/v1/requests?keep_stats=1"))
        .header("cookie", &editor_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);
    let denied = client
        .delete(url("/api/v1/requests"))
        .header("cookie", &editor_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 403);

    let started = client
        .delete(url("/api/v1/requests?keep_stats=1"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(started.status(), 202);
    let started: Value = started.json().await.unwrap();
    assert_eq!(started["keep_stats"], true, "{started}");
    let job = loop {
        let job: Value = client
            .get(url("/api/v1/requests/clear"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if job["phase"] == "done" {
            break job;
        }
        assert_eq!(job["phase"], "deleting", "{job}");
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    assert_eq!(job["keep_stats"], true);
    assert_eq!(job["deleted_rows"].as_u64().unwrap(), 1);
    assert!(store.requests().await.unwrap().is_empty());
    let analytics = store.analytics_for("all", None, None, None).await.unwrap();
    assert_eq!(analytics["requests"], 1, "{analytics}");
    assert_eq!(analytics["coverage"]["has_usage"], true);
    assert!(
        analytics["coverage"]["details_pruned_through"]
            .as_str()
            .is_some()
    );
}
