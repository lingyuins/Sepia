use axum::{Router, http::StatusCode, response::IntoResponse, routing::post};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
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

/// The upstream answer carrying `tag`: one completion, or the same text as
/// SSE chunks when the gateway asked for a stream.
fn tagged_answer(tag: &'static str, stream: bool) -> axum::response::Response {
    let frame = |delta: Value, finish: Value| json!({"id":"chatcmpl-1","object":"chat.completion.chunk","model":"upstream-model","choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    if !stream {
        return axum::Json(json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "model": "upstream-model",
            "choices": [{"index":0,"message":{"role":"assistant","content":tag},"finish_reason":"stop"}],
            "usage": {"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
        }))
        .into_response();
    }
    let chunk = |value: Value| format!("data: {value}\n\n");
    let body = [
        chunk(frame(
            json!({"role":"assistant","content":tag}),
            Value::Null,
        )),
        chunk(frame(json!({}), json!("stop"))),
        "data: [DONE]\n\n".to_owned(),
    ]
    .concat();
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

/// Upstream that answers with its own tag and records every hit.
async fn tagged_upstream(tag: &'static str, hits: Arc<Mutex<Vec<&'static str>>>) -> SocketAddr {
    serve(
        Router::new().fallback(post(move |axum::Json(body): axum::Json<Value>| {
            let hits = hits.clone();
            async move {
                hits.lock().unwrap().push(tag);
                tagged_answer(tag, body["stream"] == true)
            }
        })),
    )
    .await
}

async fn provider(store: &Store, name: &str, address: SocketAddr) -> i64 {
    store
        .create_provider(
            NewProvider {
                name: name.into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{address}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "upstream-secret",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap()
        .id
}

async fn chat(address: SocketAddr, key: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","messages":[{"role":"user","content":"Hello"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.json::<Value>().await.unwrap()["choices"][0]["message"]["content"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn round_robin_cycles_candidates_in_order() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let first = tagged_upstream("first", hits.clone()).await;
    let second = tagged_upstream("second", hits.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("rr.db"))
        .await
        .unwrap();
    let a = provider(&store, "alpha", first).await;
    let b = provider(&store, "beta", second).await;
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: a,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(a, "upstream-model".into()), (b, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .set_route_strategy(route.id, "round-robin", &[])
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
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    for expected in ["first", "second", "first", "second"] {
        assert_eq!(chat(address, &key).await, expected);
    }
    assert_eq!(
        *hits.lock().unwrap(),
        ["first", "second", "first", "second"]
    );
}

#[tokio::test]
async fn cost_optimized_prefers_cheapest_priced_candidate() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let expensive = tagged_upstream("expensive", hits.clone()).await;
    let cheap = tagged_upstream("cheap", hits.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("cost.db"))
        .await
        .unwrap();
    let a = provider(&store, "expensive", expensive).await;
    let b = provider(&store, "cheap", cheap).await;
    store
        .set_model_price(a, "upstream-model", 30_000_000, 60_000_000, 0, 0)
        .await
        .unwrap();
    store
        .set_model_price(b, "upstream-model", 200_000, 600_000, 0, 0)
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: a,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(a, "upstream-model".into()), (b, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .set_route_strategy(route.id, "cost-optimized", &[])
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
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    assert_eq!(chat(address, &key).await, "cheap");
    assert_eq!(*hits.lock().unwrap(), ["cheap"]);
}

#[tokio::test]
async fn priority_keeps_saved_candidate_order() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let first = tagged_upstream("first", hits.clone()).await;
    let second = tagged_upstream("second", hits.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("priority.db"))
        .await
        .unwrap();
    let a = provider(&store, "alpha", first).await;
    let b = provider(&store, "beta", second).await;
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: a,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(a, "upstream-model".into()), (b, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    // Even with lopsided weights, priority ignores them.
    store
        .set_route_strategy(route.id, "priority", &[1, 100])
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
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    for _ in 0..3 {
        assert_eq!(chat(address, &key).await, "first");
    }
}

#[tokio::test]
async fn strategy_and_weights_round_trip_through_management_api() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("api.db"))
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
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let bootstrap = client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    let login = client
        .post(url("/api/v1/auth/login"))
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
    let upstream = tagged_upstream("one", Arc::new(Mutex::new(Vec::new()))).await;
    let provider: Value = client
        .post(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({"name":"alpha","protocol":"openai","endpoint":format!("http://{upstream}"),"models":["m-one","m-two"],"secret":"s","secrets":["s"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let provider_id = provider["id"].as_i64().unwrap();
    let candidates = json!([[provider_id, "m-one"], [provider_id, "m-two"]]);

    // Unknown strategy is rejected.
    let invalid = client
        .post(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .json(&json!({"slug":"bad","name":"bad","description":"","patterns":["bad"],"candidates":candidates,"strategy":"nope"}))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    // Weight count must match candidates.
    let mismatched = client
        .post(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .json(&json!({"slug":"bad","name":"bad","description":"","patterns":["bad"],"candidates":candidates,"strategy":"weighted","weights":[1]}))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatched.status(), 400);

    let created = client
        .post(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .json(&json!({"slug":"chat","name":"chat","description":"","patterns":["chat"],"candidates":candidates,"strategy":"weighted","weights":[7,2]}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let routes: Value = client
        .get(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let route = &routes.as_array().unwrap()[0];
    assert_eq!(route["strategy"], "weighted");
    assert_eq!(route["weights"], json!([7, 2]));
    let route_id = route["id"].as_i64().unwrap();

    // Catalog channels expose the owning route's strategy.
    let catalog: Value = client
        .get(url("/api/v1/models/catalog"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let model = catalog["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["model"] == "m-one")
        .unwrap();
    assert_eq!(model["channels"][0]["routes"][0]["strategy"], "weighted");

    // Update persists a different strategy and clamps weights.
    let updated = client
        .put(url(&format!("/api/v1/routes/{route_id}")))
        .header("cookie", &cookie)
        .json(&json!({"slug":"chat","name":"chat","description":"","patterns":["chat"],"candidates":candidates,"enabled":true,"strategy":"least-used","weights":[0,500]}))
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
    let route = &routes.as_array().unwrap()[0];
    assert_eq!(route["strategy"], "least-used");
    assert_eq!(route["weights"], json!([1, 100]));

    // A partial update without strategy/weights keeps the stored values;
    // reordered candidates keep their weights by identity, new ones get 1.
    let partial = client
        .put(url(&format!("/api/v1/routes/{route_id}")))
        .header("cookie", &cookie)
        .json(&json!({"slug":"chat","name":"chat renamed","description":"","patterns":["chat"],"candidates":json!([[provider_id,"m-two"],[provider_id,"m-one"]]),"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(partial.status(), 200);
    let routes: Value = client
        .get(url("/api/v1/routes"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let route = &routes.as_array().unwrap()[0];
    assert_eq!(route["strategy"], "least-used");
    assert_eq!(route["weights"], json!([100, 1]));
}

/// Upstream that answers with its own tag, or 500 while `failing` is set.
async fn flaky_upstream(
    tag: &'static str,
    hits: Arc<Mutex<Vec<&'static str>>>,
    failing: Arc<AtomicBool>,
) -> SocketAddr {
    serve(
        Router::new().fallback(post(move |axum::Json(body): axum::Json<Value>| {
            let hits = hits.clone();
            let failing = failing.clone();
            async move {
                hits.lock().unwrap().push(tag);
                if failing.load(Ordering::Relaxed) {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "overloaded").into_response();
                }
                tagged_answer(tag, body["stream"] == true)
            }
        })),
    )
    .await
}

async fn chat_history(
    address: SocketAddr,
    key: &str,
    first: &str,
    turns: usize,
    stream: bool,
) -> String {
    let mut messages = vec![json!({"role":"user","content":first})];
    for _ in 0..turns {
        messages.push(json!({"role":"assistant","content":"earlier answer"}));
        messages.push(json!({"role":"user","content":"continue"}));
    }
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"chat","stream":stream,"messages":messages}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.text().await.unwrap()
}

/// The default strategy keeps each conversation on the candidate that served
/// it: a failed candidate fails over, the conversation then sticks to the
/// candidate that took over, and a new conversation starts from the saved
/// order again — for JSON and streaming requests alike.
#[tokio::test]
async fn conversation_sticky_keeps_the_serving_candidate_per_conversation() {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let failing = Arc::new(AtomicBool::new(true));
    let first = flaky_upstream("first", hits.clone(), failing.clone()).await;
    let second = tagged_upstream("second", hits.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("conversation.db"))
        .await
        .unwrap();
    let a = provider(&store, "alpha", first).await;
    let b = provider(&store, "beta", second).await;
    // No strategy given: the route starts on the default.
    let route = store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: a,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(a, "upstream-model".into()), (b, "upstream-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    assert_eq!(route.strategy, "conversation-sticky");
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
    let other_key = store
        .create_client_key(UpsertClientKey {
            name: "other".into(),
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
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;

    // First turn: alpha fails, beta takes over.
    assert!(
        chat_history(address, &key, "topic one", 0, false)
            .await
            .contains("second")
    );
    // Later turns of the same conversation go straight to beta.
    assert!(
        chat_history(address, &key, "topic one", 1, false)
            .await
            .contains("second")
    );
    // Alpha recovered, but this conversation stays on beta.
    failing.store(false, Ordering::Relaxed);
    let body = chat_history(address, &key, "topic one", 2, false).await;
    assert!(
        body.contains("second"),
        "expected beta, got {body}; hits {:?}",
        *hits.lock().unwrap()
    );
    // A new conversation starts again from the saved order.
    assert!(
        chat_history(address, &key, "topic two", 0, false)
            .await
            .contains("first")
    );
    // Another client key's conversation with the same first message is a
    // different conversation and also starts from the saved order.
    assert!(
        chat_history(address, &other_key, "topic one", 0, false)
            .await
            .contains("first")
    );
    // The failing candidate is tried on both of its endpoints before beta.
    assert_eq!(
        *hits.lock().unwrap(),
        [
            "first", "first", "second", "second", "second", "first", "first"
        ]
    );

    // Streams keep the same memory: a failing first candidate fails over,
    // then the conversation's next stream starts on the candidate that served.
    hits.lock().unwrap().clear();
    failing.store(true, Ordering::Relaxed);
    assert!(
        chat_history(address, &key, "stream topic", 0, true)
            .await
            .contains("second")
    );
    failing.store(false, Ordering::Relaxed);
    assert!(
        chat_history(address, &key, "stream topic", 1, true)
            .await
            .contains("second")
    );
    assert!(
        chat_history(address, &key, "stream topic", 2, false)
            .await
            .contains("second")
    );
    assert_eq!(
        *hits.lock().unwrap(),
        ["first", "first", "second", "second", "second"]
    );
}
