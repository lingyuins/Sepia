//! End-to-end plugin runtime tests: package install, hook rewriting, route
//! filtering, provider plugins, host capabilities, RPC and lifecycle. The wasm
//! fixture is built from the standalone plugin-examples crate
//! (wasm32-unknown-unknown; separate repository, not tracked here).
use axum::{Router, extract::State, response::IntoResponse, routing::any};
use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store,
    server::{AppState, app},
};
use serde_json::{Value, json};
use std::{
    io::Write,
    net::SocketAddr,
    sync::{Arc, Mutex},
};
use tokio::net::TcpListener;

const WASM: &[u8] = include_bytes!("fixtures/echo.wasm");

fn manifest_json() -> Value {
    json!({
        "id": "echo",
        "name": "Echo",
        "version": "1.0.0",
        "description": "reference plugin",
        "events": [
            "relay.request.before_route", "relay.route.filter", "relay.strategy",
            "relay.request.before_upstream", "relay.response.before_send",
            "relay.completed", "provider.fetch", "provider.models",
            "http.rpc", "plugin.migrate"
        ],
        "permissions": ["kv", "secret", "http", "log", "relay:read", "relay:write", "provider", "rpc:read", "rpc:write"],
        "http_origins": [],
        "priority": 0,
        "timeout_ms": 2000,
        "memory_mib": 16,
        "config_schema": {"type": "object"},
        "ui": {"entry": "index.html", "title": "Echo UI"}
    })
}

