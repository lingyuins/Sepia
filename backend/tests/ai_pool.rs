use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, ProviderProtocol, Store,
    server::{AppState, app},
    store::ProviderEndpointSave,
    updates::ProviderUpdate,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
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

/// One chat call recorded by the mock AI service.
#[derive(Clone, Debug)]
struct ChatHit {
    #[allow(dead_code)] // recorded for failure diagnostics
    model: String,
    #[allow(dead_code)]
    content: String,
}

#[derive(Clone)]
struct MockAi {
    hits: Arc<Mutex<Vec<ChatHit>>>,
    /// Per-model delay before answering.
    delay_ms: u64,
    /// Models that always fail with HTTP 500.
    broken: Vec<String>,
    /// Echo the slug-shaped slug as every other route's name and omit the
    /// name on the rest, so tests can exercise readable-name derivation.
    spoof_names: bool,
    /// Propose the line's family= value as the slug and omit the name, so
    /// tests can exercise server-side family merging across batches.
    family_slugs: bool,
    /// Propose one shared slug for every catalog line, so unrelated families
    /// collide on the slug and the server must disambiguate instead of
    /// dropping the second route.
    single_slug: bool,
}

async fn ai_upstream(delay_ms: u64, broken: Vec<String>) -> (SocketAddr, Arc<Mutex<Vec<ChatHit>>>) {
    ai_upstream_with(delay_ms, broken, false).await
}

async fn ai_upstream_with(
    delay_ms: u64,
    broken: Vec<String>,
    spoof_names: bool,
) -> (SocketAddr, Arc<Mutex<Vec<ChatHit>>>) {
    ai_upstream_flags(delay_ms, broken, spoof_names, false, false).await
}

/// Planner that proposes each line's family as the slug and omits the name, so
/// tests exercise server-side family merging instead of the planner's grouping.
async fn ai_upstream_family() -> (SocketAddr, Arc<Mutex<Vec<ChatHit>>>) {
    ai_upstream_flags(0, vec![], false, true, false).await
}

/// Planner that proposes one shared slug ("shared") for every catalog line, so
/// unrelated families collide and the server has to disambiguate.
async fn ai_upstream_single_slug() -> (SocketAddr, Arc<Mutex<Vec<ChatHit>>>) {
    ai_upstream_flags(0, vec![], false, false, true).await
}

async fn ai_upstream_flags(
    delay_ms: u64,
    broken: Vec<String>,
    spoof_names: bool,
    family_slugs: bool,
    single_slug: bool,
) -> (SocketAddr, Arc<Mutex<Vec<ChatHit>>>) {
    let mock = MockAi {
        hits: Arc::new(Mutex::new(Vec::new())),
        delay_ms,
        broken,
        spoof_names,
        family_slugs,
        single_slug,
    };
    let handler = any(
        move |State(mock): State<MockAi>, request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            if path.ends_with("/models") {
                return axum::Json(json!({"data":[{"id":"planner-x"},{"id":"planner-y"}]}))
                    .into_response();
            }
            let model = value
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let content = value
                .pointer("/messages/1/content")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            mock.hits.lock().unwrap().push(ChatHit {
                model: model.clone(),
                content: content.clone(),
            });
            if mock.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(mock.delay_ms)).await;
            }
            if mock.broken.contains(&model) {
                return (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(json!({"error":{"message":"planner offline"}})),
                )
                    .into_response();
            }
            let hallucinate = content.contains("m-hallucinated");
            // Propose one route per catalog line, echoing the pairs verbatim so
            // tests can assert which batch this service processed.
            let routes: Vec<Value> = content
                .lines()
                .filter(|line| line.starts_with("provider_id="))
                .enumerate()
                .map(|(index, line)| {
                    let mut parts = line.split_whitespace();
                    let provider_id: i64 = parts
                        .next()
                        .unwrap()
                        .trim_start_matches("provider_id=")
                        .parse()
                        .unwrap();
                    let model = parts
                        .nth(1)
                        .unwrap()
                        .trim_start_matches("model=")
                        .to_string();
                    let mut candidates = vec![json!({"provider_id": provider_id, "model": model})];
                    if hallucinate {
                        // Planner invents pairs alongside the real one.
                        candidates.push(json!({"provider_id":999,"model":"ghost-model"}));
                        candidates
                            .push(json!({"provider_id":provider_id,"model":"not-in-catalog"}));
                    }
                    let family = line
                        .split_whitespace()
                        .find_map(|token| token.strip_prefix("family="))
                        .unwrap_or(&model)
                        .to_string();
                    let (slug, name) = if mock.single_slug {
                        // One slug for every line: only the server can keep
                        // both families routable, via a numeric suffix.
                        ("shared".to_string(), Value::Null)
                    } else if mock.family_slugs {
                        // Every line of a family proposes the family as its
                        // slug: the server merge, not the planner, must union
                        // them across batches.
                        (family, Value::Null)
                    } else if mock.spoof_names && index % 2 == 1 {
                        // Suffer the missing-name fallback on every second route.
                        (model.clone(), Value::Null)
                    } else {
                        (model.clone(), Value::String(model.clone()))
                    };
                    json!({
                        "slug": slug,
                        "name": name,
                        "description": "generated",
                        "patterns": [model],
                        "candidates": candidates
                    })
                })
                .collect();
            axum::Json(json!({"choices":[{"index":0,"message":{"role":"assistant","content":format!("Here you go:\n```json\n{}\n```", json!({"routes": routes}))}}]})).into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(mock.clone())).await;
    (address, mock.hits)
}

