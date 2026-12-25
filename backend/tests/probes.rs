use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store,
    server::{AppState, app},
    store::UserRole,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<Vec<String>>>);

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

// Chat upstream: gpt-key serves gpt-a; every other key is rejected. The
// /responses endpoint does not exist, exercising the dual-endpoint fallback.
async fn chat_upstream() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let secret = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: Value = if body.is_empty() {
                Value::Null
            } else {
                serde_json::from_slice(&body).unwrap()
            };
            hits.0.lock().unwrap().push(path.clone());
            if path.ends_with("/responses") {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            }
            if secret != "Bearer gpt-key" {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    axum::Json(json!({"error":{"message":"bad key"}})),
                )
                    .into_response();
            }
            if path.ends_with("/models") {
                return axum::Json(json!({"data":[{"id":"gpt-a"}]})).into_response();
            }
            let model = value.get("model").and_then(Value::as_str).unwrap_or("");
            axum::Json(json!({"id":"chat_1","model":model,"choices":[{"index":0,"message":{"role":"assistant","content":"probe pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})).into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    (address, hits)
}

// Responses-only upstream: chat/completions is missing, /responses answers.
async fn responses_only_upstream() -> SocketAddr {
    let handler = any(move |request: axum::extract::Request| async move {
        let path = request.uri().path().to_string();
        if path.ends_with("/chat/completions") {
            return axum::http::StatusCode::NOT_FOUND.into_response();
        }
        axum::Json(json!({"id":"resp_1","model":"gpt-a","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"responses pong"}]}],"usage":{"input_tokens":2,"output_tokens":1}})).into_response()
    });
    serve(Router::new().fallback(handler)).await
}

async fn session_cookie(client: &reqwest::Client, address: SocketAddr, username: &str) -> String {
    let login = client
        .post(format!("http://{address}/api/v1/auth/login"))
        .json(&json!({"username":username,"password":"correct horse"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200, "login failed for {username}");
    login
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

async fn admin(address: SocketAddr, store: &Store) -> (reqwest::Client, String) {
    let client = reqwest::Client::new();
    let url = format!("http://{address}");
    let state = AppState::for_testing(store.clone()).await;
    client
        .post(format!("{url}/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":state.bootstrap_token}))
        .send()
        .await
        .unwrap();
    let cookie = session_cookie(&client, address, "admin").await;
    (client, cookie)
}

#[tokio::test]
async fn route_test_probes_every_candidate_with_real_upstream_calls() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("probe.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let good = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let bad = store
        .create_provider(
            NewProvider {
                name: "bad".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "revoked-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "probe-route".into(),
            name: "probe-route".into(),
            description: String::new(),
            patterns: vec!["gpt-a".into()],
            provider_id: good.id,
            model: "gpt-a".into(),
            is_default: false,
            list_members: true,
            candidates: vec![(good.id, "gpt-a".into()), (bad.id, "gpt-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let url = |path: &str| format!("http://{address}{path}");

    let response = client
        .post(url(&format!("/api/v1/routes/{}/test", route.id)))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["route"], "probe-route");
    let candidates = body["candidates"].as_array().unwrap();
    assert_eq!(candidates.len(), 2);
    assert_eq!(candidates[0]["provider"], "good");
    assert_eq!(candidates[0]["result"]["ok"], true);
    assert_eq!(candidates[0]["result"]["reply"], "probe pong");
    assert_eq!(candidates[0]["result"]["endpoint"], "chat/completions");
    assert!(candidates[0]["result"]["latency_ms"].as_i64().unwrap() >= 0);
    assert_eq!(candidates[1]["provider"], "bad");
    assert_eq!(candidates[1]["result"]["ok"], false);
    let error = candidates[1]["result"]["error"].as_str().unwrap();
    assert!(error.contains("401"), "{error}");
    assert!(error.contains("bad key"), "{error}");
    // Both candidates were really probed on the chat leg. The revoked key
    // fails with a real 401 answer; it does not burn the responses leg.
    let paths = hits.0.lock().unwrap().clone();
    assert_eq!(
        paths
            .iter()
            .filter(|path| path.ends_with("/chat/completions"))
            .count(),
        2
    );
    assert_eq!(
        paths
            .iter()
            .filter(|path| path.ends_with("/responses"))
            .count(),
        0
    );

    // Probes never appear in the request log.
    let requests: Value = client
        .get(url("/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(requests.as_array().unwrap().len(), 0);

    // A disabled provider is reported without touching the upstream.
    store.set_provider_enabled(bad.id, false).await.unwrap();
    let before = hits.0.lock().unwrap().len();
    let body: Value = client
        .post(url(&format!("/api/v1/routes/{}/test", route.id)))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let disabled = &body["candidates"][1];
    assert_eq!(disabled["enabled"], false);
    assert_eq!(disabled["result"]["ok"], false);
    assert_eq!(disabled["result"]["error"], "provider disabled");
    assert_eq!(hits.0.lock().unwrap().len(), before + 1); // only the good provider probed again
}

#[tokio::test]
async fn route_test_reports_missing_key_scope_and_universal_fallback() {
    let (upstream, _) = chat_upstream().await;
    let responses = responses_only_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("scope.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let scoped = store
        .create_provider(
            NewProvider {
                name: "scoped".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into(), "other".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[("gpt-key".into(), vec!["gpt-a".into()])],
            &keys,
        )
        .await
        .unwrap();
    let universal = store
        .create_provider(
            NewProvider {
                name: "universal".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{responses}"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "mixed".into(),
            name: "mixed".into(),
            description: String::new(),
            patterns: vec!["*".into()],
            provider_id: scoped.id,
            model: "other".into(),
            is_default: false,
            list_members: true,
            candidates: vec![(scoped.id, "other".into()), (universal.id, "gpt-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let body: Value = client
        .post(format!("http://{address}/api/v1/routes/{}/test", route.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let candidates = body["candidates"].as_array().unwrap();
    assert_eq!(candidates[0]["result"]["ok"], false);
    assert_eq!(candidates[0]["result"]["error"], "no key serves this model");
    // The universal provider's chat leg 404s; the responses leg succeeds.
    assert_eq!(candidates[1]["result"]["ok"], true);
    assert_eq!(candidates[1]["result"]["endpoint"], "responses");
    assert_eq!(candidates[1]["result"]["reply"], "responses pong");
}

#[tokio::test]
async fn provider_test_detects_catalog_with_saved_key_index_or_entered_secret() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("provider.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "revoked-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "gpt-key", None, None, &keys)
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let url = |path: &str| format!("http://{address}{path}");

    // Default first saved key is revoked: catalog detection fails with 401.
    let response = client
        .post(url(&format!("/api/v1/providers/{}/test", provider.id)))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);

    // key_index selects the working saved key without any plaintext.
    let body: Value = client
        .post(url(&format!("/api/v1/providers/{}/test", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"key_index":1}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["models"], json!(["gpt-a"]));

    // An entered secret overrides the saved key.
    let body: Value = client
        .post(url(&format!("/api/v1/providers/{}/test", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"secret":"gpt-key"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["models"], json!(["gpt-a"]));

    // Unsaved provider preview detects models without persisting anything.
    let body: Value = client
        .post(url("/api/v1/providers/test"))
        .header("cookie", &cookie)
        .json(&json!({"protocol":"openai","endpoint":format!("http://{upstream}"),"secret":"gpt-key"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["models"], json!(["gpt-a"]));
    let providers: Value = client
        .get(url("/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(providers.as_array().unwrap().len(), 1);
    // Catalog detection only lists models; it never sends an inference ping.
    let paths = hits.0.lock().unwrap().clone();
    assert!(paths.iter().all(|path| path.ends_with("/models")));
}

#[tokio::test]
async fn provider_detection_resolves_saved_keys_by_id_not_position() {
    // Issue #7 review: removing a middle key in the dialog shifts positional
    // indexes, so detection must identify the stored key by id. The working
    // key is added LAST; after the first key is deleted its id still resolves
    // while a stale positional index would point at the wrong (or no) key.
    let (upstream, _hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("keyid.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "relay".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "revoked-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let middle = store
        .add_provider_key(provider.id, "another-revoked", None, None, &keys)
        .await
        .unwrap();
    let working = store
        .add_provider_key(provider.id, "gpt-key", None, None, &keys)
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let url = |path: &str| format!("http://{address}{path}");
    // Delete the first and middle keys, leaving only the working key. Its id
    // is unchanged; a positional key_index 2 (its old slot) is now out of range.
    let first = store.provider_keys(provider.id).await.unwrap()[0].id;
    for key_id in [first, middle] {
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
    let body: Value = client
        .post(url(&format!("/api/v1/providers/{}/test", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"key_id":working}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["models"], json!(["gpt-a"]));
    // The inference probe resolves the same id and reports a real reply.
    let probe: Value = client
        .post(url(&format!("/api/v1/providers/{}/probe", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"key_id":working}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(probe["result"]["ok"], true);
    assert_eq!(probe["model"], "gpt-a");
    // A stale positional index no longer maps to the working key.
    let stale = client
        .post(url(&format!("/api/v1/providers/{}/test", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"key_index":2}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 400);
    // An unknown id is rejected rather than silently falling back.
    let unknown = client
        .post(url(&format!("/api/v1/providers/{}/test", provider.id)))
        .header("cookie", &cookie)
        .json(&json!({"key_id":999999}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 400);
}

// Reasoning upstream: spends its whole output budget on hidden reasoning when
// the budget is tiny, answering with empty visible content. A probe must give
// the model room to finish thinking instead of reporting an empty reply.
#[tokio::test]
async fn probe_budget_lets_reasoning_models_emit_visible_content() {
    let handler = any(move |request: axum::extract::Request| async move {
        let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        let budget = value
            .get("max_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(4096);
        let message = if budget < 64 {
            json!({"role":"assistant","content":"","reasoning_content":"thinking hard about ping"})
        } else {
            json!({"role":"assistant","content":"probe pong","reasoning_content":"thought about ping"})
        };
        let finish = if budget < 64 { "length" } else { "stop" };
        axum::Json(json!({"id":"chat_r","model":value.get("model").and_then(Value::as_str).unwrap_or(""),"choices":[{"index":0,"message":message,"finish_reason":finish}],"usage":{"prompt_tokens":2,"completion_tokens":budget.min(16),"completion_tokens_details":{"reasoning_tokens":budget.min(16)}}}))
            .into_response()
    });
    let upstream = serve(Router::new().fallback(handler)).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("reasoning.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "thinker".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["qwen-max".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "think-route".into(),
            name: "think-route".into(),
            description: String::new(),
            patterns: vec!["qwen-max".into()],
            provider_id: provider.id,
            model: "qwen-max".into(),
            is_default: false,
            list_members: true,
            candidates: vec![(provider.id, "qwen-max".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let body: Value = client
        .post(format!("http://{address}/api/v1/routes/{}/test", route.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["candidates"][0]["result"]["ok"], true);
    assert_eq!(body["candidates"][0]["result"]["reply"], "probe pong");
}

#[tokio::test]
async fn saved_provider_key_uses_its_address_unless_the_draft_overrides_it() {
    async fn upstream(expected: &'static str) -> (SocketAddr, Hits) {
        let hits = Hits::default();
        let recorded = hits.clone();
        let handler = any(move |request: axum::extract::Request| {
            let hits = recorded.clone();
            async move {
                let path = request.uri().path().to_owned();
                let auth = request
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_owned();
                hits.0.lock().unwrap().push(format!("{path} {auth}"));
                if auth != expected {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }
                if path.ends_with("/models") {
                    return axum::Json(json!({"data":[{"id":"m"}]})).into_response();
                }
                axum::Json(json!({"id":"paired","model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"paired pong"},"finish_reason":"stop"}]})).into_response()
            }
        });
        (serve(Router::new().fallback(handler)).await, hits)
    }
    let (first, first_hits) = upstream("Bearer first-key").await;
    let (second, second_hits) = upstream("Bearer second-key").await;
    let (draft, draft_hits) = upstream("Bearer second-key").await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("paired.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "paired".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{first}"),
                models: vec!["m".into()],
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
    let endpoints = store
        .sync_provider_endpoints(
            provider.id,
            &[format!("http://{first}"), format!("http://{second}")],
        )
        .await
        .unwrap();
    let second_key = store
        .add_provider_key(
            provider.id,
            "second-key",
            None,
            Some(endpoints[1].id),
            &keys,
        )
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    for (input, expected_hits) in [
        (json!({"key_id":second_key}), &second_hits),
        (
            json!({"key_id":second_key,"endpoint":format!("http://{draft}")}),
            &draft_hits,
        ),
    ] {
        for action in ["test", "probe"] {
            let response = client
                .post(format!(
                    "http://{address}/api/v1/providers/{}/{action}",
                    provider.id
                ))
                .header("cookie", &cookie)
                .json(&input)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 200);
            let body: Value = response.json().await.unwrap();
            if action == "test" {
                assert_eq!(body["models"], json!(["m"]));
            } else {
                assert_eq!(body["result"]["ok"], true, "{body}");
                assert_eq!(body["result"]["reply"], "paired pong");
            }
        }
        assert_eq!(
            expected_hits.0.lock().unwrap().as_slice(),
            [
                "/v1/models Bearer second-key",
                "/v1/chat/completions Bearer second-key",
            ]
        );
    }
    assert!(
        first_hits.0.lock().unwrap().is_empty(),
        "default first address received another address's credential"
    );
    // Positional/default detection still uses the first address's saved key.
    for action in ["test", "probe"] {
        let response = client
            .post(format!(
                "http://{address}/api/v1/providers/{}/{action}",
                provider.id
            ))
            .header("cookie", &cookie)
            .json(&json!({"key_index":0}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        if action == "test" {
            assert_eq!(body["models"], json!(["m"]));
        } else {
            assert_eq!(body["result"]["ok"], true, "{body}");
        }
    }
    assert_eq!(
        first_hits.0.lock().unwrap().as_slice(),
        [
            "/v1/models Bearer first-key",
            "/v1/chat/completions Bearer first-key",
        ]
    );
    assert!(store.requests().await.unwrap().is_empty());
    let db = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("paired.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("UPDATE provider_keys SET disabled = 1 WHERE id = ?")
        .bind(second_key)
        .execute(&db)
        .await
        .unwrap();
    for action in ["test", "probe"] {
        let response = client
            .post(format!(
                "http://{address}/api/v1/providers/{}/{action}",
                provider.id
            ))
            .header("cookie", &cookie)
            .json(&json!({"key_id":second_key}))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            400,
            "disabled key must not fall back to a different key"
        );
    }
    assert_eq!(first_hits.0.lock().unwrap().len(), 2);
    assert_eq!(second_hits.0.lock().unwrap().len(), 2);
    assert_eq!(draft_hits.0.lock().unwrap().len(), 2);
    db.close().await;
}

// ---------------------------------------------------------------------------
// Fingerprint reference-bank fixtures. The bank/detector layout mirrors the
// lmfpd codec (u32 LE header length, JSON header, pad to 4, then float32
// values grouped by byte position); dimensions follow the SDK's ranker:
// hellinger 355, ordered 74, positional 102+220, width 429.
// ---------------------------------------------------------------------------

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn f32_field(values: &[f32], floats: &mut Vec<f32>) -> Value {
    if values.is_empty() {
        return json!([]);
    }
    let offset = floats.len();
    floats.extend_from_slice(values);
    json!({"$f32": offset, "n": values.len()})
}

fn f32_rows(rows: &[Vec<f32>], floats: &mut Vec<f32>) -> Value {
    Value::Array(rows.iter().map(|row| f32_field(row, floats)).collect())
}

fn preprocessing(sizes: &[usize], floats: &mut Vec<f32>) -> Value {
    Value::Array(
        sizes
            .iter()
            .map(|&size| {
                json!({
                    "mean": f32_field(&vec![0.0; size], floats),
                    "scale": f32_field(&vec![1.0; size], floats),
                })
            })
            .collect(),
    )
}

fn feature_bank(models: usize, size: usize, floats: &mut Vec<f32>) -> Value {
    json!({
        "feature_mean": f32_field(&vec![0.0; size], floats),
        "feature_scale": f32_field(&vec![1.0; size], floats),
        "nuisance_basis": f32_rows(&[vec![0.0; size]], floats),
        "centroids": f32_rows(&vec![vec![0.0; size]; models], floats),
    })
}

/// A minimal valid one-identity detector binary (no rerank/calibration).
fn fingerprint_detector() -> Vec<u8> {
    const HELLINGER: usize = 355;
    const ORDERED: usize = 74;
    const POSITIONAL: [usize; 4] = [HELLINGER, ORDERED, 102, 220];
    const WIDTH: usize = HELLINGER + ORDERED;
    let models = 1usize;
    let mut floats: Vec<f32> = Vec::new();
    let header = json!({
        "schema": "shared-detector-v2",
        "bank_built_at": "2026-12-21T00:00:00Z",
        "base_sha256": "test-base",
        "model_ids": ["fixture-model"],
        "response_counts": [300.0],
        "ranker": {
            "head_params": preprocessing(&[HELLINGER, ORDERED], &mut floats),
            "full_params": preprocessing(&[HELLINGER, ORDERED], &mut floats),
            "lda_weights": f32_rows(&vec![vec![0.0; WIDTH]; models], &mut floats),
            "lda_bias": f32_field(&vec![0.0; models], &mut floats),
            "references": [f32_rows(&[vec![0.0; WIDTH]], &mut floats)],
            "positional": {
                "params": preprocessing(&POSITIONAL, &mut floats),
                "weights": f32_rows(&vec![vec![0.0; POSITIONAL.iter().sum()]; models], &mut floats),
                "bias": f32_field(&vec![0.0; models], &mut floats),
            },
            "bank": {
                "hellinger": feature_bank(models, HELLINGER, &mut floats),
                "ordered_blocks": {
                    "feature_mean": f32_field(&vec![0.0; ORDERED], &mut floats),
                    "feature_scale": f32_field(&vec![1.0; ORDERED], &mut floats),
                    "nuisance_basis": f32_rows(&[vec![0.0; ORDERED]], &mut floats),
                    "centroids": f32_rows(&vec![vec![0.0; ORDERED]; models], &mut floats),
                    "environment_centroids": [f32_rows(&vec![vec![0.0; ORDERED]; models], &mut floats)],
                },
            },
            "blend": {"frequency": 0.5, "positional": 0.5},
        },
    });
    let header_bytes = serde_json::to_vec(&header).unwrap();
    let mut binary = Vec::new();
    binary.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    binary.extend_from_slice(&header_bytes);
    while binary.len() % 4 != 0 {
        binary.push(0);
    }
    // Byte planes: all first bytes, then all second bytes, and so on.
    for shift in 0..4 {
        for value in &floats {
            binary.push(value.to_le_bytes()[shift]);
        }
    }
    binary
}

fn fingerprint_bank() -> Value {
    json!({
        "built_at": "2026-12-21T00:00:00Z",
        "models": [{
            "id": "fixture-model",
            "display_name": "Fixture Model",
            "family": "fixture",
            "family_name": "Fixture",
            "response_count": 300.0,
        }],
    })
}

/// The packed cache file: u32 LE bundle length, bundle.json, detector binary.
fn fingerprint_cache(bundle: &[u8], detector: &[u8]) -> Vec<u8> {
    let mut packed = Vec::with_capacity(4 + bundle.len() + detector.len());
    packed.extend_from_slice(&(bundle.len() as u32).to_le_bytes());
    packed.extend_from_slice(bundle);
    packed.extend_from_slice(detector);
    packed
}

#[tokio::test]
async fn fingerprint_endpoint_auth_input_and_no_key_regressions() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("fingerprint.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "fp".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into(), "scoped-out".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[("gpt-key".into(), vec!["gpt-a".into()])],
            &keys,
        )
        .await
        .unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.data_directory = directory.path().to_path_buf();
    let address = serve(app(state)).await;
    let (client, cookie) = admin(address, &store).await;
    store
        .create_user("viewer", "correct horse", UserRole::Viewer)
        .await
        .unwrap();
    let viewer = session_cookie(&client, address, "viewer").await;
    let url = format!(
        "http://{address}/api/v1/providers/{}/fingerprint",
        provider.id
    );

    // No session: the management auth middleware rejects before the handler.
    let anonymous = client
        .post(&url)
        .json(&json!({"model":"gpt-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
    // Viewer role cannot run diagnostic probes (editor+ mutation).
    let read_only = client
        .post(&url)
        .header("cookie", &viewer)
        .json(&json!({"model":"gpt-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(read_only.status(), 403);
    // Input validation happens before any upstream or reference-bank access.
    for (body, message) in [
        (json!({"model":"   "}), "model is required"),
        (
            json!({"model":"absent"}),
            "provider does not serve this model",
        ),
    ] {
        let response = client
            .post(&url)
            .header("cookie", &cookie)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let value: Value = response.json().await.unwrap();
        assert_eq!(value["error"]["message"], message);
    }
    let missing = client
        .post(format!(
            "http://{address}/api/v1/providers/99999/fingerprint"
        ))
        .header("cookie", &cookie)
        .json(&json!({"model":"gpt-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
    // The served model has no key in scope: selection fails BEFORE the
    // reference bank loads, classified 400 through probe::NO_KEY_SERVES_MODEL.
    let no_key = client
        .post(&url)
        .header("cookie", &cookie)
        .json(&json!({"model":"scoped-out"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_key.status(), 400);
    let value: Value = no_key.json().await.unwrap();
    assert_eq!(
        value["error"]["message"],
        sepia_gateway::probe::NO_KEY_SERVES_MODEL
    );
    assert!(
        hits.0.lock().unwrap().is_empty(),
        "no upstream probe may run"
    );

    // The failed test is history for the model it ran for. The input errors
    // above and an unknown provider are not tests and leave no rows.
    let scoped_out = client
        .get(format!(
            "http://{address}/api/v1/providers/{}/fingerprint/history?model=scoped-out",
            provider.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(scoped_out.status(), 200);
    let value: Value = scoped_out.json().await.unwrap();
    let runs = value["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["decision"], "failed");
    assert_eq!(runs[0]["error"], sepia_gateway::probe::NO_KEY_SERVES_MODEL);
    assert_eq!(runs[0]["response"]["error"], runs[0]["error"]);
    assert!(runs[0]["response"]["analysis"].is_null());
    assert!(!runs[0]["created_at"].as_str().unwrap().is_empty());
    // Every authenticated role may read the history.
    let served = client
        .get(format!(
            "http://{address}/api/v1/providers/{}/fingerprint/history?model=gpt-a",
            provider.id
        ))
        .header("cookie", &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(served.status(), 200);
    assert!(
        served.json::<Value>().await.unwrap()["runs"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let blank = client
        .get(format!(
            "http://{address}/api/v1/providers/{}/fingerprint/history?model=%20",
            provider.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(blank.status(), 400);
    let missing_provider = client
        .get(format!(
            "http://{address}/api/v1/providers/99999/fingerprint/history?model=gpt-a"
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_provider.status(), 404);
}

#[tokio::test]
async fn fingerprint_scores_three_probes_from_the_data_dir_cache_without_network() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("fingerprint-cache.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "fp-cache".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    // Seed the cache under the DATA DIRECTORY (not the OS cache dir): a fresh
    // cache is served immediately without touching the network, proving both
    // the container-persistent location and the offline path.
    let detector = fingerprint_detector();
    let bundle = serde_json::to_vec(&json!({
        "schema": "lmfpd-data-v1",
        "detector_schema": "shared-detector-v2",
        "built_at": "2026-12-21T00:00:00Z",
        "models": fingerprint_bank()["models"],
        "files": {"shared_detector.bin": {"sha256": sha256_hex(&detector), "parts": []}},
    }))
    .unwrap();
    let cache = directory.path().join("fingerprint").join("data.bin");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, fingerprint_cache(&bundle, &detector)).unwrap();

    let mut state = AppState::for_testing(store.clone()).await;
    state.data_directory = directory.path().to_path_buf();
    let address = serve(app(state)).await;
    let (client, cookie) = admin(address, &store).await;
    let response = client
        .post(format!(
            "http://{address}/api/v1/providers/{}/fingerprint",
            provider.id
        ))
        .header("cookie", &cookie)
        .json(&json!({"model":"gpt-a"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let value: Value = response.json().await.unwrap();
    assert_eq!(value["model"], "gpt-a");
    assert_eq!(value["built_at"], "2026-12-21T00:00:00Z");
    assert!(value["error"].is_null());
    let samples = value["samples"].as_array().unwrap();
    assert_eq!(samples.len(), 3);
    for sample in samples {
        // "probe pong" carries no numbers: the sample completed upstream but
        // is not a valid fingerprint answer.
        assert_eq!(sample["state"], "complete");
        assert_eq!(sample["count"], 0);
        assert!(sample["expected_count"].as_u64().unwrap() >= 292);
        assert!(sample["first_byte_ms"].as_i64().unwrap() >= 0);
    }
    let analysis = &value["analysis"];
    assert_eq!(analysis["decision"], "unscorable");
    assert_eq!(analysis["used_outputs"], 0);
    // Exactly three real probe calls; no catalog discovery, no request rows.
    {
        let recorded = hits.0.lock().unwrap();
        assert_eq!(recorded.len(), 3);
        assert!(recorded.iter().all(|path| path == "/v1/chat/completions"));
    }
    assert!(store.requests().await.unwrap().is_empty());
    assert!(cache.exists(), "the data-dir cache survives the load");

    // The finished test is stored together with the diagnosis it produced.
    let stored = client
        .get(format!(
            "http://{address}/api/v1/providers/{}/fingerprint/history?model=gpt-a",
            provider.id
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), 200);
    let value: Value = stored.json().await.unwrap();
    let runs = value["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["decision"], "unscorable");
    assert_eq!(runs[0]["prediction"], "");
    assert!(runs[0]["probability"].is_null());
    assert!(runs[0]["error"].is_null());
    assert_eq!(runs[0]["model"], "gpt-a");
    assert_eq!(runs[0]["response"]["samples"].as_array().unwrap().len(), 3);

    // Only the newest twenty tests of a provider model are kept.
    for index in 0..24 {
        store
            .record_fingerprint_run(
                provider.id,
                "gpt-a",
                &json!({
                    "model": "gpt-a",
                    "analysis": {
                        "decision": "scored",
                        "prediction": format!("run-{index}"),
                        "probability": 0.4321,
                    },
                    "samples": [],
                    "error": null,
                }),
            )
            .await
            .unwrap();
    }
    let runs = store.fingerprint_runs(provider.id, "gpt-a").await.unwrap();
    let predictions: Vec<&str> = runs.iter().map(|run| run.prediction.as_str()).collect();
    assert_eq!(predictions.len(), 20);
    assert_eq!(predictions[0], "run-23");
    assert_eq!(predictions[19], "run-4");
    assert!(runs.windows(2).all(|pair| pair[0].id > pair[1].id));
    assert_eq!(runs[0].probability, Some(0.4321));

    // Removing the provider removes its test history with it.
    store.delete_provider(provider.id).await.unwrap();
    assert!(
        store
            .fingerprint_runs(provider.id, "gpt-a")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn fingerprint_challenges_follow_the_reference_request_shape() {
    // A fingerprint challenge needs the model's whole answer. The request
    // mirrors the lmfpd reference: no output cap on Chat Completions, 8192 on
    // Messages, non-streaming. Every answer here ends at the upstream output
    // limit, which the probe must report as truncated rather than complete.
    #[derive(Clone, Default)]
    struct Bodies(Arc<Mutex<Vec<(String, Value)>>>);
    let bodies = Bodies::default();
    let handler = any(
        move |State(bodies): State<Bodies>, request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let bytes = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            bodies.0.lock().unwrap().push((path.clone(), value));
            if path.ends_with("/messages") {
                return axum::Json(json!({
                    "id": "msg_1", "type": "message", "role": "assistant", "model": "gpt-a",
                    "content": [{"type": "text", "text": "1, 2"}],
                    "stop_reason": "max_tokens",
                    "usage": {"input_tokens": 2, "output_tokens": 1}
                }))
                .into_response();
            }
            axum::Json(json!({
                "id": "chat_1", "model": "gpt-a",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "1, 2"}, "finish_reason": "length"}],
                "usage": {"prompt_tokens": 2, "completion_tokens": 1}
            }))
            .into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(bodies.clone())).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("fingerprint-budget.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;

    for (protocol, path, budget) in [
        (ProviderProtocol::OpenAI, "/v1/chat/completions", None),
        (ProviderProtocol::Anthropic, "/v1/messages", Some(8192)),
    ] {
        let provider = store
            .create_provider(
                NewProvider {
                    name: format!("fp-{path}"),
                    protocol,
                    endpoint: format!("http://{address}"),
                    models: vec!["gpt-a".into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                "gpt-key",
                &[],
                &keys,
            )
            .await
            .unwrap();
        let outcome =
            sepia_gateway::probe::probe_prompt_for(&state, &provider, "gpt-a", "list numbers")
                .await
                .unwrap();
        assert!(outcome.ok, "{}: {:?}", path, outcome.error);
        assert!(outcome.truncated, "{path} ends at the output limit");
        assert_eq!(outcome.full_reply.as_deref(), Some("1, 2"));
        let sent = bodies.0.lock().unwrap().pop().unwrap();
        assert_eq!(sent.0, path);
        assert_eq!(
            sent.1.get("max_tokens").and_then(Value::as_u64),
            budget,
            "{path}"
        );
        assert_ne!(sent.1.get("stream").and_then(Value::as_bool), Some(true));
    }
}