fn package_bytes(manifest: &Value, ui: Option<&str>) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let options: zip::write::FileOptions<'_, ()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manifest.json", options).unwrap();
    zip.write_all(manifest.to_string().as_bytes()).unwrap();
    zip.start_file("plugin.wasm", options).unwrap();
    zip.write_all(WASM).unwrap();
    if let Some(ui) = ui {
        zip.start_file("ui/index.html", options).unwrap();
        zip.write_all(ui.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

fn package_bytes_with_ui_assets(manifest: &Value, assets: &[(&str, &str)]) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let options: zip::write::FileOptions<'_, ()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manifest.json", options).unwrap();
    zip.write_all(manifest.to_string().as_bytes()).unwrap();
    zip.start_file("plugin.wasm", options).unwrap();
    zip.write_all(WASM).unwrap();
    for (path, content) in assets {
        zip.start_file(format!("ui/{path}"), options).unwrap();
        zip.write_all(content.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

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

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<Vec<(String, Value)>>>);

async fn chat_upstream() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let header = request
                .headers()
                .get("x-sepia-plugin")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
            hits.0.lock().unwrap().push((header, value.clone()));
            let model = value.get("model").and_then(Value::as_str).unwrap_or("");
            axum::Json(json!({"id":"chat_1","model":model,"choices":[{"index":0,"message":{"role":"assistant","content":"pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})).into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    (address, hits)
}

async fn admin(address: SocketAddr, state: &AppState) -> (reqwest::Client, String) {
    let client = reqwest::Client::new();
    let url = format!("http://{address}");
    let state = state.clone();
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

async fn install(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    bytes: Vec<u8>,
) -> reqwest::Response {
    let part = reqwest::multipart::Part::bytes(bytes).file_name("plugin.zip");
    let form = reqwest::multipart::Form::new().part("package", part);
    client
        .post(format!("{base}/api/v1/plugins/install"))
        .header("cookie", cookie)
        .multipart(form)
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn rpc_rejects_encoded_paths_outside_the_plugin_namespace() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("rpc-boundary.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.plugins.write().await.reload(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(
            &manifest_json(),
            Some("<html><head></head><body>echo</body></html>"),
        ),
    )
    .await;
    assert_eq!(installed.status(), 200);
    for path in [
        "..%2F..%2Fkeys",
        "nested%2F..%2F..%2Fsettings",
        "%2e%2e%2f%2e%2e%2fusers",
        "..%5Ckeys",
        "action%00tail",
        "%2Fkeys",
    ] {
        let response = client
            .post(format!("{base}/api/v1/plugins/echo/rpc/{path}"))
            .header("cookie", &cookie)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400, "RPC path {path} escaped validation");
    }
    assert!(store.client_keys().await.unwrap().is_empty());
}

#[tokio::test]
async fn invalid_wasm_install_is_rejected_without_poisoning_reload() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("invalid-wasm.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("ok")),
    )
    .await;
    assert_eq!(installed.status(), 200);
    let mut manifest = manifest_json();
    manifest["id"] = json!("bad-module");
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options: zip::write::FileOptions<'_, ()> = Default::default();
    zip.start_file("manifest.json", options).unwrap();
    zip.write_all(manifest.to_string().as_bytes()).unwrap();
    zip.start_file("plugin.wasm", options).unwrap();
    zip.write_all(b"\0asmINVALID").unwrap();
    zip.start_file("ui/index.html", options).unwrap();
    zip.write_all(b"ok").unwrap();
    let rejected = install(&client, &base, &cookie, zip.finish().unwrap().into_inner()).await;
    assert_eq!(rejected.status(), 400);
    assert!(store.plugin("bad-module").await.unwrap().is_none());
    let mut bad_record = store.plugin("echo").await.unwrap().unwrap();
    bad_record.id = "bad-module".into();
    bad_record.manifest.id = "bad-module".into();
    bad_record.wasm = b"\0asmINVALID".to_vec();
    store.insert_plugin(&bad_record, false).await.unwrap();
    state.plugins.write().await.reload(&store).await.unwrap();
    let bad = store.plugin("bad-module").await.unwrap().unwrap();
    assert_eq!(bad.status, "error");
    assert!(!bad.enabled);
    let record = store.plugin("echo").await.unwrap().unwrap();
    let result = state
        .plugins
        .read()
        .await
        .invoke_tracked(
            &store,
            &state.keys,
            &reqwest::Client::new(),
            &record,
            "http.rpc",
            json!({"path":"echo", "body":{"value":7}}),
            None,
            None,
            None,
        )
        .await;
    assert!(
        result.is_ok(),
        "valid module was lost during reload: {result:?}"
    );
}

#[tokio::test]
async fn upgrade_migration_runs_new_module_and_keeps_old_version_on_failure() {
    fn migration_package(version: &str, output: &str) -> Vec<u8> {
        let mut manifest = manifest_json();
        manifest["version"] = json!(version);
        manifest.as_object_mut().unwrap().remove("ui");
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options: zip::write::FileOptions<'_, ()> = Default::default();
        zip.start_file("manifest.json", options).unwrap();
        zip.write_all(manifest.to_string().as_bytes()).unwrap();
        zip.start_file("plugin.wasm", options).unwrap();
        let wat = format!(
            "(module (memory (export \"memory\") 1) (data (i32.const 0) {output:?}) (func (export \"handle\") (param i32 i32) (result i64) i64.const {}))",
            output.len(),
        );
        zip.write_all(&wat::parse_str(wat).unwrap()).unwrap();
        zip.finish().unwrap().into_inner()
    }
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("migration.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let old = migration_package("1.0.0", "old-not-json");
    assert_eq!(install(&client, &base, &cookie, old).await.status(), 200);
    store
        .set_plugin_enabled("echo", true, "enabled")
        .await
        .unwrap();
    state.plugins.write().await.reload(&store).await.unwrap();
    let upgraded = install(&client, &base, &cookie, migration_package("2.0.0", "{}")).await;
    assert_eq!(upgraded.status(), 200, "{}", upgraded.text().await.unwrap());
    assert_eq!(
        store.plugin("echo").await.unwrap().unwrap().version,
        "2.0.0"
    );
    let failed = install(
        &client,
        &base,
        &cookie,
        migration_package("3.0.0", "invalid-json"),
    )
    .await;
    assert_eq!(failed.status(), 400);
    let retained = store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(retained.version, "2.0.0");
    let output = state
        .plugins
        .read()
        .await
        .invoke_tracked(
            &store,
            &state.keys,
            &reqwest::Client::new(),
            &retained,
            "http.rpc",
            json!({}),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(output, json!({}));
}

#[tokio::test]
async fn plugin_install_enable_hooks_and_lifecycle() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugins.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "up".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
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
            patterns: vec!["gpt-a".into()],
            provider_id: provider.id,
            model: "gpt-a".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "gpt-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "k".into(),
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

    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;

    // Install (disabled by default) then enable.
    let response = install(
        &client,
        &base,
        &cookie,
        package_bytes(
            &manifest_json(),
            Some("<html><head></head><body>echo</body></html>"),
        ),
    )
    .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let listed: Value = client
        .get(format!("{base}/api/v1/plugins"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed[0]["id"], "echo");
    assert_eq!(listed[0]["enabled"], false);
    assert_eq!(listed[0]["has_ui"], true);
    assert!(listed[0].get("wasm").is_none());

    // Opt into the rewriting hooks (safe-by-default plugin) + enable.
    client
        .put(format!("{base}/api/v1/plugins/echo/config"))
        .header("cookie", &cookie)
        .json(&json!({"model": "gpt-a", "add_header": true, "response_marker": " [plugin]"}))
        .send()
        .await
        .unwrap();
    let enable = client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(enable.status(), 200);

    // Inference: request rewrite + upstream header + response rewrite.
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key.plaintext)
        .json(&json!({"model":"gpt-a","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    let body: Value = chat.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "pong [plugin]");
    let recorded = hits.0.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0].0, "example",
        "upstream rewrite header must reach upstream"
    );

    // relay.completed incremented the kv counter (fire-and-forget).
    let mut count = "0".to_string();
    for _ in 0..50 {
        let rpc: Value = client
            .post(format!("{base}/api/v1/plugins/echo/rpc/count"))
            .header("cookie", &cookie)
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        count = rpc["completions"]
            .as_str()
            .unwrap_or("0")
            .trim_matches('"')
            .to_string();
        if count == "1" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(count, "1", "relay.completed must increment kv counter");

    // RPC echo + secret capability.
    let echo: Value = client
        .post(format!("{base}/api/v1/plugins/echo/rpc/anything"))
        .header("cookie", &cookie)
        .json(&json!({"hello": "world"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(echo["echo"]["hello"], "world");
    let stored = client
        .post(format!("{base}/api/v1/plugins/echo/rpc/store-secret"))
        .header("cookie", &cookie)
        .json(&json!({"value": "s3cret"}))
        .send()
        .await
        .unwrap();
    assert_eq!(stored.status(), 200);

    // UI bundle is sandboxed and carries a session.
    let ui: Value = client
        .get(format!("{base}/api/v1/plugins/echo/ui-bundle"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ui["session"].as_str().unwrap().starts_with("sepia_plugin_"));
    assert!(
        ui["document"]
            .as_str()
            .unwrap()
            .contains("Content-Security-Policy")
    );
    assert!(
        ui["document"]
            .as_str()
            .unwrap()
            .contains("__SEPIA_SESSION__")
    );
    assert!(
        ui["document"]
            .as_str()
            .unwrap()
            .contains("<body>echo</body>")
    );

    // Downgrade rejected.
    let mut old = manifest_json();
    old["version"] = json!("0.9.0");
    let downgrade = install(&client, &base, &cookie, package_bytes(&old, None)).await;
    assert_eq!(downgrade.status(), 400);

    // Disable then uninstall.
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    let deleted = client
        .delete(format!("{base}/api/v1/plugins/echo"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), 200);
    let listed: Value = client
        .get(format!("{base}/api/v1/plugins"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn plugin_ui_bundle_rewrites_relative_scripts_and_es_modules() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("ui-bundle.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let assets = [
        (
            "index.html",
            "<!doctype html><html><head><script defer src=\"./js/app.js\"></script><script type=\"module\" id=\"mod\" src=\"js/main.js\"></script></head><body></body></html>",
        ),
        ("js/app.js", "window.__app = true;"),
        (
            "js/main.js",
            "import { value } from './dep.js'; window.__value = value;",
        ),
        ("js/dep.js", "export const value = 7;"),
    ];
    let response = install(
        &client,
        &base,
        &cookie,
        package_bytes_with_ui_assets(&manifest_json(), &assets),
    )
    .await;
    assert_eq!(response.status(), 200, "{}", response.text().await.unwrap());
    let ui: Value = client
        .get(format!("{base}/api/v1/plugins/echo/ui-bundle"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let document = ui["document"].as_str().unwrap();
    assert!(document.contains("default-src 'none'"));
    assert!(document.contains("connect-src 'none'"));
    assert!(!document.contains("src=\"./js/app.js\""));
    assert!(document.contains("window.__app = true;"));
    assert!(!document.contains("src=\"js/main.js\""));
    assert!(document.contains("import \"@sepia-plugin-ui/js/main.js\";"));
    let import_map = document.find("<script type=\"importmap\">").unwrap();
    let module_script = document
        .find("import \"@sepia-plugin-ui/js/main.js\";")
        .unwrap();
    assert!(import_map < module_script);
}

#[tokio::test]
async fn route_filter_excludes_candidates() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("filter.db"))
        .await
        .unwrap();
    let excluded = store
        .create_provider(
            NewProvider {
                name: "bad".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
            &[],
            &KeyStore::testing(),
        )
        .await
        .unwrap();
    let good = store
        .create_provider(
            NewProvider {
                name: "good".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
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
            patterns: vec!["gpt-a".into()],
            provider_id: good.id,
            model: "gpt-a".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(excluded.id, "gpt-a".into()), (good.id, "gpt-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "k".into(),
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
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
    // Exclude the first provider id via config.
    client
        .put(format!("{base}/api/v1/plugins/echo/config"))
        .header("cookie", &cookie)
        .json(&json!({"exclude": [excluded.id]}))
        .send()
        .await
        .unwrap();
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key.plaintext)
        .json(&json!({"model":"gpt-a","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200);
    // Only the good provider was contacted (one upstream call).
    assert_eq!(hits.0.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn plugin_backed_provider_discovers_and_serves() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("provider.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
    assert_eq!(
        installed.status(),
        200,
        "{}",
        installed.text().await.unwrap()
    );
    // Opt into the response marker so the synthetic reply gets rewritten.
    client
        .put(format!("{base}/api/v1/plugins/echo/config"))
        .header("cookie", &cookie)
        .json(&json!({"response_marker": " [plugin]"}))
        .send()
        .await
        .unwrap();
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    // Create a plugin-backed provider; discovery delegates to provider.models.
    let created = client
        .post(format!("{base}/api/v1/providers"))
        .header("cookie", &cookie)
        .json(&json!({"name":"plugin-prov","protocol":"openai","endpoint":"plugin://echo","secret":"x","models":[],"plugin_id":"echo"}))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), 200, "{}", created.text().await.unwrap());
    let provider: Value = created.json().await.unwrap();
    let provider_id = provider["id"].as_i64().unwrap();
    let listed: Value = client
        .get(format!("{base}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let found = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"].as_i64() == Some(provider_id))
        .unwrap();
    assert_eq!(found["models"], json!(["plugin-chat"]));
    let route = store
        .create_route(NewRoute {
            slug: "p".into(),
            name: "p".into(),
            description: String::new(),
            patterns: vec!["plugin-chat".into()],
            provider_id,
            model: "plugin-chat".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider_id, "plugin-chat".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store.set_route_enabled(route.id, true).await.unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "k".into(),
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
    // Inference goes through provider.fetch (synthetic response), then the
    // response-rewrite hook appends the plugin marker.
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key.plaintext)
        .json(&json!({"model":"plugin-chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    let body: Value = chat.json().await.unwrap();
    assert_eq!(
        body["choices"][0]["message"]["content"],
        "plugin pong [plugin]"
    );
    let updated = client
        .put(format!("{base}/api/v1/providers/{provider_id}"))
        .header("cookie", &cookie)
        .json(&json!({"name":"plugin-prov","protocol":"openai","endpoint":"","secret":"","models":["plugin-chat"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(updated.status(), 200, "{}", updated.text().await.unwrap());
    let listed: Value = client
        .get(format!("{base}/api/v1/providers"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let found = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"].as_i64() == Some(provider_id))
        .unwrap();
    assert_eq!(found["plugin_id"], "echo");
    assert_eq!(found["endpoint"], "plugin://echo");
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key.plaintext)
        .json(&json!({"model":"plugin-chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    assert_eq!(
        chat.json::<Value>().await.unwrap()["choices"][0]["message"]["content"],
        "plugin pong [plugin]"
    );
    for binding in [Value::Null, json!("echo")] {
        let updated = client
            .put(format!("{base}/api/v1/providers/{provider_id}"))
            .header("cookie", &cookie)
            .json(&json!({"name":"plugin-prov","protocol":"openai","endpoint":"http://127.0.0.1:9/v1","secret":"","models":["plugin-chat"],"plugin_id":binding}))
            .send().await.unwrap();
        assert_eq!(updated.status(), 200, "{}", updated.text().await.unwrap());
        let listed: Vec<Value> = client
            .get(format!("{base}/api/v1/providers"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let saved = listed
            .iter()
            .find(|provider| provider["id"] == provider_id)
            .unwrap();
        assert_eq!(saved["plugin_id"], binding);
        assert_eq!(saved["key_count"], 1);
    }
}

#[tokio::test]
async fn anonymous_plugin_routes_are_protected() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("auth.db"))
        .await
        .unwrap();
    let address = serve(app(AppState::for_testing(store.clone()).await)).await;
    let client = reqwest::Client::new();
    let response = client
        .get(format!("http://{address}/api/v1/plugins"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);
}

#[tokio::test]
async fn enabled_plugin_without_config_is_transparent() {
    let (upstream, hits) = chat_upstream().await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("noop.db"))
        .await
        .unwrap();
    let provider = store
        .create_provider(
            NewProvider {
                name: "up".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: format!("http://{upstream}/v1"),
                models: vec!["gpt-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "gpt-key",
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
            patterns: vec!["gpt-a".into()],
            provider_id: provider.id,
            model: "gpt-a".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "gpt-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "k".into(),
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
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
    assert_eq!(
        installed.status(),
        200,
        "{}",
        installed.text().await.unwrap()
    );
    // Enable WITHOUT any config: every rewriting hook must be a no-op.
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&key.plaintext)
        .json(&json!({"model":"gpt-a","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    let body: Value = chat.json().await.unwrap();
    // No response_marker configured -> content is the bare upstream reply.
    assert_eq!(body["choices"][0]["message"]["content"], "pong");
    let recorded = hits.0.lock().unwrap().clone();
    assert_eq!(recorded.len(), 1);
    // No add_header configured -> the upstream rewrite header is absent.
    assert_eq!(
        recorded[0].0, "",
        "unconfigured plugin must not add headers"
    );
    // No model rewrite configured -> the upstream saw the original model.
    assert_eq!(recorded[0].1["model"], "gpt-a");
}

#[tokio::test]
async fn rpc_secret_roundtrip_and_http_origin_guard() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("caps.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
    assert_eq!(
        installed.status(),
        200,
        "{}",
        installed.text().await.unwrap()
    );
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    // secret capability: store then read back through the guest.
    let stored: Value = client
        .post(format!("{base}/api/v1/plugins/echo/rpc/store-secret"))
        .header("cookie", &cookie)
        .json(&json!({"value": "round-trip"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stored["stored"], json!(true));
    assert_eq!(stored["readback"], "round-trip");
    // http capability: an origin outside manifest.http_origins is rejected
    // gracefully (the guest returns ok:false instead of trapping).
    let blocked: Value = client
        .post(format!("{base}/api/v1/plugins/echo/rpc/fetch"))
        .header("cookie", &cookie)
        .json(&json!({"url": "https://not-allowed.example/"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(blocked["ok"], json!(false));
    assert!(blocked["error"].as_str().unwrap().contains("http_origins"));
}

/// A forward proxy that answers absolute-form requests itself. When a reqwest
/// client is configured with `Proxy::all`, an `http://` target is sent to the
/// proxy in absolute form (`GET http://target/... HTTP/1.1`), so this server
/// sees the request only if the plugin host HTTP actually went through the
/// proxy. A direct client would send origin-form (`GET /...`) to the target
/// instead and never reach here.
async fn forward_proxy() -> (SocketAddr, Hits) {
    let hits = Hits::default();
    let handler = any(
        move |State(hits): State<Hits>, request: axum::extract::Request| async move {
            let path = request.uri().to_string();
            hits.0.lock().unwrap().push((path, Value::Null));
            axum::Json(json!({"proxied": true})).into_response()
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(hits.clone())).await;
    (address, hits)
}

#[tokio::test]
async fn plugin_host_http_routes_through_the_default_proxy_pool() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-proxy.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let (proxy_addr, proxy_hits) = forward_proxy().await;
    // A target origin the plugin is allowed to call. It need not be reachable:
    // the forward proxy answers the absolute-form request itself.
    let target = "http://plugin-target.test";
    let mut manifest = manifest_json();
    manifest["http_origins"] = json!([target]);
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest, Some("<html>echo</html>")),
    )
    .await;
    assert_eq!(
        installed.status(),
        200,
        "{}",
        installed.text().await.unwrap()
    );
    client
        .post(format!("{base}/api/v1/plugins/echo/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();

    // Pool off (default): the fetch goes direct to the target origin-form,
    // never through the forward proxy (regardless of whether the target is
    // reachable on this machine).
    let _direct: Value = client
        .post(format!("{base}/api/v1/plugins/echo/rpc/fetch"))
        .header("cookie", &cookie)
        .json(&json!({"url": format!("{target}/ping")}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(proxy_hits.0.lock().unwrap().is_empty());

    // Enable the gateway pool switch and bind a proxy entry.
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let pool = store
        .create_proxy_pool("plugin-default", 3, 60)
        .await
        .unwrap();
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
    state.snapshots.refresh(&store).await.unwrap();

    // Now the same RPC fetch must reach the forward proxy in absolute form.
    let proxied: Value = client
        .post(format!("{base}/api/v1/plugins/echo/rpc/fetch"))
        .header("cookie", &cookie)
        .json(&json!({"url": format!("{target}/ping")}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(proxied["ok"], json!(true), "{proxied}");
    assert_eq!(proxied["result"]["status"], json!(200));
    assert_eq!(proxied["result"]["body"], json!("{\"proxied\":true}"));
    let seen = proxy_hits.0.lock().unwrap();
    assert_eq!(seen.len(), 1, "plugin host HTTP must go through the pool");
    assert!(
        seen[0].0.starts_with("http://plugin-target.test/ping"),
        "expected absolute-form proxy request, got {}",
        seen[0].0
    );
}

// ---------------------------------------------------------------------------
// Typed proxy-health attribution through the plugin host HTTP capability.
// The proxy_probe.wasm fixture performs REAL http.request calls (provider.fetch
// with config.fetch_url), so connection faults / 407s must reach the selected
// proxy entry's health exactly like plain HTTP legs.
// ---------------------------------------------------------------------------
const PROXY_PROBE_WASM: &[u8] = include_bytes!("fixtures/proxy_probe.wasm");

fn probe_package(target: &str) -> Vec<u8> {
    let manifest = json!({
        "id": "probe", "name": "Probe", "version": "1.0.0",
        "events": ["provider.fetch", "provider.models", "http.rpc"],
        "permissions": ["provider", "http", "log", "rpc:read"],
        "http_origins": [target], "priority": 0, "timeout_ms": 2000, "memory_mib": 16,
        "config_schema": {"type": "object"}
    });
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let options: zip::write::FileOptions<'_, ()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manifest.json", options).unwrap();
    zip.write_all(manifest.to_string().as_bytes()).unwrap();
    zip.start_file("plugin.wasm", options).unwrap();
    zip.write_all(PROXY_PROBE_WASM).unwrap();
    zip.finish().unwrap().into_inner()
}

/// Install the probe fixture, enable it, point provider.fetch at `fetch_url`,
/// and create a plugin-backed provider + route + wildcard client key.
async fn probe_plugin_gateway(
    store: &Store,
    state: &AppState,
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    target: &str,
    fetch_url: &str,
) -> (i64, String) {
    let installed = install(client, base, cookie, probe_package(target)).await;
    assert_eq!(
        installed.status(),
        200,
        "{}",
        installed.text().await.unwrap()
    );
    client
        .post(format!("{base}/api/v1/plugins/probe/enabled"))
        .header("cookie", cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    if !fetch_url.is_empty() {
        let configured = client
            .put(format!("{base}/api/v1/plugins/probe/config"))
            .header("cookie", cookie)
            .json(&json!({"fetch_url": fetch_url}))
            .send()
            .await
            .unwrap();
        assert_eq!(configured.status(), 200);
    }
    let keys = KeyStore::testing();
    let provider = store
        .create_provider(
            NewProvider {
                name: "probe-prov".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "plugin://probe".into(),
                models: vec!["plugin-chat".into()],
                plugin_id: Some("probe".into()),
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "sk-probe",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let route = store
        .create_route(NewRoute {
            slug: "probe-chat".into(),
            name: "probe-chat".into(),
            description: String::new(),
            patterns: vec!["plugin-chat".into()],
            provider_id: provider.id,
            model: "plugin-chat".into(),
            is_default: true,
            list_members: true,
            candidates: vec![(provider.id, "plugin-chat".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store.set_route_enabled(route.id, true).await.unwrap();
    state.snapshots.refresh(store).await.unwrap();
    let key = store
        .create_client_key(sepia_gateway::UpsertClientKey {
            name: "k".into(),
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
    (provider.id, key.plaintext)
}

fn fetch_verdict_wasm(url: &str, sends: usize, status: u16, trap: bool) -> Vec<u8> {
    let call = json!({"capability":"http.request","payload":{"url":url}}).to_string();
    let body = json!({"id":"chat_1","model":"plugin-chat","choices":[{"index":0,"message":{"role":"assistant","content":"cached"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}});
    let output = json!({"status":status,"body":body.to_string()}).to_string();
    let calls = format!("i32.const 8192 i32.const {} call $http drop ", call.len()).repeat(sends);
    let finish = if trap {
        "unreachable".into()
    } else {
        format!("i64.const {}", output.len())
    };
    wat::parse_str(format!(
        "(module (import \"env\" \"host_call\" (func $http (param i32 i32) (result i64))) (memory (export \"memory\") 1) (data (i32.const 0) {output:?}) (data (i32.const 8192) {call:?}) (func (export \"handle\") (param i32 i32) (result i64) {calls} {finish}))"
    )).unwrap()
}

#[tokio::test]
async fn plugin_fetch_health_uses_actual_wasm_http_sends_even_when_guest_lies_or_traps() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("fetch-verdicts.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let target = "http://fetch-verdicts.test";
    let (provider_id, plaintext) =
        probe_plugin_gateway(&store, &state, &client, &base, &cookie, target, "").await;
    let mode = Arc::new(Mutex::new(200u16));
    let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let proxy_mode = mode.clone();
    let proxy_hits = hits.clone();
    let proxy = serve(Router::new().fallback(any(move || {
        let mode = proxy_mode.clone();
        let hits = proxy_hits.clone();
        async move {
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            (
                axum::http::StatusCode::from_u16(*mode.lock().unwrap()).unwrap(),
                "{}",
            )
        }
    })))
    .await;
    let pool = store.create_proxy_pool("fetch", 100, 60).await.unwrap();
    let entry = store
        .add_proxy_entry(
            pool.id,
            "http",
            "127.0.0.1",
            proxy.port() as i64,
            "",
            None,
            &state.keys,
        )
        .await
        .unwrap();
    let mut provider = store.provider(provider_id).await.unwrap();
    provider.proxy_pool_id = Some(pool.id);
    let selection = state
        .proxies
        .select(&store, &state.keys, Some(pool.id), true, 5, state.http())
        .await;
    assert_eq!(selection.entry_id, Some(entry.id));
    let request = sepia_gateway::protocol::ChatRequest::default();
    for (sends, synthetic_status, trap, wire_status, expected, cooldown) in [
        (0, 200, false, 200, 2, true),
        (0, 407, false, 200, 2, true),
        (2, 200, false, 407, 4, false),
        (1, 200, true, 200, 0, false),
    ] {
        let mut record = store.plugin("probe").await.unwrap().unwrap();
        record.wasm = fetch_verdict_wasm(&format!("{target}/fetch"), sends, synthetic_status, trap);
        store.insert_plugin(&record, true).await.unwrap();
        state.plugins.write().await.reload(&store).await.unwrap();
        *mode.lock().unwrap() = wire_status;
        store
            .record_proxy_outcome(entry.id, true, 0, "reset", 100, 60)
            .await
            .unwrap();
        store
            .record_proxy_outcome(
                entry.id,
                false,
                0,
                "seed",
                if cooldown { 1 } else { 100 },
                60,
            )
            .await
            .unwrap();
        store
            .record_proxy_outcome(
                entry.id,
                false,
                0,
                "seed",
                if cooldown { 1 } else { 100 },
                60,
            )
            .await
            .unwrap();
        let before_hits = hits.load(std::sync::atomic::Ordering::SeqCst);
        let result = sepia_gateway::plugin::provider_fetch(
            &state,
            &provider,
            "secret",
            &request,
            "plugin-chat",
            sepia_gateway::protocol::Protocol::OpenAI,
            &Default::default(),
            &[],
            None,
            &selection,
        )
        .await;
        assert_eq!(result.is_err(), trap);
        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst) - before_hits,
            sends
        );
        let health = store.proxy_health(pool.id).await.unwrap();
        assert_eq!(
            health[&entry.id].consecutive_failures, expected,
            "sends={sends}, synthetic={synthetic_status}, trap={trap}"
        );
        assert_eq!(health[&entry.id].cooldown_until.is_some(), cooldown);
    }

    // The two real consumers must not add verdicts from a synthetic response.
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    store
        .update_provider(sepia_gateway::updates::ProviderUpdate {
            id: provider.id,
            name: &provider.name,
            protocol: provider.protocol,
            endpoint: &provider.endpoint,
            models: &provider.models,
            group: &provider.group_id,
            enabled: true,
            plugin_id: provider.plugin_id.as_deref(),
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &provider.rewrite,
        })
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let route = store.routes().await.unwrap().into_iter().next().unwrap();
    for (status, sends, trap, wire_status, expected) in [
        (200, 0, false, 200, 2),
        (407, 0, false, 200, 2),
        (200, 2, false, 407, 4),
        (200, 1, true, 200, 0),
    ] {
        *mode.lock().unwrap() = wire_status;
        let mut record = store.plugin("probe").await.unwrap().unwrap();
        record.wasm = fetch_verdict_wasm(&format!("{target}/fetch"), sends, status, trap);
        store.insert_plugin(&record, true).await.unwrap();
        state.plugins.write().await.reload(&store).await.unwrap();
        for probe in [false, true] {
            store
                .record_proxy_outcome(entry.id, true, 0, "reset", 100, 60)
                .await
                .unwrap();
            seed_failure(&store, pool.id, entry.id).await;
            let before_hits = hits.load(std::sync::atomic::Ordering::SeqCst);
            let response = if probe {
                client
                    .post(format!("{base}/api/v1/routes/{}/test", route.id))
                    .header("cookie", &cookie)
                    .send()
                    .await
                    .unwrap()
            } else {
                client
                    .post(format!("{base}/v1/chat/completions"))
                    .bearer_auth(&plaintext)
                    .json(
                        &json!({"model":"plugin-chat","messages":[{"role":"user","content":"hi"}]}),
                    )
                    .send()
                    .await
                    .unwrap()
            };
            if probe {
                let body: Value = response.json().await.unwrap();
                assert_eq!(
                    body["candidates"][0]["result"]["ok"],
                    json!(status == 200 && !trap),
                    "{body}"
                );
            } else {
                assert_eq!(response.status().is_success(), status == 200 && !trap);
                let _ = response.bytes().await.unwrap();
            }
            assert_eq!(
                hits.load(std::sync::atomic::Ordering::SeqCst) - before_hits,
                sends
            );
            assert_eq!(
                store.proxy_health(pool.id).await.unwrap()[&entry.id].consecutive_failures,
                expected,
                "probe={probe}, synthetic={status}, sends={sends}, trap={trap}"
            );
        }
    }

    // Two refused connects swallowed by the guest must still charge twice.
    let dead_pool = store
        .create_proxy_pool("dead-fetch", 100, 60)
        .await
        .unwrap();
    let dead = store
        .add_proxy_entry(dead_pool.id, "http", "127.0.0.1", 1, "", None, &state.keys)
        .await
        .unwrap();
    let dead_selection = state
        .proxies
        .select(
            &store,
            &state.keys,
            Some(dead_pool.id),
            true,
            5,
            state.http(),
        )
        .await;
    assert_eq!(dead_selection.entry_id, Some(dead.id));
    let mut record = store.plugin("probe").await.unwrap().unwrap();
    record.wasm = fetch_verdict_wasm(&format!("{target}/fetch"), 2, 200, false);
    store.insert_plugin(&record, true).await.unwrap();
    state.plugins.write().await.reload(&store).await.unwrap();
    seed_failure(&store, dead_pool.id, dead.id).await;
    let result = sepia_gateway::plugin::provider_fetch(
        &state,
        &provider,
        "secret",
        &request,
        "plugin-chat",
        sepia_gateway::protocol::Protocol::OpenAI,
        &Default::default(),
        &[],
        None,
        &dead_selection,
    )
    .await
    .unwrap();
    assert_eq!(result.status(), 200);
    assert_eq!(
        store.proxy_health(dead_pool.id).await.unwrap()[&dead.id].consecutive_failures,
        4
    );
}

/// A plugin provider.fetch whose host HTTP hits a DEAD proxy entry: the typed
/// is_connect() fault must survive the guest string boundary, charge the entry
/// (not the upstream key), and the request must fail without cooling the key.
#[tokio::test]
async fn plugin_fetch_connect_fault_charges_the_proxy_entry_not_the_key() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-fault.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let target = "http://plugin-fault-target.test";
    let (provider_id, plaintext) = probe_plugin_gateway(
        &store,
        &state,
        &client,
        &base,
        &cookie,
        target,
        &format!("{target}/v1/chat/completions"),
    )
    .await;
    // Bind a pool whose only entry refuses connections (port 1).
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let pool = store.create_proxy_pool("dead", 1, 60).await.unwrap();
    let entry = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 1, "", None, &keys)
        .await
        .unwrap();
    let provider = store.provider(provider_id).await.unwrap();
    store
        .update_provider(sepia_gateway::updates::ProviderUpdate {
            id: provider.id,
            name: &provider.name,
            protocol: provider.protocol,
            endpoint: &provider.endpoint,
            models: &provider.models,
            group: &provider.group_id,
            enabled: provider.enabled,
            plugin_id: provider.plugin_id.as_deref(),
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &provider.rewrite,
        })
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    store.set_setting("max_attempts", &json!(1)).await.unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"plugin-chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    // The entry took the failure (threshold 1 → ejected + cooldown)…
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(health[&entry.id].consecutive_failures, 1);
    assert!(health[&entry.id].cooldown_until.is_some());
    // …and the single upstream key was NOT cooled down (proxy fault ≠ key fault).
    assert!(state.key_health.lock().await.cooldowns.is_empty());
}

/// A plugin provider.fetch reaching a real upstream through the proxy: success
/// clears the entry streak; a 407 charges it. Both must be recorded — the old
/// early-return paths skipped attribution entirely.
#[tokio::test]
async fn plugin_fetch_success_and_407_record_proxy_health() {
    let hits = Hits::default();
    let mode = Arc::new(Mutex::new("ok"));
    let handler = any(
        move |State((hits, mode)): State<(Hits, Arc<Mutex<&'static str>>)>,
              request: axum::extract::Request| async move {
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().to_string(), Value::Null));
            if *mode.lock().unwrap() == "407" {
                return (
                    axum::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                    axum::Json(json!({"error":"proxy auth"})),
                )
                    .into_response();
            }
            axum::Json(json!({"id":"chat_1","model":"plugin-chat","choices":[{"index":0,"message":{"role":"assistant","content":"proxied pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})).into_response()
        },
    );
    let proxy_addr = serve(
        Router::new()
            .fallback(handler)
            .with_state((hits.clone(), mode.clone())),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-health.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let target = "http://plugin-health-target.test";
    let (_, plaintext) = probe_plugin_gateway(
        &store,
        &state,
        &client,
        &base,
        &cookie,
        target,
        &format!("{target}/v1/chat/completions"),
    )
    .await;
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let pool = store.create_proxy_pool("live", 3, 60).await.unwrap();
    let entry = store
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
    let provider = store.providers().await.unwrap().into_iter().next().unwrap();
    store
        .update_provider(sepia_gateway::updates::ProviderUpdate {
            id: provider.id,
            name: &provider.name,
            protocol: provider.protocol,
            endpoint: &provider.endpoint,
            models: &provider.models,
            group: &provider.group_id,
            enabled: provider.enabled,
            plugin_id: provider.plugin_id.as_deref(),
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &provider.rewrite,
        })
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    // Seed a failure streak, then a successful fetch must CLEAR it.
    store
        .record_proxy_outcome(entry.id, false, 0, "seed", 3, 60)
        .await
        .unwrap();
    let chat = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"plugin-chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(chat.status(), 200, "{}", chat.text().await.unwrap());
    let body: Value = chat.json().await.unwrap();
    assert_eq!(body["choices"][0]["message"]["content"], "proxied pong");
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&entry.id].consecutive_failures, 0,
        "success must clear the streak"
    );
    assert!(health[&entry.id].cooldown_until.is_none());
    // Now the proxy answers 407: the entry must be charged (and, threshold 3,
    // not yet ejected), while the client request fails over the budget.
    *mode.lock().unwrap() = "407";
    store.set_setting("max_attempts", &json!(1)).await.unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let denied = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(&plaintext)
        .json(&json!({"model":"plugin-chat","messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert!(denied.status().is_server_error());
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&entry.id].consecutive_failures, 1,
        "407 must charge the entry"
    );
    assert!(state.key_health.lock().await.cooldowns.is_empty());
}

/// The route-test probe path shares the same attribution: a plugin probe whose
/// host HTTP reaches the upstream clears the streak; a 407 charges it. The old
/// probe code returned before record(), so neither ever happened.
#[tokio::test]
async fn plugin_probe_success_and_407_record_proxy_health() {
    let hits = Hits::default();
    let mode = Arc::new(Mutex::new("ok"));
    let handler = any(
        move |State((hits, mode)): State<(Hits, Arc<Mutex<&'static str>>)>,
              request: axum::extract::Request| async move {
            hits.0
                .lock()
                .unwrap()
                .push((request.uri().to_string(), Value::Null));
            if *mode.lock().unwrap() == "407" {
                return (
                    axum::http::StatusCode::PROXY_AUTHENTICATION_REQUIRED,
                    axum::Json(json!({"error":"proxy auth"})),
                )
                    .into_response();
            }
            axum::Json(json!({"id":"chat_1","model":"plugin-chat","choices":[{"index":0,"message":{"role":"assistant","content":"probe pong"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}})).into_response()
        },
    );
    let proxy_addr = serve(
        Router::new()
            .fallback(handler)
            .with_state((hits.clone(), mode.clone())),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-probe-health.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let target = "http://plugin-probe-target.test";
    let (_, _) = probe_plugin_gateway(
        &store,
        &state,
        &client,
        &base,
        &cookie,
        target,
        &format!("{target}/v1/chat/completions"),
    )
    .await;
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let pool = store.create_proxy_pool("probe-live", 3, 60).await.unwrap();
    let entry = store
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
    let provider = store.providers().await.unwrap().into_iter().next().unwrap();
    store
        .update_provider(sepia_gateway::updates::ProviderUpdate {
            id: provider.id,
            name: &provider.name,
            protocol: provider.protocol,
            endpoint: &provider.endpoint,
            models: &provider.models,
            group: &provider.group_id,
            enabled: provider.enabled,
            plugin_id: provider.plugin_id.as_deref(),
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &provider.rewrite,
        })
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    let route = store.routes().await.unwrap().into_iter().next().unwrap();
    // Seed a streak; a successful probe must clear it.
    store
        .record_proxy_outcome(entry.id, false, 0, "seed", 3, 60)
        .await
        .unwrap();
    let tested: Value = client
        .post(format!("{base}/api/v1/routes/{}/test", route.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        tested["candidates"][0]["result"]["ok"],
        json!(true),
        "{tested}"
    );
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&entry.id].consecutive_failures, 0,
        "probe success must clear the streak"
    );
    // 407 through the probe must charge the entry.
    *mode.lock().unwrap() = "407";
    let denied: Value = client
        .post(format!("{base}/api/v1/routes/{}/test", route.id))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(denied["candidates"][0]["result"]["ok"], json!(false));
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&entry.id].consecutive_failures, 1,
        "probe 407 must charge the entry"
    );
}

// ---------------------------------------------------------------------------
// Per-send proxy-health attribution for generic plugin host HTTP (http.rpc).
// The guest may make several sends in one invocation, or none at all; health
// must follow the ACTUAL sends, never the plugin's return value.
// ---------------------------------------------------------------------------

/// Seed a known failure streak + cooldown on an entry so a success verdict is
/// observable as a CLEAR (not merely "still zero").
async fn seed_failure(store: &Store, pool_id: i64, entry_id: i64) {
    store
        .record_proxy_outcome(entry_id, false, 0, "seed", 100, 60)
        .await
        .unwrap();
    store
        .record_proxy_outcome(entry_id, false, 0, "seed", 100, 60)
        .await
        .unwrap();
    let health = store.proxy_health(pool_id).await.unwrap();
    assert_eq!(health[&entry_id].consecutive_failures, 2);
}

#[tokio::test]
async fn plugin_rpc_health_follows_each_send_not_the_return_value() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-persend.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let target = "http://plugin-persend-target.test";
    // Install + enable the probe fixture (no provider needed for rpc).
    let installed = install(&client, &base, &cookie, probe_package(target)).await;
    assert_eq!(
        installed.status(),
        200,
        "{}",
        installed.text().await.unwrap()
    );
    client
        .post(format!("{base}/api/v1/plugins/probe/enabled"))
        .header("cookie", &cookie)
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    // A forward proxy that answers step 2's send normally. Before step 3 the
    // test closes it, so step 3's TWO sends to the SAME entry both hit a refused
    // TCP connect (ECONNREFUSED → reqwest is_connect() == true). Per-send
    // attribution must record TWO failures; a single post-invoke boolean would
    // record only one.
    let proxy_hits = Hits::default();
    let proxy_close = Arc::new(tokio::sync::Notify::new());
    let proxy_closed = Arc::new(tokio::sync::Notify::new());
    let proxy_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    proxy_listener.set_nonblocking(true).unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    let proxy_listener = TcpListener::from_std(proxy_listener).unwrap();
    {
        let hits = proxy_hits.clone();
        let close = proxy_close.clone();
        let closed = proxy_closed.clone();
        tokio::spawn(async move {
            loop {
                let stream = tokio::select! {
                    result = proxy_listener.accept() => match result {
                        Ok((stream, _)) => stream,
                        Err(_) => break,
                    },
                    _ = close.notified() => {
                        drop(proxy_listener);
                        closed.notify_one();
                        break;
                    }
                };
                let hits = hits.clone();
                tokio::spawn(async move {
                    let mut stream = stream;
                    let mut buffer = vec![0u8; 8192];
                    let mut received = Vec::new();
                    loop {
                        match tokio::io::AsyncReadExt::read(&mut stream, &mut buffer).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                received.extend_from_slice(&buffer[..n]);
                                if received.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    hits.0.lock().unwrap().push((
                        String::from_utf8_lossy(&received)
                            .lines()
                            .next()
                            .unwrap_or("")
                            .to_string(),
                        Value::Null,
                    ));
                    let body = b"{\"proxied\":true}";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ =
                        tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes()).await;
                    let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, body).await;
                    let _ = tokio::io::AsyncWriteExt::shutdown(&mut stream).await;
                });
            }
        });
    }
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let pool = store.create_proxy_pool("persend", 100, 60).await.unwrap();
    let live = store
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
    state.snapshots.refresh(&store).await.unwrap();
    let rpc = |path: &str, body: Value| {
        let client = client.clone();
        let base = base.clone();
        let cookie = cookie.clone();
        let path = path.to_string();
        async move {
            client
                .post(format!("{base}/api/v1/plugins/probe/rpc/{path}"))
                .header("cookie", &cookie)
                .json(&body)
                .send()
                .await
                .unwrap()
        }
    };

    // 1. A plugin invocation that makes NO host HTTP call must not touch health.
    seed_failure(&store, pool.id, live.id).await;
    let echoed: Value = rpc("echo", json!({"hello": "world"}))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(echoed["echo"]["hello"], json!("world"));
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&live.id].consecutive_failures, 2,
        "a no-HTTP plugin must not clear the entry streak"
    );

    // 2. A reached response followed by a GUEST trap: the send succeeded, so
    //    the entry is cleared — the plugin's own failure is not proxy health.
    let failed = rpc("fail", json!({"url": format!("{target}/ok")})).await;
    assert_eq!(failed.status(), 502, "guest trap must surface as an error");
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&live.id].consecutive_failures, 0,
        "a reached response clears the streak even when the guest then traps"
    );

    // 3. Two sends in ONE invocation, BOTH connection faults through the SAME
    //    entry: a single post-invoke boolean would record ONE failure, but
    //    per-send attribution must record TWO (seeded streak 2 → 4).
    seed_failure(&store, pool.id, live.id).await;
    proxy_close.notify_one();
    proxy_closed.notified().await;
    let many: Value = rpc(
        "fetch-many",
        json!({"urls": [format!("{target}/a"), format!("{target}/b")]}),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(many["results"][0]["ok"], json!(false));
    assert_eq!(many["results"][1]["ok"], json!(false));
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&live.id].consecutive_failures, 4,
        "two connection faults in one invocation must charge the entry twice"
    );
}

#[tokio::test]
async fn plugin_provider_models_without_http_never_fabricates_health() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-nohttp.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let target = "http://plugin-nohttp-target.test";
    let (provider_id, _plaintext) =
        probe_plugin_gateway(&store, &state, &client, &base, &cookie, target, "").await;
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    let pool = store.create_proxy_pool("nohttp", 100, 60).await.unwrap();
    let entry = store
        .add_proxy_entry(pool.id, "http", "127.0.0.1", 1, "", None, &keys)
        .await
        .unwrap();
    let provider = store.provider(provider_id).await.unwrap();
    store
        .update_provider(sepia_gateway::updates::ProviderUpdate {
            id: provider.id,
            name: &provider.name,
            protocol: provider.protocol,
            endpoint: &provider.endpoint,
            models: &provider.models,
            group: &provider.group_id,
            enabled: provider.enabled,
            plugin_id: provider.plugin_id.as_deref(),
            mode: "single",
            proxy_pool_id: Some(pool.id),
            rewrite: &provider.rewrite,
        })
        .await
        .unwrap();
    state.snapshots.refresh(&store).await.unwrap();
    seed_failure(&store, pool.id, entry.id).await;
    // provider.models returns a static catalog with NO host HTTP call: the
    // verdict must be None (neutral) — the entry keeps its seeded streak.
    let selection = state
        .proxies
        .select_default(&store, &keys, true, 10, false, reqwest::Client::new())
        .await;
    assert_eq!(selection.entry_id, Some(entry.id));
    let (result, health) =
        sepia_gateway::plugin::provider_models(&state, &provider, "sk-probe", &selection).await;
    assert_eq!(result.unwrap(), vec!["plugin-chat".to_string()]);
    assert_eq!(health, None, "no HTTP call must yield a neutral verdict");
    let health = store.proxy_health(pool.id).await.unwrap();
    assert_eq!(
        health[&entry.id].consecutive_failures, 2,
        "a no-HTTP discovery must not clear the entry streak"
    );
}
