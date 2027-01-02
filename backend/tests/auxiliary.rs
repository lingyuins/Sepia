use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::net::TcpListener;

#[path = "support/multipart.rs"]
mod multipart;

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

// OpenAI-style upstream: only `Bearer good-key` is accepted. Every auxiliary
// path answers with a protocol-shaped payload; `strict-model` requests fail
// with a terminal 400 so passthrough of upstream errors can be asserted.
async fn upstream() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let path = request.uri().path().to_string();
            let auth = request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let content_type = request
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
                .await
                .unwrap();
            hits.0.lock().unwrap().push((path.clone(), auth.clone()));
            if auth == "Bearer rate-limited" {
                return axum::http::StatusCode::TOO_MANY_REQUESTS.into_response();
            }
            if auth != "Bearer good-key" {
                return (
                    axum::http::StatusCode::UNAUTHORIZED,
                    axum::Json(json!({"error":{"message":"bad key"}})),
                )
                    .into_response();
            }
            if path.ends_with("/embeddings") {
                return axum::Json(json!({"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.1,0.2]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":3,"total_tokens":3}})).into_response();
            }
            if path.ends_with("/rerank") {
                return axum::Json(json!({"results":[{"index":0,"relevance_score":0.9}]}))
                    .into_response();
            }
            if path.ends_with("/moderations") {
                let value: Value = serde_json::from_slice(&body).unwrap();
                if value.get("model").and_then(Value::as_str) == Some("strict-model") {
                    return (
                        axum::http::StatusCode::BAD_REQUEST,
                        axum::Json(json!({"error":{"message":"bad input"}})),
                    )
                        .into_response();
                }
                return axum::Json(json!({"id":"modr_1","results":[{"flagged":false}]}))
                    .into_response();
            }
            if path.ends_with("/images/generations") {
                return axum::Json(
                    json!({"created":1,"data":[{"url":"http://image.local/1.png"}]}),
                )
                .into_response();
            }
            if path.ends_with("/audio/speech") {
                return (
                    [(axum::http::header::CONTENT_TYPE, "audio/mpeg")],
                    vec![0x49u8, 0x44, 0x33, 0x04],
                )
                    .into_response();
            }
            if path.ends_with("/audio/transcriptions")
                || path.ends_with("/audio/translations")
                || path.ends_with("/images/edits")
            {
                assert!(
                    content_type.starts_with("multipart/form-data"),
                    "multipart content type must be forwarded: {content_type}"
                );
                let text = String::from_utf8_lossy(&body);
                assert!(text.contains("whisper-1"), "model field forwarded");
                let data = if path.ends_with("/images/edits") {
                    b"FAKEIMAGE"
                } else {
                    b"FAKEAUDIO"
                };
                assert!(
                    body.windows(data.len()).any(|w| w == data),
                    "file bytes forwarded"
                );
                return axum::Json(json!({"text":"hello"})).into_response();
            }
            if path.ends_with("/videos") {
                return axum::Json(json!({"id":"vid-1","status":"queued","model":"sora-2"}))
                    .into_response();
            }
            if path.ends_with("/videos/vid-1") {
                return axum::Json(json!({"id":"vid-1","status":"completed","model":"sora-2"}))
                    .into_response();
            }
            if path.ends_with("/video/generations") {
                return axum::Json(json!({"task_id":"gen-1","status":"queued"})).into_response();
            }
            if path.ends_with("/video/generations/gen-1") {
                return axum::Json(json!({"task_id":"gen-1","status":"completed"})).into_response();
            }
            if path.ends_with("/tools/fetch") {
                return axum::Json(json!({"content":"fetched page"})).into_response();
            }
            if path.ends_with("/suno/submit/music") {
                return axum::Json(json!({"code":"success","message":"","data":"song-1"}))
                    .into_response();
            }
            if path.ends_with("/suno/fetch") {
                let value: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(value["ids"], json!(["song-1"]));
                return axum::Json(json!({"code":"success","data":[{"task_id":"song-1","status":"SUCCESS","data":[{"id":"clip-1","audio_url":"http://audio.local/1.mp3"}]}]}))
                    .into_response();
            }
            if path.ends_with("/suno/fetch/song-1") {
                return axum::Json(
                    json!({"code":"success","data":{"task_id":"song-1","status":"SUCCESS"}}),
                )
                .into_response();
            }
            if path.ends_with("/alpha/search") {
                return axum::Json(json!({"results":[{"title":"alpha"}]})).into_response();
            }
            if path.ends_with("/search") {
                return axum::Json(json!({"results":[{"title":"result"}]})).into_response();
            }
            axum::http::StatusCode::NOT_FOUND.into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    (address, hits)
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

