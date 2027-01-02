use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    rewrite::{HeaderRule, ParamDefaultRule, ParamReplaceRule, PromptReplaceRule, RewriteConfig},
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<Value>>>);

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

// Echo upstream: records every request's path, selected headers and parsed body
// so tests can assert exactly what the gateway sent after rewriting.
#[axum::debug_handler(state = Captured)]
async fn echo_handler(
    State(captured): State<Captured>,
    request: axum::extract::Request,
) -> axum::response::Response {
    let path = request.uri().path().to_string();
    let user_agent = request
        .headers()
        .get("user-agent")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let x_trace = request
        .headers()
        .get("x-trace")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let origin = request
        .headers()
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let authorization = request
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = axum::body::to_bytes(request.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let value: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    captured.0.lock().unwrap().push(json!({
        "path": path,
        "user_agent": user_agent,
        "x_trace": x_trace,
        "origin": origin,
        "authorization": authorization,
        "body": value,
    }));
    if path.ends_with("/models") {
        return axum::Json(json!({"data":[{"id":"alias-real"}]})).into_response();
    }
    if path.ends_with("/embeddings") {
        return axum::Json(json!({"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.1]}],"model":value.get("model").cloned().unwrap_or(json!("")),"usage":{"prompt_tokens":1,"total_tokens":1}})).into_response();
    }
    if path.contains("generateContent") {
        return axum::Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":1}})).into_response();
    }
    let model = value.get("model").and_then(Value::as_str).unwrap_or("");
    let system = value
        .get("messages")
        .and_then(Value::as_array)
        .and_then(|messages| {
            messages
                .iter()
                .find(|message| message.get("role").and_then(Value::as_str) == Some("system"))
        })
        .and_then(|message| message.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    axum::Json(json!({"id":"chat_1","model":model,"choices":[{"index":0,"message":{"role":"assistant","content":format!("model={model} system={system}")},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).into_response()
}

async fn echo_upstream() -> (SocketAddr, Captured) {
    let captured = Captured::default();
    let handler = any(echo_handler);
    let address = serve(Router::new().fallback(handler).with_state(captured.clone())).await;
    (address, captured)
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
            name: "rw".into(),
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

#[tokio::test]
async fn inference_applies_headers_model_alias_and_system_prompt_rewrite() {
    let (upstream, captured) = echo_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("rw.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "rw".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["alias-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: RewriteConfig {
                    headers: vec![HeaderRule {
                        name: "X-Trace".into(),
                        value: "provider-trace".into(),
                    }],
                    param_replace: vec![ParamReplaceRule {
                        field: "model".into(),
                        pattern: "^alias-(.+)$".into(),
                        replacement: "real-$1".into(),
                    }],
                    prompt_replace: vec![PromptReplaceRule {
                        pattern: "SECRET".into(),
                        replacement: "PUBLIC".into(),
                    }],
                    param_defaults: vec![ParamDefaultRule {
                        field: "temperature".into(),
                        value: json!(0.3),
                    }],
                },
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "alias-model".into(),
            name: "alias-model".into(),
            description: String::new(),
            patterns: vec!["alias-model".into()],
            provider_id: provider.id,
            model: "alias-model".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "alias-model".into())],
            rewrite: RewriteConfig {
                headers: vec![HeaderRule {
                    name: "x-trace".into(),
                    value: "route-trace".into(),
                }],
                ..Default::default()
            },
        })
        .await
        .unwrap();
    let plaintext = client_key(&store, vec!["alias-model".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;

    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"alias-model","messages":[{"role":"system","content":"keep SECRET safe"},{"role":"user","content":"SECRET user text"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    // The outbound model is rewritten, the system prompt is rewritten, and the
    // user message is untouched. The reply echoes what the upstream received.
    let content = body["choices"][0]["message"]["content"].as_str().unwrap();
    assert!(
        content.contains("model=real-model"),
        "outbound model rewritten: {content}"
    );
    assert!(
        content.contains("system=keep PUBLIC safe"),
        "system rewritten: {content}"
    );

    let seen = captured.0.lock().unwrap();
    let chat = seen
        .iter()
        .find(|hit| hit["path"].as_str().unwrap().ends_with("/chat/completions"))
        .unwrap();
    assert_eq!(chat["body"]["model"], "real-model");
    assert_eq!(
        chat["body"]["temperature"], 0.3,
        "only-if-absent default applied"
    );
    assert_eq!(
        chat["x_trace"], "route-trace",
        "route header overrides provider"
    );
    assert_eq!(chat["authorization"], "Bearer good-key", "auth header wins");
    assert_eq!(
        chat["body"]["messages"][1]["content"], "SECRET user text",
        "user content untouched"
    );
}

#[tokio::test]
async fn route_test_probe_reports_effective_model_and_masked_headers() {
    let (upstream, _captured) = echo_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("probe.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "rw".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["alias-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: RewriteConfig {
                    headers: vec![HeaderRule {
                        name: "X-Trace".into(),
                        value: "super-secret-trace-value".into(),
                    }],
                    param_replace: vec![ParamReplaceRule {
                        field: "model".into(),
                        pattern: "^alias-(.+)$".into(),
                        replacement: "real-$1".into(),
                    }],
                    ..Default::default()
                },
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "alias-model".into(),
            name: "alias-model".into(),
            description: String::new(),
            patterns: vec!["alias-model".into()],
            provider_id: provider.id,
            model: "alias-model".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "alias-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let response = client
        .post(format!("http://{address}/api/v1/routes/{}/test", route.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let result = &body["candidates"][0]["result"];
    assert_eq!(result["ok"], true);
    assert_eq!(result["effective_model"], "real-model");
    let headers = result["headers"].as_array().unwrap();
    assert_eq!(headers[0]["name"], "X-Trace");
    assert_eq!(headers[0]["value"], "supe…", "header value masked");
}

#[tokio::test]
async fn sensitive_header_is_rejected_at_save() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("rej.db"))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    let response = client
        .post(format!("http://{address}/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({"name":"bad","protocol":"openai","endpoint":"http://127.0.0.1:9/v1","models":["m"],"secret":"sk-x","headers":[{"name":"Authorization","value":"Bearer evil"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("managed by the gateway")
    );
}

#[tokio::test]
async fn auxiliary_forwarding_applies_headers_and_raw_param_rewrite() {
    let (upstream, captured) = echo_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("aux.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "rw".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["embed-alias".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: RewriteConfig {
                    headers: vec![HeaderRule {
                        name: "X-Trace".into(),
                        value: "aux-trace".into(),
                    }],
                    param_replace: vec![ParamReplaceRule {
                        field: "model".into(),
                        pattern: "^embed-(.+)$".into(),
                        replacement: "real-$1".into(),
                    }],
                    param_defaults: vec![ParamDefaultRule {
                        field: "encoding_format".into(),
                        value: json!("float"),
                    }],
                    ..Default::default()
                },
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "embed-alias".into(),
            name: "embed-alias".into(),
            description: String::new(),
            patterns: vec!["*".into()],
            provider_id: provider.id,
            model: "embed-alias".into(),
            is_default: true,
            list_members: false,
            candidates: vec![(provider.id, "embed-alias".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let plaintext = client_key(&store, vec!["*".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/embeddings"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"embed-alias","input":"hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let seen = captured.0.lock().unwrap();
    let hit = seen
        .iter()
        .find(|hit| hit["path"].as_str().unwrap().ends_with("/embeddings"))
        .unwrap();
    assert_eq!(hit["body"]["model"], "real-alias");
    assert_eq!(hit["body"]["encoding_format"], "float");
    assert_eq!(hit["x_trace"], "aux-trace");
}

#[tokio::test]
async fn invalid_header_names_are_rejected_at_save() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("names.db"))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let (client, cookie) = admin(address, &store).await;
    for (name, expected) in [
        (" X-Spaced ", "leading or trailing spaces"),
        ("Bad Header", "is not a valid HTTP header name"),
    ] {
        let response = client
            .post(format!("http://{address}/api/v1/providers"))
            .header("cookie", &cookie)
            .json(&json!({
                "name":format!("bad-{}", expected.replace(' ', "-")),
                "protocol":"openai",
                "endpoint":"http://127.0.0.1:9/v1",
                "models":["m"],
                "secret":"sk-x",
                "headers":[{"name":name,"value":"v"}]
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "header name {name:?}");
        let body: Value = response.json().await.unwrap();
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains(expected), "{name:?}: {message}");
    }
}

#[tokio::test]
async fn gemini_upstream_url_uses_the_rewritten_model() {
    let (upstream, captured) = echo_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("gemini.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "gem".into(),
                protocol: ProviderProtocol::Gemini,
                endpoint: format!("http://{upstream}/v1beta"),
                models: vec!["alias-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: RewriteConfig {
                    param_replace: vec![ParamReplaceRule {
                        field: "model".into(),
                        pattern: "^alias-(.+)$".into(),
                        replacement: "real-$1".into(),
                    }],
                    ..Default::default()
                },
            },
            "good-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "alias-model".into(),
            name: "alias-model".into(),
            description: String::new(),
            patterns: vec!["alias-model".into()],
            provider_id: provider.id,
            model: "alias-model".into(),
            is_default: true,
            list_members: false,
            candidates: vec![(provider.id, "alias-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let plaintext = client_key(&store, vec!["alias-model".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;

    // Gemini carries the model in the URL path, never in the body, so only the
    // path rewrite proves the rule took effect upstream.
    let response = reqwest::Client::new()
        .post(format!(
            "http://{address}/v1beta/models/alias-model:generateContent"
        ))
        .header("x-goog-api-key", &plaintext)
        .json(&json!({
            "contents":[{"role":"user","parts":[{"text":"Hello"}]}],
            "generationConfig":{"maxOutputTokens":16}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["candidates"][0]["content"]["parts"][0]["text"], "ok");

    {
        let seen = captured.0.lock().unwrap();
        let hit = seen
            .iter()
            .find(|hit| hit["path"].as_str().unwrap().contains("generateContent"))
            .unwrap();
        let path = hit["path"].as_str().unwrap();
        assert!(
            path.ends_with("/v1beta/models/real-model:generateContent"),
            "rewritten Gemini path: {path}"
        );
    }
    // Key scopes, logs and quotas keep the original candidate model.
    let requests = store.requests().await.unwrap();
    let record = requests
        .iter()
        .find(|record| record.protocol == "gemini")
        .unwrap();
    assert_eq!(record.model, "alias-model");
}

// Plugin-backed providers: the host applies built-in parameter rewriting to
// the shared request BEFORE provider.fetch, so a plugin written before
// rewriting existed (the echo fixture ignores rule fields entirely) still
// forwards rewritten values. Headers reach the payload for plugins that
// build their own HTTP request.
#[tokio::test]
async fn plugin_provider_fetch_receives_host_rewritten_request() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-rw.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &store).await;
    // Install the reference plugin (echo) through the real management API.
    let manifest = json!({
        "id": "echo", "name": "Echo", "version": "1.0.0",
        "events": ["provider.fetch", "provider.models"],
        "permissions": ["provider", "kv", "log"],
        "http_origins": [], "priority": 0, "timeout_ms": 2000, "memory_mib": 16,
        "config_schema": {"type": "object"}
    });
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let options: zip::write::FileOptions<'_, ()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manifest.json", options).unwrap();
    std::io::Write::write_all(&mut zip, manifest.to_string().as_bytes()).unwrap();
    zip.start_file("plugin.wasm", options).unwrap();
    std::io::Write::write_all(&mut zip, include_bytes!("fixtures/echo.wasm")).unwrap();
    let package = zip.finish().unwrap().into_inner();
    let form = reqwest::multipart::Form::new().part(
        "package",
        reqwest::multipart::Part::bytes(package).file_name("plugin.zip"),
    );
    let installed = client
        .post(format!("{base}/api/v1/plugins/install"))
        .header("cookie", &cookie)
        .multipart(form)
        .send()
        .await
        .unwrap();
    // The installation runs as a job (issue #59); follow it to its end.
    assert_eq!(installed.status(), 202);
    let started: Value = installed.json().await.unwrap();
    let mut job = started.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while job["phase"] != "done" && job["phase"] != "failed" {
        assert!(
            std::time::Instant::now() < deadline,
            "the install job did not end: {job}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        job = client
            .get(format!("{base}/api/v1/plugins/install"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            job["started_at"], started["started_at"],
            "the newest install job is not the one this install started: {job}"
        );
    }
    assert_eq!(job["phase"], "done", "{}", job);
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "plug-rw".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "plugin://echo".into(),
                models: vec!["plugin-chat".into()],
                plugin_id: Some("echo".into()),
                mode: "single".into(),
                rewrite: RewriteConfig {
                    headers: vec![HeaderRule {
                        name: "X-Trace".into(),
                        value: "plugin-trace".into(),
                    }],
                    param_replace: vec![ParamReplaceRule {
                        field: "model".into(),
                        pattern: "^plugin-".into(),
                        replacement: "real-".into(),
                    }],
                    prompt_replace: vec![PromptReplaceRule {
                        pattern: "SECRET".into(),
                        replacement: "PUBLIC".into(),
                    }],
                    param_defaults: vec![ParamDefaultRule {
                        field: "temperature".into(),
                        value: json!(0.3),
                    }],
                },
            },
            "sk-plugin",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "plugin-chat".into(),
            name: "plugin-chat".into(),
            description: String::new(),
            patterns: vec!["plugin-chat".into()],
            provider_id: provider.id,
            model: "plugin-chat".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "plugin-chat".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store.set_route_enabled(route.id, true).await.unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let plaintext = client_key(&store, vec!["plugin-chat".into()]).await;
    // The echo fixture's provider.fetch echoes payload.model into the reply
    // body and knows nothing about rewrite rules — the rewritten model must
    // still arrive because the host rewrote the shared request itself.
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"plugin-chat","messages":[{"role":"system","content":"SECRET sys"},{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    let body: Value = chat.json().await.unwrap();
    assert_eq!(body["model"], "real-chat");
    // Logs keep the original candidate model.
    let requests = store.requests().await.unwrap();
    assert_eq!(requests[0].model, "plugin-chat");
    // The route-test probe runs the same host-side rewriting and reports the
    // effective model plus masked headers.
    let probe = client
        .post(format!("{base}/api/v1/routes/{}/test", route.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), 200);
    let body: Value = probe.json().await.unwrap();
    let result = &body["candidates"][0]["result"];
    assert_eq!(result["ok"], true);
    assert_eq!(result["effective_model"], "real-chat");
    assert_eq!(result["headers"][0]["name"], "X-Trace");
}

#[tokio::test]
async fn provider_probe_detects_broken_chat_despite_a_working_catalog() {
    // Issue #7: catalog discovery can pass while /chat/completions is broken.
    // The dedicated probe endpoint must report the real inference outcome and
    // never write request-log records.
    async fn handler(request: axum::extract::Request) -> axum::response::Response {
        let path = request.uri().path().to_string();
        if path.ends_with("/models") {
            return axum::Json(json!({"data":[{"id":"probe-model"}]})).into_response();
        }
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({"error":{"message":"chat backend down"}})),
        )
            .into_response()
    }
    let upstream = serve(Router::new().fallback(any(handler))).await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("probe.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "probe".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["probe-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "probe-key",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let gateway = serve(app(AppState::for_testing(store.clone()).await)).await;
    let base = format!("http://{gateway}");
    let (client, cookie) = admin(gateway, &store).await;
    let catalog: Value = client
        .post(format!("{base}/api/v1/providers/{}/test", provider.id))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(catalog["models"][0], "probe-model");
    let probe = client
        .post(format!("{base}/api/v1/providers/{}/probe", provider.id))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), 200);
    let body: Value = probe.json().await.unwrap();
    assert_eq!(body["model"], "probe-model");
    assert_eq!(body["result"]["ok"], false);
    let error = body["result"]["error"].as_str().unwrap();
    assert!(
        error.contains("500") && error.contains("chat backend down"),
        "probe reports the real chat failure: {error}"
    );
    assert!(
        store.requests().await.unwrap().is_empty(),
        "probes never write request-log records"
    );
    let missing = client
        .post(format!("{base}/api/v1/providers/999999/probe"))
        .header("cookie", &cookie)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);
}

#[tokio::test]
async fn persistent_responses_rewrite_system_items_in_the_native_input() {
    use axum::{Json, routing::post};
    let sent = Captured::default();
    let captured = sent.clone();
    let upstream = serve(Router::new().route(
        "/v1/responses",
        post(move |Json(body): Json<Value>| {
            captured.0.lock().unwrap().push(body.clone());
            async move {
                Json(json!({
                    "id":"resp_rw",
                    "status":"completed",
                    "output":[{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"answer"}]}],
                    "usage":{"input_tokens":2,"output_tokens":1}
                }))
            }
        }),
    ))
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("persist.db"))
        .await
        .unwrap();
    store
        .create_provider(
            NewProvider {
                name: "rw".into(),
                protocol: ProviderProtocol::OpenAIResponsesOnly,
                endpoint: format!("http://{upstream}"),
                models: vec!["upstream-model".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: RewriteConfig {
                    prompt_replace: vec![PromptReplaceRule {
                        pattern: "SECRET".into(),
                        replacement: "PUBLIC".into(),
                    }],
                    ..Default::default()
                },
            },
            "good-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "chat".into(),
            name: "chat".into(),
            description: String::new(),
            patterns: vec!["chat".into()],
            provider_id: store.providers().await.unwrap()[0].id,
            model: "upstream-model".into(),
            is_default: true,
            list_members: true,
            candidates: vec![],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let plaintext = client_key(&store, vec!["chat".into()]).await;
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let response = reqwest::Client::new()
        .post(format!("http://{address}/v1/responses"))
        .bearer_auth(&plaintext)
        .json(&json!({
            "model":"chat",
            "input":[
                {"type":"message","role":"system","content":"keep SECRET safe"},
                {"type":"message","role":"developer","content":[{"type":"input_text","text":"also SECRET here"}]},
                {"type":"message","role":"user","content":"SECRET user text"}
            ],
            "tools":[{"type":"clock"}],
            "reasoning":{"experimental":{"persistent":{"deadline":"24h"}}}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let hits = sent.0.lock().unwrap();
    let body = hits
        .first()
        .expect("the persistent request reached the upstream");
    assert_eq!(hits.len(), 1, "a synchronous request is sent once");
    let input = body["input"].as_array().unwrap();
    // The system and developer items are rewritten in the native body the
    // gateway forwards; the user item keeps its text (#425).
    assert_eq!(input[0]["content"], "keep PUBLIC safe");
    assert_eq!(
        input[1]["content"][0]["text"], "also PUBLIC here",
        "developer parts rewritten: {input:?}"
    );
    assert_eq!(input[2]["content"], "SECRET user text");
}