/// Recording OpenAI-compatible upstream for address/key pairing tests. It
/// records each request path and Authorization header, answers catalog
/// detection, and echoes a planner route for generation.
type AuthHit = (String, String);

async fn ai_upstream_recording() -> (SocketAddr, Arc<Mutex<Vec<AuthHit>>>) {
    let hits = Arc::new(Mutex::new(Vec::new()));
    let handler = any(
        |State(hits): State<Arc<Mutex<Vec<AuthHit>>>>, request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let authorization = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            hits.lock().unwrap().push((path.clone(), authorization));
            if path.ends_with("/models") {
                return axum::Json(json!({"data":[{"id":"planner-x"}]})).into_response();
            }
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            let content = value
                .pointer("/messages/1/content")
                .and_then(Value::as_str)
                .unwrap_or("");
            let routes: Vec<Value> = content
                .lines()
                .filter(|line| line.starts_with("provider_id="))
                .map(|line| {
                    let mut parts = line.split_whitespace();
                    let provider_id: i64 = parts
                        .next()
                        .unwrap()
                        .trim_start_matches("provider_id=")
                        .parse()
                        .unwrap();
                    let model = parts
                        .find_map(|token| token.strip_prefix("model="))
                        .unwrap()
                        .to_string();
                    json!({
                        "slug": model,
                        "name": model,
                        "patterns": [model],
                        "candidates": [{"provider_id": provider_id, "model": model}]
                    })
                })
                .collect();
            axum::Json(json!({
                "choices": [{
                    "index": 0,
                    "message": {
                        "role": "assistant",
                        "content": json!({"routes": routes}).to_string()
                    }
                }]
            }))
            .into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    (address, hits)
}

// Keep the TempDir alive in the caller (Linux CI deletes SQLite files on drop).
async fn gateway(models: &[String]) -> (SocketAddr, AppState, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ai.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:1".into(),
                models: models.to_vec(),
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "relay-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let _ = provider;
    let state = AppState::for_testing(store).await;
    let address = serve(app(state.clone())).await;
    (address, state, directory)
}

/// Gateway with several named providers, each owning its own model list.
async fn gateway_with(providers: &[(&str, &[&str])]) -> (SocketAddr, AppState, tempfile::TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ai_multi.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    for (name, models) in providers {
        store
            .create_provider(
                NewProvider {
                    name: (*name).into(),
                    protocol: ProviderProtocol::OpenAI,
                    endpoint: "http://127.0.0.1:1".into(),
                    models: models.iter().map(|model| (*model).to_string()).collect(),
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                "relay-key",
                &[],
                &keys,
            )
            .await
            .unwrap();
    }
    let state = AppState::for_testing(store).await;
    let address = serve(app(state.clone())).await;
    (address, state, directory)
}

async fn login(client: &reqwest::Client, base: &str, username: &str, password: &str) -> String {
    let response = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username":username,"password":password}))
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

async fn admin(base: &str, state: &AppState) -> (reqwest::Client, String) {
    let client = reqwest::Client::new();
    client
        .post(format!("{base}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":state.bootstrap_token}))
        .send()
        .await
        .unwrap();
    let cookie = login(&client, base, "admin", "correct horse").await;
    (client, cookie)
}

fn service_body(endpoint: &str, model: &str, concurrency: i64) -> Value {
    json!({
        "name": format!("planner-{model}"),
        "endpoint": endpoint,
        "secret": "pool-key",
        "model": model,
        "models": ["planner-x", "planner-y"],
        "timeout_seconds": 10,
        "concurrency": concurrency,
        "enabled": true
    })
}

async fn enable_pool(client: &reqwest::Client, base: &str, cookie: &str) {
    let response = client
        .post(format!("{base}/api/v1/settings"))
        .header("cookie", cookie)
        .json(&json!({"ai_pool_enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn pool_crud_never_exposes_secrets_and_keeps_key_on_blank_update() {
    let (address, state, _directory) = gateway(&["m-a".into()]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    let (upstream, _hits) = ai_upstream(0, vec![]).await;

    let created = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 2))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    let created: Value = created.json().await.unwrap();
    let id = created["id"].as_i64().unwrap();
    assert!(created.get("secret").is_none());
    assert!(created.get("nonce").is_none());
    assert!(created.get("ciphertext").is_none());

    // Blank secret on update keeps the stored key: saved-key detection works.
    let updated = client
        .put(format!("{base}/api/v1/ai/pool/{id}"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"renamed","endpoint":format!("http://{upstream}"),"secret":"",
            "model":"planner-y","models":["planner-x","planner-y"],
            "timeout_seconds":30,"concurrency":4,"enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200);
    let updated: Value = updated.json().await.unwrap();
    assert_eq!(updated["name"], "renamed");
    assert_eq!(updated["timeout_seconds"], 30);
    assert_eq!(updated["concurrency"], 4);

    let detect = client
        .post(format!("{base}/api/v1/ai/pool/{id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(detect.status(), 200);
    let detect: Value = detect.json().await.unwrap();
    assert_eq!(detect["models"], json!(["planner-x", "planner-y"]));

    // Draft detection with a fresh key hits the same catalog endpoint.
    let draft = client
        .post(format!("{base}/api/v1/ai/pool/test"))
        .header("cookie", &cookie)
        .json(&json!({"endpoint":format!("http://{upstream}"),"secret":"other-key"}))
        .send()
        .await
        .unwrap();
    assert_eq!(draft.status(), 200);

    // Validation bounds.
    let invalid = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"bad","endpoint":format!("http://{upstream}"),"secret":"k",
            "model":"planner-x","timeout_seconds":0,"concurrency":99
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);

    let deleted = client
        .delete(format!("{base}/api/v1/ai/pool/{id}"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let listed: Value = client
        .get(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed["services"], json!([]));
}

#[tokio::test]
async fn generation_is_off_by_default_and_requires_a_service() {
    let (address, state, _directory) = gateway(&["m-a".into()]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;

    // Default: pool disabled → 409, never calls any AI service.
    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group models"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);

    enable_pool(&client, &base, &cookie).await;
    // Enabled but empty pool → 409.
    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group models"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
}

#[tokio::test]
async fn pool_mutations_are_admin_only_but_generation_allows_editors() {
    let (address, state, _directory) = gateway(&["m-a".into()]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    let (upstream, _hits) = ai_upstream(0, vec![]).await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 1))
        .send()
        .await
        .unwrap();
    enable_pool(&client, &base, &cookie).await;

    for (username, role) in [("edit", "editor"), ("view", "viewer")] {
        let created = client
            .post(format!("{base}/api/v1/users"))
            .header("cookie", &cookie)
            .json(&json!({"username":username,"password":"{{SECRET_9f2c11aa}}","role":role}))
            .send()
            .await
            .unwrap();
        assert_eq!(created.status(), 200);
    }
    let editor = login(&client, &base, "edit", "{{SECRET_9f2c11aa}}").await;
    let viewer = login(&client, &base, "view", "{{SECRET_9f2c11aa}}").await;

    // Pool management: admin only (valid bodies, so 403 is the role check).
    let response = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &editor)
        .json(&service_body(&format!("http://{upstream}"), "planner-y", 1))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let response = client
        .post(format!("{base}/api/v1/ai/pool/test"))
        .header("cookie", &viewer)
        .json(&json!({"endpoint":format!("http://{upstream}"),"secret":"k"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    // Generation: editor allowed, viewer read-only.
    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &editor)
        .json(&json!({"instruction":"group models"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &viewer)
        .json(&json!({"instruction":"group models"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
}

#[tokio::test]
async fn generation_dispatches_batches_dynamically_and_retries_failures() {
    let models: Vec<String> = (0..6).map(|index| format!("m-{index}")).collect();
    let (address, state, _directory) = gateway(&models).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;

    // Fast healthy service + slow broken service. Broken batches must be
    // retried on the healthy one instead of failing the whole generation.
    let (fast, fast_hits) = ai_upstream(0, vec![]).await;
    let (slow, slow_hits) = ai_upstream(400, vec!["planner-slow".into()]).await;
    for (upstream, model) in [(fast, "planner-fast"), (slow, "planner-slow")] {
        let response = client
            .post(format!("{base}/api/v1/ai/pool"))
            .header("cookie", &cookie)
            .json(&service_body(&format!("http://{upstream}"), model, 2))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"one route per model","batch_size":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["batches"], 6);
    assert_eq!(result["services"], 2);
    assert_eq!(result["errors"], json!([]));
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 6);
    for route in routes {
        assert_eq!(route["candidates"].as_array().unwrap().len(), 1);
        assert_eq!(route["candidates"][0]["provider"], "relay");
    }

    // Dynamic allocation: every batch must reach the service it was assigned
    // to (hits record the service's own model), the fast service handled
    // strictly more batches, and every model was generated exactly once. The
    // slow service's two failures were retried on the fast one, so it saw at
    // most its initial two batches.
    let fast_hits = fast_hits.lock().unwrap().clone();
    let slow_hits = slow_hits.lock().unwrap().clone();
    assert!(
        fast_hits.iter().all(|hit| hit.model == "planner-fast"),
        "fast service received another service's batches: {fast_hits:?}"
    );
    assert!(
        slow_hits.iter().all(|hit| hit.model == "planner-slow"),
        "slow service received another service's batches: {slow_hits:?}"
    );
    let fast_count = fast_hits.len();
    let slow_count = slow_hits.len();
    assert!(fast_count >= 6, "fast={fast_count}");
    assert!(slow_count <= 2, "slow={slow_count}");
    let mut generated: Vec<String> = routes
        .iter()
        .map(|route| route["slug"].as_str().unwrap().to_string())
        .collect();
    generated.sort();
    assert_eq!(generated, models);

    // Proposals can now be persisted through the normal route API.
    let first = &routes[0];
    let candidates: Vec<(i64, String)> = first["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| {
            (
                candidate["provider_id"].as_i64().unwrap(),
                candidate["model"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let created = client
        .post(format!("{base}/api/v1/routes"))
        .header("cookie", &cookie)
        .json(&json!({
            "slug": first["slug"], "name": first["name"], "description": first["description"],
            "patterns": first["patterns"], "candidates": candidates, "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);

    // Regeneration skips slugs that already exist.
    let again: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"one route per model","batch_size":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["routes"].as_array().unwrap().len(), 5);
}

#[tokio::test]
async fn generated_routes_replace_slug_shaped_and_missing_names() {
    // The planner echoes the slug as the name on every other route and omits
    // the name on the rest; sanitization must return readable display names
    // while the client-facing slug stays lowercase kebab-case.
    let models: Vec<String> = ["qwen4-max", "gpt-4o", "claude-sonnet-4", "llama-3"]
        .map(str::to_string)
        .to_vec();
    let (address, state, _directory) = gateway(&models).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, _hits) = ai_upstream_with(0, vec![], true).await;
    let response = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(
            &format!("http://{upstream}"),
            "planner-names",
            1,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"name the routes","batch_size":10}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["errors"], json!([]));
    let mut pairs: Vec<(&str, &str)> = result["routes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|route| {
            (
                route["slug"].as_str().unwrap(),
                route["name"].as_str().unwrap(),
            )
        })
        .collect();
    pairs.sort();
    assert_eq!(
        pairs,
        vec![
            ("claude-sonnet-4", "Claude Sonnet 4"),
            ("gpt-4o", "Gpt 4o"),
            ("llama-3", "Llama 3"),
            ("qwen4-max", "Qwen4 Max"),
        ]
    );
}

#[tokio::test]
async fn generation_drops_invented_candidates_and_reports_dead_services() {
    let (address, state, _directory) = gateway(&["m-a".into(), "m-hallucinated".into()]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, _hits) = ai_upstream(0, vec!["planner-x".into()]).await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-y", 1))
        .send()
        .await
        .unwrap();

    // The planner adds invented provider/model pairs next to real ones; only
    // catalog-backed candidates survive sanitization.
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    for route in routes {
        let candidates = route["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["provider_id"], 1);
        assert_eq!(candidates[0]["model"], route["slug"]);
    }

    // Now break the only service: each batch fails twice, errors are reported.
    let broken = client
        .put(format!("{base}/api/v1/ai/pool/1"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"broken","endpoint":format!("http://{upstream}"),"secret":"",
            "model":"planner-x","models":[],"timeout_seconds":10,"concurrency":1,"enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(broken.status(), 200);
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["routes"], json!([]));
    let errors = result["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 2);
    assert!(errors[0].as_str().unwrap().contains("planner offline"));
}

#[tokio::test]
async fn provider_backed_pool_service_borrows_provider_credentials() {
    let (upstream, hits) = ai_upstream(0, vec![]).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ai_provider.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["m-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "provider-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let state = AppState::for_testing(store).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    // Provider-backed service: no endpoint or secret in the body.
    let created = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"from-provider","provider_id":provider.id,"model":"planner-x",
            "models":["planner-x"],"timeout_seconds":10,"concurrency":1,"enabled":true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        created.status(),
        200,
        "{}",
        created.text().await.unwrap_or_default()
    );
    let created: Value = created.json().await.unwrap();
    let id = created["id"].as_i64().unwrap();
    assert_eq!(created["provider_id"], json!(provider.id));
    assert_eq!(created["endpoint"], format!("http://{upstream}"));
    assert!(created.get("secret").is_none());
    // Saved-service detection borrows the provider's first key.
    let detect = client
        .post(format!("{base}/api/v1/ai/pool/{id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    let alternate_upstream = serve(Router::new().fallback(any(
        |headers: axum::http::HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer alternate-key");
            axum::Json(json!({"data":[{"id":"alternate-model"}]}))
        },
    )))
    .await;
    let alternate = state
        .store
        .create_provider(
            NewProvider {
                name: "alternate".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{alternate_upstream}"),
                models: vec!["m-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "alternate-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let changed_source = client
        .post(format!("{base}/api/v1/ai/pool/{id}/test"))
        .header("cookie", &cookie)
        .json(&json!({"provider_id":alternate.id}))
        .send()
        .await
        .unwrap();
    assert_eq!(changed_source.status(), 200);
    let changed_source: Value = changed_source.json().await.unwrap();
    assert_eq!(changed_source["models"], json!(["alternate-model"]));
    assert_eq!(detect.status(), 200);
    let detect: Value = detect.json().await.unwrap();
    assert_eq!(detect["models"], json!(["planner-x", "planner-y"]));
    // Draft detection by provider id also borrows the key.
    let draft = client
        .post(format!("{base}/api/v1/ai/pool/test"))
        .header("cookie", &cookie)
        .json(&json!({"provider_id":provider.id}))
        .send()
        .await
        .unwrap();
    assert_eq!(draft.status(), 200);
    // Generation dispatches through the provider's endpoint and key.
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["routes"].as_array().unwrap().len(), 1);
    assert!(!hits.lock().unwrap().is_empty());
    // Detaching borrowed credentials requires a real replacement custom key.
    let mut custom = service_body(&format!("http://{upstream}"), "planner-x", 1);
    custom["secret"] = json!("");
    let rejected = client
        .put(format!("{base}/api/v1/ai/pool/{id}"))
        .header("cookie", &cookie)
        .json(&custom)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let persisted = state.store.ai_pool_services().await.unwrap();
    assert_eq!(persisted[0].provider_id, Some(provider.id));
    assert_eq!(
        state.store.ai_pool_secret(id, &state.keys).await.unwrap(),
        "provider-key"
    );
    custom["secret"] = json!("replacement-key");
    let replaced = client
        .put(format!("{base}/api/v1/ai/pool/{id}"))
        .header("cookie", &cookie)
        .json(&custom)
        .send()
        .await
        .unwrap();
    assert_eq!(replaced.status(), 200);
    assert_eq!(
        state.store.ai_pool_secret(id, &state.keys).await.unwrap(),
        "replacement-key"
    );
}

#[tokio::test]
async fn provider_backed_service_pairs_first_address_with_its_own_key() {
    let (first_upstream, first_hits) = ai_upstream_recording().await;
    let (second_upstream, second_hits) = ai_upstream_recording().await;
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("ai_pair.db");
    let store = Store::connect(&db_path).await.unwrap();
    let keys = KeyStore::testing();
    let first_endpoint = format!("http://{first_upstream}");
    let second_endpoint = format!("http://{second_upstream}");
    let provider = store
        .create_provider(
            NewProvider {
                name: "unified-relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: first_endpoint.clone(),
                models: vec!["m-a".into()],
                plugin_id: None,
                mode: "unified".into(),
                rewrite: Default::default(),
            },
            "key-a-old",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let first_id = store.provider_endpoints(provider.id).await.unwrap()[0].id;
    let second_id = store
        .append_provider_endpoint(provider.id, &second_endpoint)
        .await
        .unwrap();
    let second_key = store
        .add_provider_key(provider.id, "key-b", None, Some(second_id), &keys)
        .await
        .unwrap();
    let old_first_key = store
        .provider_keys(provider.id)
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.endpoint_id == Some(first_id))
        .unwrap()
        .id;
    assert!(
        store
            .delete_provider_key(provider.id, old_first_key)
            .await
            .unwrap()
    );
    let first_key = store
        .add_provider_key(provider.id, "key-a-new", None, Some(first_id), &keys)
        .await
        .unwrap();
    assert!(
        first_key > second_key,
        "rotating the first address must leave the second address key id lower"
    );

    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let created = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"from-provider","provider_id":provider.id,"model":"planner-x",
            "models":["planner-x"],"timeout_seconds":10,"concurrency":1,"enabled":true
        }))
        .send()
        .await
        .unwrap();
    let status = created.status();
    let body = created.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    let created: Value = serde_json::from_str(&body).unwrap();
    let service_id = created["id"].as_i64().unwrap();
    assert_eq!(created["endpoint"], json!(first_endpoint));

    let detect = client
        .post(format!("{base}/api/v1/ai/pool/{service_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(detect.status(), 200);
    let detect: Value = detect.json().await.unwrap();
    assert_eq!(detect["models"], json!(["planner-x"]));
    assert_eq!(
        *first_hits.lock().unwrap(),
        vec![("/v1/models".to_string(), "Bearer key-a-new".to_string())],
        "detection must send the first address its own rotated key"
    );
    assert!(second_hits.lock().unwrap().is_empty());

    first_hits.lock().unwrap().clear();
    let draft = client
        .post(format!("{base}/api/v1/ai/pool/test"))
        .header("cookie", &cookie)
        .json(&json!({"provider_id":provider.id}))
        .send()
        .await
        .unwrap();
    assert_eq!(draft.status(), 200);
    assert_eq!(
        *first_hits.lock().unwrap(),
        vec![("/v1/models".to_string(), "Bearer key-a-new".to_string())]
    );
    assert!(second_hits.lock().unwrap().is_empty());

    first_hits.lock().unwrap().clear();
    let generated = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(generated.status(), 200);
    assert_eq!(
        *first_hits.lock().unwrap(),
        vec![(
            "/v1/chat/completions".to_string(),
            "Bearer key-a-new".to_string()
        )],
        "generation must send the first address its own rotated key"
    );
    assert!(second_hits.lock().unwrap().is_empty());

    // Reorder B before A while keeping each address's bound key identity.
    let indexed_endpoints = [
        ProviderEndpointSave {
            id: Some(Some(second_id)),
            endpoint: second_endpoint.clone(),
            keys: vec![],
        },
        ProviderEndpointSave {
            id: Some(Some(first_id)),
            endpoint: first_endpoint.clone(),
            keys: vec![],
        },
    ];
    store
        .save_provider_configuration(
            ProviderUpdate {
                id: provider.id,
                name: &provider.name,
                protocol: provider.protocol,
                endpoint: &second_endpoint,
                models: &provider.models,
                group: &provider.group_id,
                enabled: true,
                plugin_id: provider.plugin_id.as_deref(),
                mode: "unified",
                proxy_pool_id: provider.proxy_pool_id,
                rewrite: &provider.rewrite,
            },
            Some(&indexed_endpoints),
            &[],
            &[],
            &[],
            &[],
            &keys,
        )
        .await
        .unwrap();
    let reordered = store.provider_endpoints(provider.id).await.unwrap();
    assert_eq!(reordered[0].id, second_id);
    assert_eq!(reordered[1].id, first_id);

    // Rotate the new first address's key after the reorder: the other
    // address still owns the smaller key id.
    let second_key_now = store
        .provider_keys(provider.id)
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.endpoint_id == Some(second_id))
        .unwrap()
        .id;
    assert!(
        store
            .delete_provider_key(provider.id, second_key_now)
            .await
            .unwrap()
    );
    let rotated_second_key = store
        .add_provider_key(provider.id, "key-b-new", None, Some(second_id), &keys)
        .await
        .unwrap();
    assert!(rotated_second_key > first_key);
    assert_eq!(
        state
            .store
            .ai_pool_secret(service_id, &state.keys)
            .await
            .unwrap(),
        "key-b-new"
    );
    let service = state
        .store
        .ai_pool_services()
        .await
        .unwrap()
        .into_iter()
        .find(|service| service.id == service_id)
        .unwrap();
    assert_eq!(
        state.store.ai_pool_endpoint(&service).await.unwrap(),
        second_endpoint
    );

    let updated = client
        .put(format!("{base}/api/v1/ai/pool/{service_id}"))
        .header("cookie", &cookie)
        .json(&json!({
            "name":"from-provider","provider_id":provider.id,"model":"planner-x",
            "models":["planner-x"],"timeout_seconds":10,"concurrency":1,"enabled":true
        }))
        .send()
        .await
        .unwrap();
    let status = updated.status();
    let body = updated.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    let updated: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(updated["endpoint"], json!(second_endpoint));

    first_hits.lock().unwrap().clear();
    second_hits.lock().unwrap().clear();
    let detect = client
        .post(format!("{base}/api/v1/ai/pool/{service_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(detect.status(), 200);
    assert_eq!(
        *second_hits.lock().unwrap(),
        vec![("/v1/models".to_string(), "Bearer key-b-new".to_string())],
        "detection must follow the reordered first address and its rotated key"
    );
    assert!(first_hits.lock().unwrap().is_empty());

    second_hits.lock().unwrap().clear();
    let generated = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(generated.status(), 200);
    assert_eq!(
        *second_hits.lock().unwrap(),
        vec![(
            "/v1/chat/completions".to_string(),
            "Bearer key-b-new".to_string()
        )],
        "generation must follow the reordered first address and its rotated key"
    );
    assert!(first_hits.lock().unwrap().is_empty());

    // Legacy keys without an endpoint binding still belong to the first
    // address even when another address owns the smaller key id.
    let db = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE provider_keys SET endpoint_id = NULL WHERE id = ?")
        .bind(rotated_second_key)
        .execute(&db)
        .await
        .unwrap();
    db.close().await;

    first_hits.lock().unwrap().clear();
    second_hits.lock().unwrap().clear();
    let detect = client
        .post(format!("{base}/api/v1/ai/pool/{service_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(detect.status(), 200);
    assert_eq!(
        *second_hits.lock().unwrap(),
        vec![("/v1/models".to_string(), "Bearer key-b-new".to_string())],
        "a historical NULL binding must still select the first address's key"
    );
    assert!(first_hits.lock().unwrap().is_empty());

    second_hits.lock().unwrap().clear();
    let generated = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(generated.status(), 200);
    assert_eq!(
        *second_hits.lock().unwrap(),
        vec![(
            "/v1/chat/completions".to_string(),
            "Bearer key-b-new".to_string()
        )]
    );
    assert!(first_hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn provider_backed_service_requires_key_on_first_address() {
    let (first_upstream, first_hits) = ai_upstream_recording().await;
    let (second_upstream, second_hits) = ai_upstream_recording().await;
    let directory = tempfile::tempdir().unwrap();
    let db_path = directory.path().join("ai_first_key.db");
    let store = Store::connect(&db_path).await.unwrap();
    let keys = KeyStore::testing();
    let first_endpoint = format!("http://{first_upstream}");
    let second_endpoint = format!("http://{second_upstream}");
    let provider = store
        .create_provider(
            NewProvider {
                name: "unified-relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: first_endpoint.clone(),
                models: vec!["m-a".into()],
                plugin_id: None,
                mode: "unified".into(),
                rewrite: Default::default(),
            },
            "first-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let first_id = store.provider_endpoints(provider.id).await.unwrap()[0].id;
    let second_id = store
        .append_provider_endpoint(provider.id, &second_endpoint)
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "second-key", None, Some(second_id), &keys)
        .await
        .unwrap();
    let first_key = store
        .provider_keys(provider.id)
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.endpoint_id == Some(first_id))
        .unwrap()
        .id;

    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let service_input = json!({
        "name":"borrowed","provider_id":provider.id,"model":"planner-x",
        "models":["planner-x"],"timeout_seconds":10,"concurrency":1,"enabled":true
    });
    let created = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_input)
        .send()
        .await
        .unwrap();
    let status = created.status();
    let body = created.text().await.unwrap();
    assert_eq!(status, 200, "{body}");
    let created: Value = serde_json::from_str(&body).unwrap();
    let service_id = created["id"].as_i64().unwrap();

    let db = sqlx::SqlitePool::connect(&format!("sqlite://{}", db_path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE provider_keys SET disabled = 1 WHERE id = ?")
        .bind(first_key)
        .execute(&db)
        .await
        .unwrap();
    db.close().await;

    let mut create_rejected = service_input.clone();
    create_rejected["name"] = json!("another-borrowed");
    let rejected = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&create_rejected)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let body: Value = rejected.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("first address"),
        "{body}"
    );

    let mut update = service_input.clone();
    update["name"] = json!("renamed");
    let rejected = client
        .put(format!("{base}/api/v1/ai/pool/{service_id}"))
        .header("cookie", &cookie)
        .json(&update)
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    let body: Value = rejected.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("first address"),
        "{body}"
    );
    let persisted = state.store.ai_pool_services().await.unwrap();
    assert_eq!(persisted[0].name, "borrowed");
    assert_eq!(persisted[0].provider_id, Some(provider.id));

    let detect = client
        .post(format!("{base}/api/v1/ai/pool/{service_id}/test"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(detect.status(), 400);
    let body: Value = detect.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("first address"),
        "{body}"
    );

    let draft = client
        .post(format!("{base}/api/v1/ai/pool/test"))
        .header("cookie", &cookie)
        .json(&json!({"provider_id":provider.id}))
        .send()
        .await
        .unwrap();
    assert_eq!(draft.status(), 400);
    let body: Value = draft.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("first address"),
        "{body}"
    );

    let generated = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(generated.status(), 409);
    let body: Value = generated.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("first address"),
        "{body}"
    );
    assert_eq!(body["skipped"][0]["name"], json!("borrowed"));
    assert!(
        body["skipped"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("first address"),
        "{body}"
    );
    assert!(
        first_hits.lock().unwrap().is_empty(),
        "first address must not receive the second address's key"
    );
    assert!(second_hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn family_hints_merge_variant_models_into_one_route() {
    let (address, state, _directory) =
        gateway_with(&[("alpha", &["kimi-3.1-pro"]), ("beta", &["kimi-k3.1-pro"])]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, _hits) = ai_upstream_family().await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 1))
        .send()
        .await
        .unwrap();

    // Hints map both variants onto one family; the planner emits one proposal
    // per catalog line (same slug twice), so only the server merge can unite
    // them. Packing keeps a family atomic, hence one oversize batch here.
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({
            "instruction":"group",
            "batch_size":1,
            "families":[
                {"provider_id":1,"model":"kimi-3.1-pro","family":"kimi-k3.1-pro"},
                {"provider_id":2,"model":"kimi-k3.1-pro","family":"kimi-k3.1-pro"}
            ]
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["errors"], json!([]));
    assert_eq!(result["batches"], 1);
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 1);
    let route = &routes[0];
    // Slug and name come from the first batch (lowest model id sorts first).
    assert_eq!(route["slug"], "kimi-k3-1-pro");
    assert_eq!(route["name"], "Kimi K3 1 Pro");
    let candidates: Vec<(i64, &str, &str)> = route["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| {
            (
                candidate["provider_id"].as_i64().unwrap(),
                candidate["provider"].as_str().unwrap(),
                candidate["model"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        candidates,
        vec![(1, "alpha", "kimi-3.1-pro"), (2, "beta", "kimi-k3.1-pro"),]
    );
    assert_eq!(route["patterns"], json!(["kimi-3.1-pro", "kimi-k3.1-pro"]));
}

#[tokio::test]
async fn families_fall_back_to_base_model_without_hints() {
    let (address, state, _directory) = gateway_with(&[
        ("alpha", &["auto/kimi-k3.1-pro"]),
        ("beta", &["moonshotai/kimi-k3.1-pro"]),
    ])
    .await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, _hits) = ai_upstream_family().await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 1))
        .send()
        .await
        .unwrap();

    // No hints: metadata::base_model strips the vendor prefixes, so both
    // variants still share one family and merge into one route.
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["batches"], 1);
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["slug"], "kimi-k3-1-pro");
    let candidates: Vec<(i64, &str)> = routes[0]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| {
            (
                candidate["provider_id"].as_i64().unwrap(),
                candidate["model"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        candidates,
        vec![(1, "auto/kimi-k3.1-pro"), (2, "moonshotai/kimi-k3.1-pro"),]
    );
}

#[tokio::test]
async fn same_slug_proposals_union_candidates() {
    let (address, state, _directory) =
        gateway_with(&[("alpha", &["kimi-k3.1-pro"]), ("beta", &["kimi-k3.1-pro"])]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, _hits) = ai_upstream(0, vec![]).await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 1))
        .send()
        .await
        .unwrap();

    // The planner proposes one route per catalog line with the same slug; the
    // old sanitizer silently dropped the second. It must now union candidates.
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["batches"], 1);
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0]["slug"], "kimi-k3-1-pro");
    let candidates: Vec<(i64, &str)> = routes[0]["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .map(|candidate| {
            (
                candidate["provider_id"].as_i64().unwrap(),
                candidate["model"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(candidates, vec![(1, "kimi-k3.1-pro"), (2, "kimi-k3.1-pro")]);
    assert_eq!(routes[0]["patterns"], json!(["kimi-k3.1-pro"]));
}

#[tokio::test]
async fn unrelated_families_sharing_a_slug_are_disambiguated() {
    let (address, state, _directory) =
        gateway_with(&[("alpha", &["m-alpha"]), ("beta", &["m-beta"])]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, _hits) = ai_upstream_single_slug().await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 1))
        .send()
        .await
        .unwrap();

    // Both lines are proposed as "shared" but belong to different families, so
    // the old sanitizer dropped the second route and its candidates entirely.
    let result: Value = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":10}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(result["errors"], json!([]));
    assert_eq!(result["batches"], 1);
    let routes = result["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    // Determinism comes from the catalog sort (family, then model): the first
    // family keeps the proposed slug, the second gains the numeric suffix.
    let rows: Vec<(String, String, String)> = routes
        .iter()
        .map(|route| {
            (
                route["slug"].as_str().unwrap().to_string(),
                route["name"].as_str().unwrap().to_string(),
                route["candidates"][0]["model"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            )
        })
        .collect();
    assert_eq!(
        rows[0],
        (
            String::from("shared"),
            String::from("Shared"),
            String::from("m-alpha")
        )
    );
    assert_eq!(
        rows[1],
        (
            String::from("shared-2"),
            String::from("Shared 2"),
            String::from("m-beta")
        )
    );
    assert_eq!(routes[0]["patterns"], json!(["m-alpha"]));
    assert_eq!(routes[1]["patterns"], json!(["m-beta"]));
}

#[tokio::test]
async fn generation_keeps_whole_families_when_packing_mixed_batches() {
    let (address, state, _directory) =
        gateway_with(&[("alpha", &["a", "b", "c"]), ("beta", &["b"])]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let (upstream, hits) = ai_upstream_family().await;
    client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(&format!("http://{upstream}"), "planner-x", 1))
        .send()
        .await
        .unwrap();
    for (batch_size, expected_batches) in [(1, 3), (2, 3), (3, 2)] {
        hits.lock().unwrap().clear();
        let result: Value = client
            .post(format!("{base}/api/v1/ai/routes/generate"))
            .header("cookie", &cookie)
            .json(&json!({"instruction":"group","batch_size":batch_size}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(result["errors"], json!([]));
        assert_eq!(result["batches"], expected_batches);
        let hits = hits.lock().unwrap();
        let b_batches: Vec<_> = hits
            .iter()
            .filter(|hit| hit.content.contains("family=b"))
            .collect();
        assert_eq!(b_batches.len(), 1, "family b must occur in one request");
        assert_eq!(b_batches[0].content.matches("family=b").count(), 2);
    }
}

#[tokio::test]
async fn generation_skips_unusable_provider_backed_services_without_calling_them() {
    let (good_upstream, good_hits) = ai_upstream(0, vec![]).await;
    let (bad_upstream, bad_hits) = ai_upstream(0, vec![]).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ai_skip.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let relay = store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "http://127.0.0.1:1".into(),
                models: vec!["m-a".into(), "m-b".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "relay-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let mut sources = Vec::new();
    for (name, model) in [
        ("deleted-source", "m-deleted"),
        ("disabled-source", "m-disabled"),
        ("nokey-source", "m-nokey"),
    ] {
        sources.push(
            store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: format!("http://{bad_upstream}"),
                        models: vec![model.into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    "provider-key",
                    &[],
                    &keys,
                )
                .await
                .unwrap(),
        );
    }
    assert_ne!(relay.id, sources[0].id);
    let state = AppState::for_testing(store).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;

    for (provider, name) in sources
        .iter()
        .zip(["bound-deleted", "bound-disabled", "bound-nokey"])
    {
        let response = client
            .post(format!("{base}/api/v1/ai/pool"))
            .header("cookie", &cookie)
            .json(&json!({
                "name": name,
                "provider_id": provider.id,
                "model": "planner-x",
                "models": ["planner-x"],
                "timeout_seconds": 10,
                "concurrency": 1,
                "enabled": true
            }))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, 200, "{body}");
    }
    let healthy = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&service_body(
            &format!("http://{good_upstream}"),
            "planner-x",
            1,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(healthy.status(), 200);

    let [deleted_source, disabled_source, nokey_source] = &sources[..] else {
        unreachable!("three sources");
    };
    assert!(
        state
            .store
            .delete_provider(deleted_source.id)
            .await
            .unwrap()
    );
    let disabled = client
        .put(format!("{base}/api/v1/providers/{}", disabled_source.id))
        .header("cookie", &cookie)
        .json(&json!({
            "name": "disabled-source",
            "protocol": "openai",
            "endpoint": format!("http://{bad_upstream}"),
            "models": ["m-disabled"],
            "secret": "",
            "group_id": "official",
            "enabled": false
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(disabled.status(), 200);
    let source_keys = state.store.provider_keys(nokey_source.id).await.unwrap();
    assert_eq!(source_keys.len(), 1);
    assert!(
        state
            .store
            .delete_provider_key(nokey_source.id, source_keys[0].id)
            .await
            .unwrap()
    );

    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group","batch_size":1}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let result: Value = response.json().await.unwrap();
    assert_eq!(result["errors"], json!([]));
    assert_eq!(result["services"], 1);
    assert_eq!(result["batches"], 2);
    assert_eq!(result["routes"].as_array().unwrap().len(), 2);
    let skipped = result["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 3, "{skipped:?}");
    for (name, needle) in [
        ("bound-deleted", "deleted"),
        ("bound-disabled", "disabled"),
        ("bound-nokey", "no enabled key"),
    ] {
        let entry = skipped
            .iter()
            .find(|entry| entry["name"] == name)
            .unwrap_or_else(|| panic!("missing skipped report for {name}: {skipped:?}"));
        let reason = entry["reason"].as_str().unwrap();
        assert!(reason.contains(needle), "{name}: {reason}");
    }
    assert!(
        bad_hits.lock().unwrap().is_empty(),
        "unusable services must not be called"
    );
    assert_eq!(good_hits.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn generation_rejects_all_unusable_services_with_actionable_error() {
    let (bad_upstream, bad_hits) = ai_upstream(0, vec![]).await;
    let (address, state, _directory) = gateway(&["m-a".into()]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let source = state
        .store
        .create_provider(
            NewProvider {
                name: "deleted-source".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{bad_upstream}"),
                models: vec!["m-b".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "source-key",
            &[],
            &state.keys,
        )
        .await
        .unwrap();
    let created = client
        .post(format!("{base}/api/v1/ai/pool"))
        .header("cookie", &cookie)
        .json(&json!({
            "name": "bound-broken",
            "provider_id": source.id,
            "model": "planner-x",
            "models": ["planner-x"],
            "timeout_seconds": 10,
            "concurrency": 1,
            "enabled": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200);
    assert!(state.store.delete_provider(source.id).await.unwrap());

    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 409);
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("bound-broken"), "{message}");
    assert!(message.contains("deleted"), "{message}");
    assert!(message.contains("Settings → AI"), "{message}");
    assert_eq!(body["skipped"].as_array().unwrap().len(), 1);
    assert!(bad_hits.lock().unwrap().is_empty());
}

#[tokio::test]
async fn generation_surfaces_database_errors_instead_of_skipping_services() {
    let (address, state, directory) = gateway(&["m-a".into()]).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(&base, &state).await;
    enable_pool(&client, &base, &cookie).await;
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!(
            "sqlite://{}",
            directory.path().join("ai.db").display()
        ))
        .await
        .unwrap();
    sqlx::query("ALTER TABLE ai_pool_services RENAME TO ai_pool_services_unavailable")
        .execute(&pool)
        .await
        .unwrap();
    let response = client
        .post(format!("{base}/api/v1/ai/routes/generate"))
        .header("cookie", &cookie)
        .json(&json!({"instruction":"group"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 500);
    let body: Value = response.json().await.unwrap();
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("ai_pool_services"), "{message}");
    assert!(body.get("skipped").is_none(), "{body}");
}