async fn client_key(store: &Store, models: Vec<String>) -> String {
    store
        .create_client_key(UpsertClientKey {
            name: "aux".into(),
            models,
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap()
        .plaintext
}

async fn default_route(store: &Store, candidates: Vec<(i64, String)>) {
    store
        .create_route(NewRoute {
            slug: "aux-route".into(),
            name: "aux-route".into(),
            description: String::new(),
            patterns: vec!["*".into()],
            provider_id: candidates[0].0,
            model: candidates[0].1.clone(),
            is_default: true,
            list_members: false,
            candidates,
            rewrite: Default::default(),
        })
        .await
        .unwrap();
}

async fn forward_status_case(
    path: &'static str,
    model: &'static str,
    status: axum::http::StatusCode,
    content_type: Option<&'static str>,
    body: Vec<u8>,
) -> (reqwest::StatusCode, Option<String>, bytes::Bytes) {
    let upstream = serve(Router::new().fallback(move || {
        let body = body.clone();
        async move {
            let mut response = axum::http::Response::builder().status(status);
            if let Some(content_type) = content_type {
                response = response.header(axum::http::header::CONTENT_TYPE, content_type);
            }
            response.body(axum::body::Body::from(body)).unwrap()
        }
    }))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("status.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "status-upstream".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec![model.into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, model.into())]).await;
    let client_key = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/{path}"))
        .bearer_auth(client_key)
        .json(&json!({"model":model,"input":"hello"}))
        .send()
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    (status, content_type, response.bytes().await.unwrap())
}

#[tokio::test]
async fn auxiliary_success_responses_preserve_upstream_status_codes() {
    for (status, body) in [
        (
            axum::http::StatusCode::CREATED,
            br#"{"created":1}"#.to_vec(),
        ),
        (
            axum::http::StatusCode::ACCEPTED,
            br#"{"queued":true}"#.to_vec(),
        ),
        (axum::http::StatusCode::NO_CONTENT, Vec::new()),
        (axum::http::StatusCode::RESET_CONTENT, Vec::new()),
    ] {
        let (actual, _, bytes) = forward_status_case(
            "embeddings",
            "status-model",
            status,
            Some("application/json"),
            body.clone(),
        )
        .await;
        assert_eq!(actual, status);
        assert_eq!(bytes.as_ref(), body.as_slice());
    }

    let (actual, content_type, bytes) = forward_status_case(
        "audio/speech",
        "speech-model",
        axum::http::StatusCode::ACCEPTED,
        Some("application/octet-stream"),
        vec![1, 2, 3],
    )
    .await;
    assert_eq!(actual, axum::http::StatusCode::ACCEPTED);
    assert_eq!(content_type.as_deref(), Some("application/octet-stream"));
    assert_eq!(bytes.as_ref(), &[1, 2, 3]);
}

#[tokio::test]
async fn embeddings_passthrough_records_usage_and_bodies() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("aux.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["text-embedding-3-small".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "text-embedding-3-small".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    client
        .post(format!("http://{address}/api/v1/settings"))
        .header("cookie", &cookie)
        .json(&json!({"log_bodies":true}))
        .send()
        .await
        .unwrap();

    let response = client
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"text-embedding-3-small","input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "application/json"
    );
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"][0]["embedding"], json!([0.1, 0.2]));
    assert_eq!(body["usage"]["prompt_tokens"], 3);
    // The client body reaches the upstream verbatim.
    let paths = hits.0.lock().unwrap().clone();
    assert_eq!(paths.len(), 1);
    assert_eq!(paths[0].0, "/v1/embeddings");
    assert_eq!(paths[0].1, "Bearer good-key");

    let requests: Value = client
        .get(format!("http://{address}/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let record = &requests.as_array().unwrap()[0];
    assert_eq!(record["status"], "success");
    assert_eq!(record["model"], "text-embedding-3-small");
    assert_eq!(record["route"], "aux-route");
    assert_eq!(record["input_tokens"], 3);
    assert!(record["latency_ms"].as_i64().unwrap() > 0);
    let bodies: Value = client
        .get(format!(
            "http://{address}/api/v1/requests/{}/bodies",
            record["id"].as_str().unwrap()
        ))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        bodies["request_body"]
            .as_str()
            .unwrap()
            .contains("text-embedding-3-small")
    );
    assert!(
        bodies["response_body"]
            .as_str()
            .unwrap()
            .contains("embedding")
    );
}

#[tokio::test]
async fn auxiliary_json_routes_use_the_selected_model_before_rewriting() {
    let captured = Arc::new(Mutex::new(Vec::<Value>::new()));
    let captured_upstream = captured.clone();
    let handler = any(move |axum::Json(body): axum::Json<Value>| {
        let captured = captured_upstream.clone();
        async move {
            captured.lock().unwrap().push(body);
            axum::Json(json!({"data":[],"usage":{"prompt_tokens":1,"total_tokens":1}}))
        }
    });
    let upstream = serve(Router::new().fallback(handler)).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("aux-model.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "selected".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["embed-selected".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: sepia_gateway::rewrite::RewriteConfig {
                    param_replace: vec![sepia_gateway::rewrite::ParamReplaceRule {
                        field: "model".into(),
                        pattern: "^embed-selected$".into(),
                        replacement: "embed-wire".into(),
                    }],
                    ..Default::default()
                },
            },
            "upstream",
            &[("upstream".into(), vec!["embed-selected".into()])],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "embed-selected".into())]).await;
    let key = client_key(&store, vec!["embed-selected".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    for model in ["aux-route", "another-model"] {
        let response = client
            .post(format!("http://{address}/v1/embeddings"))
            .bearer_auth(&key)
            .json(&json!({"model":model,"input":["kept"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }
    let captured = captured.lock().unwrap();
    assert_eq!(captured.len(), 2);
    for body in captured.iter() {
        assert_eq!(body["model"], "embed-wire");
        assert_eq!(body["input"], json!(["kept"]));
    }
}

#[tokio::test]
async fn auxiliary_rate_limit_rotates_keys_within_the_attempt_budget() {
    for (limit, expected) in [(1, 503), (2, 200)] {
        let (upstream, hits) = upstream().await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("rate.db"))
            .await
            .unwrap();
        let keys = KeyStore::testing();
        let provider = store
            .create_provider(
                NewProvider {
                    name: "aux".into(),
                    protocol: ProviderProtocol::OpenAI,
                    endpoint: format!("http://{upstream}"),
                    models: vec!["rerank-model".into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                "rate-limited",
                &[],
                &keys,
            )
            .await
            .unwrap();
        store
            .add_provider_key(provider.id, "good-key", None, None, &keys)
            .await
            .unwrap();
        default_route(&store, vec![(provider.id, "rerank-model".into())]).await;
        store
            .set_setting("max_attempts", &json!(limit))
            .await
            .unwrap();
        let key = client_key(&store, vec!["*".into()]).await;
        let address = serve(app(AppState::for_testing(store.clone()).await)).await;
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/rerank"))
            .bearer_auth(key)
            .json(&json!({"model":"rerank-model","query":"q","documents":["a"]}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected);
        let attempts = hits.0.lock().unwrap();
        assert_eq!(attempts.len(), limit);
        assert_eq!(attempts[0].1, "Bearer rate-limited");
        if limit == 2 {
            assert_eq!(attempts[1].1, "Bearer good-key");
        }
    }
}

#[tokio::test]
async fn auxiliary_failover_rotates_keys_and_skips_non_openai() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("failover.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let anthropic = store
        .create_provider(
            NewProvider {
                name: "anthropic".into(),
                protocol: ProviderProtocol::Anthropic,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["claude".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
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
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["rerank-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "bad-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let cooled = store.provider_keys(bad.id).await.unwrap()[0].id;
    store
        .add_provider_key(bad.id, "bad-auth", None, None, &keys)
        .await
        .unwrap();
    let good = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["rerank-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(
        &store,
        vec![
            (anthropic.id, "rerank-model".into()),
            (bad.id, "rerank-model".into()),
            (good.id, "rerank-model".into()),
        ],
    )
    .await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    store.set_setting("max_attempts", &json!(2)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state
        .key_health
        .lock()
        .await
        .cooldowns
        .insert(cooled, chrono::Utc::now() + chrono::Duration::seconds(60));
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}/v1/rerank"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"rerank-model","query":"q","documents":["a"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["results"][0]["relevance_score"], 0.9);
    let paths = hits.0.lock().unwrap().clone();
    // Anthropic candidate is skipped without a call; the bad key gets one
    // real 401 before failover reaches the good provider.
    assert_eq!(paths.len(), 2);
    assert_eq!(paths[0], ("/v1/rerank".into(), "Bearer bad-auth".into()));
    assert_eq!(paths[1], ("/v1/rerank".into(), "Bearer good-key".into()));
}

mod truncated_2xx {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    async fn truncated_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let hits = posts.clone();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
                }
                assert!(headers.starts_with("POST "));
                // Drain the POST so the only failure is EOF inside the 200 body.
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .unwrap()
                    .1
                    .trim()
                    .parse::<usize>()
                    .unwrap();
                stream.read_exact(&mut vec![0; length]).await.unwrap();
                hits.fetch_add(1, Ordering::SeqCst);
                let reply = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{";
                stream.get_mut().write_all(reply).await.unwrap();
                stream.get_mut().shutdown().await.unwrap();
            }
        });
        (address, posts)
    }

    // `task` names the creating endpoints (/v1/videos, /suno/submit/*): a
    // 2xx whose body is interrupted may already be a billable upstream task,
    // and since PR #453 an ordinary request no longer fails over either —
    // the upstream answered 2xx, so a retry would repeat billable work.
    async fn check(path: &str, model: &str, body: Value, task: bool) {
        let expected_status = 502u16;
        let interrupted = if task {
            "upstream task response body was interrupted; task may already exist"
        } else {
            "upstream response body was interrupted"
        };
        let (a, a_hits) = truncated_upstream().await;
        let (b, b_hits) = upstream().await;
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("truncated.db");
        let store = Store::connect(&db).await.unwrap();
        let keys = KeyStore::testing();
        let mut candidates = Vec::new();
        for (name, endpoint) in [("truncated", a), ("healthy", b)] {
            let provider = store
                .create_provider(
                    NewProvider {
                        name: name.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: format!("http://{endpoint}/v1"),
                        models: vec![model.into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    "good-key",
                    &[],
                    &keys,
                )
                .await
                .unwrap();
            candidates.push((provider.id, model.into()));
        }
        default_route(&store, candidates).await;
        store.set_setting("max_attempts", &json!(2)).await.unwrap();
        let plaintext = client_key(&store, vec!["*".into()]).await;
        let address = serve(app(AppState::for_testing(store.clone()).await)).await;
        let response = reqwest::Client::new()
            .post(format!("http://{address}{path}"))
            .bearer_auth(plaintext)
            .json(&body)
            .send()
            .await
            .unwrap();

        assert_eq!(a_hits.load(Ordering::SeqCst), 1);
        assert_eq!(b_hits.0.lock().unwrap().len(), 0);
        assert_eq!(response.status(), expected_status);
        let body: Value = response.json().await.unwrap();
        let requests = store.requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let attempts = store.attempts(&requests[0].id).await.unwrap();
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].error.as_deref(), Some(interrupted));
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", db.display()))
            .await
            .unwrap();
        let reserved: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM quota_reservations")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(reserved, 0);
        assert_eq!(body["error"]["message"].as_str().unwrap(), interrupted);
        assert_eq!(requests[0].status, "failed");
        assert_eq!(attempts[0].status, "failed");
        let usage: (i64, i64, i64) = sqlx::query_as(
            "SELECT SUM(requests), SUM(tokens), SUM(amount_micros) FROM quota_usage",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(usage, (1, 0, 0));
    }

    #[tokio::test]
    async fn videos_are_not_resubmitted() {
        check(
            "/v1/videos",
            "sora-2",
            json!({"model":"sora-2","prompt":"a cat"}),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn video_generations_are_not_resubmitted() {
        check(
            "/v1/video/generations",
            "sora-2",
            json!({"model":"sora-2","prompt":"a cat"}),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn suno_is_not_resubmitted() {
        check(
            "/suno/submit/music",
            "suno_music",
            json!({"prompt":"a song","mv":"chirp-v4"}),
            true,
        )
        .await;
    }

    #[tokio::test]
    async fn embeddings_do_not_repeat_a_completed_2xx_upstream() {
        check(
            "/v1/embeddings",
            "text-embedding-3-small",
            json!({"model":"text-embedding-3-small","input":"hi"}),
            false,
        )
        .await;
    }
}

mod stalled_submission {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    // Reads the whole POST — so the upstream has received the submission —
    // counts it, then never answers.
    async fn stalled_upstream() -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let posts = Arc::new(AtomicUsize::new(0));
        let hits = posts.clone();
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(socket);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
                }
                let length = headers
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .unwrap()
                    .1
                    .trim()
                    .parse::<usize>()
                    .unwrap();
                stream.read_exact(&mut vec![0; length]).await.unwrap();
                hits.fetch_add(1, Ordering::SeqCst);
                std::future::pending::<()>().await;
            }
        });
        (address, posts)
    }

    struct RestoreTimeout(u64);

    impl Drop for RestoreTimeout {
        fn drop(&mut self) {
            sepia_gateway::auxiliary::set_attempt_timeout_for_tests(self.0);
        }
    }

    // A submission the upstream accepted but never answered within the attempt
    // budget may already be a billable task. Replaying it (next key, next
    // candidate, the unlimited 5 s rounds) would create a second one, so the
    // gateway answers `upstream_outcome_unknown` after exactly one POST.
    // Idempotent requests keep failing over as before.
    #[tokio::test]
    async fn an_accepted_submission_is_not_replayed_after_a_transport_timeout() {
        let previous = sepia_gateway::auxiliary::set_attempt_timeout_for_tests(2);
        let _restore = RestoreTimeout(previous);
        for (path, model, body, submission) in [
            (
                "/v1/videos",
                "sora-2",
                json!({"model":"sora-2","prompt":"a cat"}),
                true,
            ),
            (
                "/v1/images/generations",
                "gpt-image-1",
                json!({"model":"gpt-image-1","prompt":"a cat"}),
                true,
            ),
            (
                "/v1/embeddings",
                "text-embedding-3-small",
                json!({"model":"text-embedding-3-small","input":"hi"}),
                false,
            ),
        ] {
            let (stalled, stalled_hits) = stalled_upstream().await;
            let (healthy, healthy_hits) = upstream().await;
            let directory = tempfile::tempdir().unwrap();
            let store = Store::connect(&directory.path().join("stalled.db"))
                .await
                .unwrap();
            let keys = KeyStore::testing();
            let mut candidates = Vec::new();
            for (name, endpoint) in [("stalled", stalled), ("healthy", healthy)] {
                let provider = store
                    .create_provider(
                        NewProvider {
                            name: name.into(),
                            protocol: ProviderProtocol::OpenAI,
                            endpoint: format!("http://{endpoint}/v1"),
                            models: vec![model.into()],
                            plugin_id: None,
                            mode: "single".into(),
                            rewrite: Default::default(),
                        },
                        "good-key",
                        &[],
                        &keys,
                    )
                    .await
                    .unwrap();
                candidates.push((provider.id, model.into()));
            }
            default_route(&store, candidates).await;
            // Unlimited: without the fix the gateway would replay every 5 s.
            store.set_setting("max_attempts", &json!(0)).await.unwrap();
            let plaintext = client_key(&store, vec!["*".into()]).await;
            let address = serve(app(AppState::for_testing(store.clone()).await)).await;
            let response = reqwest::Client::new()
                .post(format!("http://{address}{path}"))
                .bearer_auth(&plaintext)
                .json(&body)
                .send()
                .await
                .unwrap();

            assert_eq!(
                stalled_hits.load(Ordering::SeqCst),
                1,
                "{path}: the stalled upstream sees one POST"
            );
            let healthy_paths: Vec<String> = healthy_hits
                .0
                .lock()
                .unwrap()
                .iter()
                .map(|hit| hit.0.clone())
                .collect();
            assert_eq!(
                healthy_paths,
                if submission {
                    Vec::new()
                } else {
                    vec!["/v1/embeddings".to_owned()]
                },
                "{path}"
            );
            let requests = store.requests().await.unwrap();
            assert_eq!(requests.len(), 1);
            let attempts = store.attempts(&requests[0].id).await.unwrap();
            assert_eq!(attempts.len(), if submission { 1 } else { 2 }, "{path}");
            if submission {
                assert_eq!(response.status(), 502, "{path}");
                assert_eq!(response.headers()["x-should-retry"], "false", "{path}");
                let body: Value = response.json().await.unwrap();
                assert_eq!(body["error"]["code"], "upstream_outcome_unknown", "{path}");
                assert_eq!(
                    body["error"]["message"],
                    "upstream outcome unknown; the task may already exist",
                    "{path}"
                );
                assert_eq!(requests[0].status, "failed");
                assert_eq!(attempts[0].status, "failed");
                assert_eq!(
                    attempts[0].error.as_deref(),
                    Some("upstream outcome unknown; the task may already exist")
                );
            } else {
                // The timed-out attempt is recorded as a retry, then the next
                // candidate serves the request.
                assert_eq!(response.status(), 200, "{path}");
                assert_eq!(requests[0].status, "success");
                assert_eq!(attempts[0].status, "retry");
                assert_eq!(attempts[0].error.as_deref(), Some("upstream timed out"));
                assert_eq!(attempts[1].status, "success");
            }
        }
    }
}

#[tokio::test]
async fn terminal_upstream_error_passes_through_verbatim() {
    let (upstream, _hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("terminal.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["strict-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "strict-model".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;

    let response = client
        .post(format!("http://{address}/v1/moderations"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"strict-model","input":"x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body, json!({"error":{"message":"bad input"}}));
    let requests: Value = client
        .get(format!("http://{address}/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(requests[0]["status"], "failed");
}

#[tokio::test]
async fn multipart_uploads_only_forward_model_and_file_after_clean_eof() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("multipart.db");
    let store = Store::connect(&path).await.unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["whisper-1".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "whisper-1".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let client = reqwest::Client::new();

    let audio = ("file", "clip.wav", "audio/wav", "FAKEAUDIO");
    let image = ("image", "edit.png", "image/png", "FAKEIMAGE");
    let routes = [
        ("audio/transcriptions", audio),
        ("audio/translations", audio),
        ("images/edits", image),
    ];
    let post = |route: &str| {
        client
            .post(format!("http://{address}/v1/{route}"))
            .bearer_auth(&plaintext)
    };
    let router = sepia_gateway::auxiliary::router().with_state(state);
    for (route, (name, file, mime, data)) in routes {
        let fields = format!(
            "--upload\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\naux-route\
             \r\n--upload\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{file}\"\
             \r\nContent-Type: {mime}\r\n\r\n{data}"
        );
        multipart::assert_rejections(
            router.clone(),
            post(route),
            fields.into_bytes(),
            "model is required",
        )
        .await;
    }
    assert!(hits.0.lock().unwrap().is_empty());
    assert!(store.requests().await.unwrap().is_empty());
    let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    let attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attempts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);

    for (index, (route, (name, file, mime, data))) in routes.into_iter().enumerate() {
        let form = reqwest::multipart::Form::new()
            .text("model", "aux-route")
            .part(
                name,
                reqwest::multipart::Part::bytes(data.as_bytes())
                    .file_name(file)
                    .mime_str(mime)
                    .unwrap(),
            );
        let response = post(route).multipart(form).send().await.unwrap();
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["text"], "hello");
        let calls = hits.0.lock().unwrap();
        assert_eq!(calls.len(), index + 1);
        assert_eq!(calls[index].0, format!("/v1/{route}"));
    }
}

#[tokio::test]
async fn speech_returns_binary_verbatim() {
    let (upstream, _hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("speech.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["tts-1".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "tts-1", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "tts-1".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}/v1/audio/speech"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"tts-1","input":"hello","voice":"alloy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "audio/mpeg"
    );
    assert_eq!(
        response.bytes().await.unwrap().as_ref(),
        &[0x49, 0x44, 0x33, 0x04]
    );
    // The reply is settled when its body ends, which can land just after the
    // client has read the last byte.
    let requests = settle(&store).await;
    assert_eq!(requests[0].status, "success");
    // A binary body carries no usage: the request settles for zero tokens.
    assert_eq!(requests[0].input_tokens, 0);
    assert_eq!(requests[0].output_tokens, 0);
    assert_eq!(requests[0].cost_micros, 0);
}

/// Waits until the single request of a test has left its in-flight status.
async fn settle(store: &Store) -> Vec<sepia_gateway::observability::RequestRecord> {
    for _ in 0..100 {
        let requests = store.requests().await.unwrap();
        if requests[0].status != "pending" && requests[0].status != "routing" {
            return requests;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("the request never settled");
}

#[tokio::test]
async fn interrupted_binary_body_is_a_failed_attempt() {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    // The upstream declares a longer body than it sends: the client keeps the
    // bytes it got, and the record names the interrupted transfer.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(socket);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            }
            let length = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            stream.read_exact(&mut vec![0; length]).await.unwrap();
            let reply = b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 8\r\nConnection: close\r\n\r\nID3";
            stream.get_mut().write_all(reply).await.unwrap();
            stream.get_mut().shutdown().await.unwrap();
        }
    });
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("truncated-binary.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "clipped".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["tts-1".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .set_model_price(provider.id, "tts-1", 1_000_000, 2_000_000, 0, 0)
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "tts-1".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/audio/speech"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"tts-1","input":"hello","voice":"alloy"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // The truncated body must surface as a transport error, not a clean
    // end-of-body: the client keeps the bytes it got but sees the cut (#547).
    assert!(
        response.bytes().await.is_err(),
        "the truncated body must fail, not end cleanly"
    );
    let requests = settle(&store).await;
    assert_eq!(requests[0].status, "failed");
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0].error.as_deref(),
        Some("upstream response body was interrupted")
    );
}

#[tokio::test]
async fn video_task_poll_pins_submitting_channel_and_is_client_scoped() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("video.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    // First key is revoked: creation rotates to the second key, and the poll
    // must reuse exactly that key instead of restarting at the first one.
    let provider = store
        .create_provider(
            NewProvider {
                name: "video".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["sora-2".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "bad-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .add_provider_key(provider.id, "good-key", None, None, &keys)
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "sora-2".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let other = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}/v1/videos"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"sora-2","prompt":"a cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let task_id = body["id"].as_str().unwrap();
    assert_ne!(task_id, "vid-1");

    let response = client
        .get(format!("http://{address}/v1/videos/{task_id}"))
        .bearer_auth(&plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["id"], task_id);
    let paths = hits.0.lock().unwrap().clone();
    let polls: Vec<_> = paths
        .iter()
        .filter(|(path, _)| path == "/v1/videos/vid-1")
        .collect();
    assert_eq!(polls.len(), 1);
    assert_eq!(polls[0].1, "Bearer good-key");

    // Another client key cannot poll this task.
    let response = client
        .get(format!("http://{address}/v1/videos/{task_id}"))
        .bearer_auth(&other)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn suno_submit_and_fetch_use_suno_paths() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("suno.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "suno".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["suno_music".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "suno_music".into())]).await;
    let other = client_key(&store, vec!["suno_music".into()]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}/suno/submit/music"))
        .bearer_auth(&plaintext)
        .json(&json!({"prompt":"a song","mv":"chirp-v4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let task_id = body["data"].as_str().unwrap();
    assert_ne!(task_id, "song-1");

    let response = client
        .post(format!("http://{address}/suno/fetch"))
        .bearer_auth(&plaintext)
        .json(&json!({"ids":[task_id]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"][0]["status"], "SUCCESS");
    assert_eq!(body["data"][0]["task_id"], task_id);
    assert_eq!(body["data"][0]["data"][0]["id"], "clip-1");
    let allowed_batch_hits = hits.0.lock().unwrap().len();
    for ids in [json!([task_id]), json!(["missing", task_id])] {
        let denied = client
            .post(format!("http://{address}/suno/fetch"))
            .bearer_auth(&other)
            .json(&json!({"ids":ids}))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), 404);
    }
    let mixed = client
        .post(format!("http://{address}/suno/fetch"))
        .bearer_auth(&plaintext)
        .json(&json!({"ids":[task_id, "missing"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(mixed.status(), 404);
    for ids in [json!([]), json!([123]), json!("song-1")] {
        let invalid = client
            .post(format!("http://{address}/suno/fetch"))
            .bearer_auth(&plaintext)
            .json(&json!({"ids":ids}))
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), 400);
    }
    assert_eq!(hits.0.lock().unwrap().len(), allowed_batch_hits);
    let connection = sqlx::SqlitePool::connect(&format!(
        "sqlite://{}",
        directory.path().join("suno.db").display()
    ))
    .await
    .unwrap();
    sqlx::query("INSERT INTO auxiliary_tasks (task_id, client_key_id, provider_id, provider_key_id, kind, model, created_at) SELECT 'other-channel', client_key_id, provider_id, NULL, kind, model, created_at FROM auxiliary_tasks WHERE task_id = ?")
        .bind(task_id).execute(&connection).await.unwrap();
    let cross_channel = client
        .post(format!("http://{address}/suno/fetch"))
        .bearer_auth(&plaintext)
        .json(&json!({"ids":[task_id, "other-channel"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(cross_channel.status(), 400);
    assert_eq!(hits.0.lock().unwrap().len(), allowed_batch_hits);

    let response = client
        .get(format!("http://{address}/suno/fetch/{task_id}"))
        .bearer_auth(&plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"]["task_id"], task_id);

    let paths = hits.0.lock().unwrap().clone();
    let names: Vec<_> = paths.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(
        names,
        vec!["/suno/submit/music", "/suno/fetch", "/suno/fetch/song-1"]
    );
}

#[tokio::test]
async fn suno_actions_are_single_path_segments() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("suno-action.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "suno".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["suno_music".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "suno_music".into())]).await;
    let key = client_key(&store, vec!["suno_music".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    for action in [
        "music%2Fextra",
        "music%5Cextra",
        "music%3Fextra",
        "music%23extra",
        "music%0Aextra",
        "music.name",
    ] {
        let response = client
            .post(format!("http://{address}/suno/submit/{action}"))
            .bearer_auth(&key)
            .json(&json!({"prompt":"local validation"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "{action}");
    }
    assert!(hits.0.lock().unwrap().is_empty());
    let response = client
        .post(format!("http://{address}/suno/submit/music"))
        .bearer_auth(&key)
        .json(&json!({"prompt":"local validation"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(hits.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn model_scope_denies_auxiliary_requests() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("scope.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["text-embedding-3-small".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "text-embedding-3-small".into())]).await;
    let plaintext = client_key(&store, vec!["gpt-*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;

    let response = client
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"text-embedding-3-small","input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    assert!(hits.0.lock().unwrap().is_empty());
    let requests: Value = client
        .get(format!("http://{address}/api/v1/requests"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(requests[0]["status"], "denied");
}

#[tokio::test]
async fn search_aliases_forward_to_their_upstream_paths() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("search.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "search".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["search-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "search-model".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    for (client_path, upstream_path, marker) in [
        ("/v1/search", "/v1/search", "result"),
        ("/v1/alpha/search", "/v1/alpha/search", "alpha"),
        ("/v1/tools/search", "/v1/tools/search", "result"),
        ("/v1/tools/fetch", "/v1/tools/fetch", "fetched page"),
    ] {
        let response = client
            .post(format!("http://{address}{client_path}"))
            .bearer_auth(&plaintext)
            .json(&json!({"model":"search-model","query":"sepia"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{client_path}");
        let text = response.text().await.unwrap();
        assert!(text.contains(marker), "{client_path}: {text}");
        assert!(
            hits.0
                .lock()
                .unwrap()
                .iter()
                .any(|(path, _)| path == upstream_path),
            "upstream must receive {upstream_path}"
        );
    }
}

#[tokio::test]
async fn video_generations_poll_pins_submitting_channel() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("videogen.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "videogen".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["sora-2".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "sora-2".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let other = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("http://{address}/v1/video/generations"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"sora-2","prompt":"a cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let task_id = body["task_id"].as_str().unwrap();
    assert_ne!(task_id, "gen-1");

    let response = client
        .get(format!("http://{address}/v1/video/generations/{task_id}"))
        .bearer_auth(&plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "completed");
    assert_eq!(body["task_id"], task_id);
    assert!(
        hits.0
            .lock()
            .unwrap()
            .iter()
            .any(|(path, _)| path == "/v1/video/generations/gen-1")
    );

    let response = client
        .get(format!("http://{address}/v1/video/generations/{task_id}"))
        .bearer_auth(&other)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn pinned_poll_stays_bounded_when_the_gateway_budget_is_unlimited() {
    // First call (the submit) succeeds and records the task; every later call
    // (the pinned poll) fails with 500.
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = calls.clone();
    let upstream = serve(Router::new().fallback(any(move || {
        let counting = counting.clone();
        async move {
            if counting.fetch_add(1, Ordering::SeqCst) == 0 {
                axum::Json(json!({"id":"vid-1","status":"queued"})).into_response()
            } else {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    "always failing",
                )
                    .into_response()
            }
        }
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("bounded-poll.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "flaky".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["sora-2".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "sora-2".into())]).await;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let state = AppState::for_testing(store.clone()).await;
    let _ = state.snapshots.refresh(&store).await;
    let address = serve(app(state)).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{address}/v1/videos"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"sora-2","prompt":"a cat"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let task_id = body["id"].as_str().unwrap();
    let before = calls.load(Ordering::SeqCst);
    let started = Instant::now();
    let response = client
        .get(format!("http://{address}/v1/videos/{task_id}"))
        .bearer_auth(&plaintext)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    // One bounded pass — never the unlimited round loop (which would keep
    // polling every 5 s forever against the always-500 upstream).
    assert_eq!(calls.load(Ordering::SeqCst) - before, 1);
    assert!(started.elapsed() < Duration::from_secs(5));
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "retry");
}

// Auxiliary forwarding accepts the raw host too: the /v1 prefix is added by
// the gateway, and Suno paths stay version-less.
#[tokio::test]
async fn auxiliary_accepts_raw_host_endpoints() {
    let (upstream, hits) = upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("raw-aux.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "raw-aux".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}"),
                models: vec!["upstream-model".into(), "suno_music".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(
        &store,
        vec![
            (provider.id, "upstream-model".into()),
            (provider.id, "suno_music".into()),
        ],
    )
    .await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let response = client
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"upstream-model","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let response = client
        .post(format!("http://{address}/suno/submit/music"))
        .bearer_auth(&plaintext)
        .json(&json!({"prompt":"a song","mv":"chirp-v4"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let paths = hits.0.lock().unwrap().clone();
    let names: Vec<&str> = paths.iter().map(|(path, _)| path.as_str()).collect();
    assert_eq!(names, vec!["/v1/embeddings", "/suno/submit/music"]);
}

/// A direct upstream's own 407 must pass through verbatim (the original
/// auxiliary contract); only a pool-entry 407 rotates nodes. The gate must
/// never globalize 407 retry to direct connections.
#[tokio::test]
async fn direct_upstream_407_passes_through_verbatim() {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().path().to_string(), String::new()));
            (
                axum::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                axum::Json(json!({"error":{"message":"proxy auth required"}})),
            )
                .into_response()
        },
    );
    let upstream = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("direct407.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "p407".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "upstream-model".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    store.set_setting("max_attempts", &json!(4)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"upstream-model","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 407, "direct 407 passes through verbatim");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body, json!({"error":{"message":"proxy auth required"}}));
    // Exactly one upstream call: a direct 407 is terminal, never retried.
    assert_eq!(hits.0.lock().unwrap().len(), 1);
}

/// M1 (auxiliary): unlimited mode must terminate when a whole round produced
/// only NON-retryable outcomes (404/405/501 on every candidate/address). The
/// per-round retryable flag breaks the outer loop instead of sleeping 5 s and
/// repeating forever against an upstream that can never serve the path.
#[tokio::test]
async fn unlimited_auxiliary_terminates_on_an_all_unsupported_round() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counting = calls.clone();
    let upstream = serve(Router::new().fallback(any(move || {
        let counting = counting.clone();
        async move {
            counting.fetch_add(1, Ordering::SeqCst);
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(json!({"error":{"message":"no such endpoint"}})),
            )
                .into_response()
        }
    })))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("aux-unsupported.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "gone".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["embed-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    default_route(&store, vec![(provider.id, "embed-model".into())]).await;
    let plaintext = client_key(&store, vec!["*".into()]).await;
    store.set_setting("max_attempts", &json!(0)).await.unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.snapshots.refresh(&store).await.unwrap();
    let address = serve(app(state)).await;
    let started = Instant::now();
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"embed-model","input":"hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    // One round only: a single candidate/address 404, then the terminal break
    // — never the 5 s inter-round sleep of unlimited retry.
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "an all-unsupported round must terminate immediately, took {:?}",
        started.elapsed()
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "one attempt, no repeat round"
    );
    let requests = store.requests().await.unwrap();
    let attempts = store.attempts(&requests[0].id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].status, "retry");
    assert_eq!(requests[0].status, "failed");
}

mod privacy {
    use super::*;
    use axum::http::StatusCode;
    use sepia_gateway::observability::RequestRecord;

    struct Observed {
        response: reqwest::Response,
        sent: Vec<String>,
        record: RequestRecord,
        bodies: Option<(String, Option<String>)>,
    }

    async fn send(
        action: Option<&str>,
        log: bool,
        path: &str,
        body: &str,
        replies: &[u16],
    ) -> Observed {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let replies = replies.to_vec();
        let observed = sent.clone();
        let binary = path == "audio/speech";
        let upstream = serve(Router::new().fallback(move |body: String| {
            let mut calls = observed.lock().unwrap();
            let status = StatusCode::from_u16(replies[calls.len()]).unwrap();
            calls.push(body.clone());
            async move {
                if binary {
                    return vec![1_u8, 2, 3].into_response();
                }
                let value: Value = serde_json::from_str(&body).unwrap();
                (status, axum::Json(json!({"message":value["input"]}))).into_response()
            }
        }))
        .await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("privacy.db"))
            .await
            .unwrap();
        let mut candidates = Vec::new();
        for model in ["vector", "fallback"] {
            let provider = store
                .create_provider(
                    NewProvider {
                        name: model.into(),
                        protocol: ProviderProtocol::OpenAI,
                        endpoint: format!("http://{upstream}/v1"),
                        models: vec![model.into()],
                        plugin_id: None,
                        mode: "single".into(),
                        rewrite: Default::default(),
                    },
                    &uuid::Uuid::new_v4().to_string(),
                    &[],
                    &KeyStore::testing(),
                )
                .await
                .unwrap();
            candidates.push((provider.id, model.into()));
        }
        default_route(&store, candidates).await;
        store
            .set_settings_batch(&std::collections::HashMap::from([
                ("privacy_enabled".into(), json!(action.is_some())),
                ("privacy_action".into(), json!(action.unwrap_or("redact"))),
                ("privacy_kinds".into(), json!(["email", "account"])),
                (
                    "privacy_custom_rules".into(),
                    json!([
                        {"kind":"email","pattern":"marigold"},
                        {"kind":"account","pattern":"^(4242[.]00|7{30})$"}
                    ]),
                ),
                ("log_bodies".into(), json!(log)),
                ("max_attempts".into(), json!(2)),
            ]))
            .await
            .unwrap();
        let client = client_key(&store, vec!["vector".into()]).await;
        let address = serve(app(AppState::for_testing(store.clone()).await)).await;
        let response = reqwest::Client::new()
            .post(format!("http://{address}/v1/{path}"))
            .bearer_auth(client)
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        let mut requests = store.requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let record = requests.pop().unwrap();
        let bodies = store.request_bodies(&record.id).await.unwrap();
        let sent = sent.lock().unwrap().clone();
        Observed {
            response,
            sent,
            record,
            bodies,
        }
    }

    const INPUT: &str = r#"{ "model": "vector", "input": "marigold" }"#;

    #[tokio::test]
    async fn block_precedes_body_logging_and_attempts() {
        let result = send(Some("block"), true, "embeddings", INPUT, &[200]).await;
        assert_eq!(result.response.status(), 400);
        assert!(!result.response.text().await.unwrap().contains("marigold"));
        assert_eq!(result.record.status, "denied");
        assert_eq!(
            result.record.privacy,
            Some(json!({"decision":"block","findings":{"email":1}}))
        );
        assert!(result.sent.is_empty());
        assert!(result.bodies.is_none());
    }

    #[tokio::test]
    async fn ambiguous_json_cannot_forward_or_log_uninspected_fields() {
        let body = r#"{"model":"vector","input":[{"text":"marigold","te\u0078t":"other"}]}"#;
        for action in ["warn", "block", "redact"] {
            let result = send(Some(action), true, "embeddings", body, &[200]).await;
            assert_eq!(result.response.status(), 400);
            assert!(result.record.privacy.is_none());
            assert!(result.sent.is_empty());
            assert!(result.bodies.is_none());
        }
        let result = send(None, true, "embeddings", body, &[200]).await;
        assert_eq!(result.response.status(), 200);
        assert!(result.record.privacy.is_none());
        assert_eq!(result.sent, [body]);
        assert_eq!(result.bodies.unwrap().0, body);
    }

    #[tokio::test]
    async fn original_numbers_are_checked_before_logging_and_forwarding() {
        for body in [
            r#"{"model":"vector","input":[1],"metadata":{"input":4242.00}}"#,
            r#"{"model":"vector","input":["text",777777777777777777777777777777]}"#,
        ] {
            let result = send(Some("warn"), true, "embeddings", body, &[200]).await;
            assert_eq!(result.response.status(), 200);
            assert_eq!(
                result.response.headers()["x-sepia-privacy-warning"],
                "accountx1"
            );
            assert_eq!(
                result.record.privacy,
                Some(json!({"decision":"warn","findings":{"account":1}}))
            );
            assert_eq!(result.sent, [body]);
            assert!(result.bodies.is_none());

            for action in ["block", "redact"] {
                let result = send(Some(action), true, "embeddings", body, &[200]).await;
                assert_eq!(result.response.status(), 400);
                assert_eq!(
                    result.record.privacy,
                    Some(json!({"decision":"block","findings":{"account":1}}))
                );
                assert!(result.sent.is_empty());
                assert!(result.bodies.is_none());
            }
        }
    }

    #[tokio::test]
    async fn redact_once_before_logging_model_rewrite_and_failover() {
        let result = send(Some("redact"), true, "embeddings", INPUT, &[500, 200]).await;
        assert_eq!(result.response.status(), 200);
        assert_eq!(
            result.record.privacy,
            Some(json!({"decision":"redact","findings":{"email":1}}))
        );
        let (logged, reply) = result.bodies.unwrap();
        assert!(!logged.contains("marigold"));
        let checked: Value = serde_json::from_str(&logged).unwrap();
        assert_eq!(checked["model"], "vector");
        assert!(checked["input"].as_str().unwrap().starts_with("<email_"));
        assert_eq!(result.sent.len(), 2);
        for (body, model) in result.sent.iter().zip(["vector", "fallback"]) {
            let value: Value = serde_json::from_str(body).unwrap();
            assert_eq!(value["model"], model);
            assert_eq!(value["input"], checked["input"]);
        }
        let reply: Value = serde_json::from_str(&reply.unwrap()).unwrap();
        assert_eq!(reply["message"], checked["input"]);
        assert_eq!(result.response.json::<Value>().await.unwrap(), reply);
    }

    #[tokio::test]
    async fn redact_before_truncating_the_request_log() {
        let body = json!({"model":"vector","input":format!("marigold {}", "a".repeat(1024*1024))});
        let result = send(
            Some("redact"),
            true,
            "embeddings",
            &body.to_string(),
            &[200],
        )
        .await;
        assert_eq!(result.response.status(), 200);
        let (logged, _) = result.bodies.unwrap();
        assert!(logged.contains("[truncated"));
        assert!(logged.contains("<email_"));
        assert!(!logged.contains("marigold"));
        assert!(result.sent[0].len() > logged.len());
        assert!(!result.sent[0].contains("marigold"));
    }

    #[tokio::test]
    async fn warn_keeps_input_and_header_but_omits_echoes_from_logs() {
        for (path, replies, status) in [
            ("embeddings", &[200][..], 200),
            ("audio/speech", &[200][..], 200),
            ("embeddings", &[400][..], 400),
            ("embeddings", &[500, 500][..], 503),
        ] {
            let result = send(Some("warn"), true, path, INPUT, replies).await;
            assert_eq!(result.response.status(), status);
            assert_eq!(
                result.response.headers()["x-sepia-privacy-warning"],
                "emailx1"
            );
            assert_eq!(
                result.record.privacy,
                Some(json!({"decision":"warn","findings":{"email":1}}))
            );
            assert!(result.bodies.is_none());
            assert!(
                result
                    .record
                    .errors
                    .iter()
                    .all(|error| !error.contains("marigold"))
            );
            assert_eq!(result.sent.len(), replies.len());
            for body in result.sent {
                let value: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(value["input"], "marigold");
            }
        }
    }

    #[tokio::test]
    async fn logging_and_privacy_switches_are_independent() {
        for (action, input) in [
            (None, INPUT),
            (Some("redact"), r#"{ "model":"vector", "input":[1,2] }"#),
            (
                Some("redact"),
                r#"{ "model":"vector", "in\u0070ut" : [[4242.00]] }"#,
            ),
            (Some("redact"), r#"{ "model":"vector", "input":"a\":b" }"#),
        ] {
            let result = send(action, true, "embeddings", input, &[200]).await;
            assert_eq!(result.response.status(), 200);
            assert!(result.record.privacy.is_none());
            assert_eq!(result.bodies.unwrap().0, input);
            assert_eq!(result.sent, [input]);
        }
        let result = send(Some("redact"), false, "embeddings", INPUT, &[200]).await;
        assert_eq!(result.response.status(), 200);
        assert!(!result.sent[0].contains("marigold"));
        assert!(result.bodies.is_none());
    }
}
