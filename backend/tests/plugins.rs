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
use tokio::{net::TcpListener, sync::broadcast::error::TryRecvError};

#[path = "support/multipart.rs"]
mod multipart;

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
    package_bytes_with_wasm(manifest, WASM, ui)
}

fn package_bytes_with_wasm(manifest: &Value, wasm: &[u8], ui: Option<&str>) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut zip = zip::ZipWriter::new(cursor);
    let options: zip::write::FileOptions<'_, ()> =
        zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored);
    zip.start_file("manifest.json", options).unwrap();
    zip.write_all(manifest.to_string().as_bytes()).unwrap();
    zip.start_file("plugin.wasm", options).unwrap();
    zip.write_all(wasm).unwrap();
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

/// What an install answered: the POST's status and, for a package the gateway
/// accepted, the install job once it ended. A package refused at once (a
/// malformed package or a downgrade) carries no job.
#[derive(Debug)]
struct Installed {
    status: reqwest::StatusCode,
    job: Value,
}

async fn install(client: &reqwest::Client, base: &str, cookie: &str, bytes: Vec<u8>) -> Installed {
    let (status, body) = post_install(client, base, cookie, bytes).await;
    if status != reqwest::StatusCode::ACCEPTED {
        return Installed {
            status,
            job: Value::Null,
        };
    }
    let job = wait_for_install(client, base, cookie, &body).await;
    Installed { status, job }
}

/// Posts a package and answers with the install request's own status and
/// body, without waiting for the job.
async fn post_install(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    bytes: Vec<u8>,
) -> (reqwest::StatusCode, Value) {
    let part = reqwest::multipart::Part::bytes(bytes).file_name("plugin.zip");
    let form = reqwest::multipart::Form::new().part("package", part);
    let response = client
        .post(format!("{base}/api/v1/plugins/install"))
        .header("cookie", cookie)
        .multipart(form)
        .send()
        .await
        .unwrap();
    let status = response.status();
    let body = response.json().await.unwrap_or(Value::Null);
    (status, body)
}

/// Follows the install job the POST answered (`started`) through the job
/// endpoint of its plugin until it ends `done` or `failed`.
async fn wait_for_install(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    started: &Value,
) -> Value {
    let mut job = started.clone();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while job["phase"] != "done" && job["phase"] != "failed" {
        assert!(
            std::time::Instant::now() < deadline,
            "the install job did not end: {job}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        job = install_job_of(client, base, cookie, started["plugin_id"].as_str().unwrap()).await;
        assert_eq!(
            job["started_at"], started["started_at"],
            "the plugin's newest install job is not the one this install started: {job}"
        );
    }
    job
}

/// The install job the gateway reports for a plugin (`null` when it has none
/// in this process).
async fn install_job_of(
    client: &reqwest::Client,
    base: &str,
    cookie: &str,
    plugin_id: &str,
) -> Value {
    client
        .get(format!(
            "{base}/api/v1/plugins/install?plugin_id={plugin_id}"
        ))
        .header("cookie", cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Installs a package and waits until the job stored it.
async fn install_stored(client: &reqwest::Client, base: &str, cookie: &str, bytes: Vec<u8>) {
    let installed = install(client, base, cookie, bytes).await;
    assert_eq!(installed.status, 202, "{installed:?}");
    assert_eq!(installed.job["phase"], "done", "{installed:?}");
}

#[tokio::test]
async fn rpc_rejects_encoded_paths_outside_the_plugin_namespace() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("rpc-boundary.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    state.plugins.reload_from_store(&store).await.unwrap();
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(
            &manifest_json(),
            Some("<html><head></head><body>echo</body></html>"),
        ),
    )
    .await;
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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("ok")),
    )
    .await;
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
    // The module is compiled in the job, so the request accepted the package;
    // the job then fails without storing anything.
    let rejected = install(&client, &base, &cookie, zip.finish().unwrap().into_inner()).await;
    assert_eq!(rejected.status, 202, "{rejected:?}");
    assert_eq!(rejected.job["phase"], "failed", "{rejected:?}");
    assert!(
        rejected.job["error"]
            .as_str()
            .is_some_and(|e| !e.is_empty())
    );
    assert!(store.plugin("bad-module").await.unwrap().is_none());
    let mut bad_record = store.plugin("echo").await.unwrap().unwrap();
    bad_record.id = "bad-module".into();
    bad_record.manifest.id = "bad-module".into();
    bad_record.wasm = b"\0asmINVALID".to_vec();
    store.insert_plugin(&bad_record, false).await.unwrap();
    state.plugins.reload_from_store(&store).await.unwrap();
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
async fn plugin_install_preflights_wasm_instance_and_abi_before_storing() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("plugin-abi-preflight.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;

    let valid = package_bytes(&manifest_json(), Some("ok"));
    install_stored(&client, &base, &cookie, valid).await;
    let installed = store.plugin("echo").await.unwrap().unwrap();
    store
        .set_plugin_enabled("echo", true, "enabled")
        .await
        .unwrap();

    let invalid_modules = [
        (
            "missing-memory",
            r#"(module (func (export "handle") (param i32 i32) (result i64) i64.const 0))"#,
            100,
        ),
        (
            "missing-entry",
            r#"(module (memory (export "memory") 1))"#,
            100,
        ),
        (
            "entry-is-not-function",
            r#"(module (memory (export "memory") 1) (global (export "handle") i32 (i32.const 0)))"#,
            100,
        ),
        (
            "wrong-entry-signature",
            r#"(module (memory (export "memory") 1) (func (export "handle") (param i32) (result i32) local.get 0))"#,
            100,
        ),
        (
            "wrong-alloc-signature",
            r#"(module (memory (export "memory") 1) (func (export "handle") (param i32 i32) (result i64) i64.const 0) (func (export "alloc") (param i64) (result i32) i32.const 0))"#,
            100,
        ),
        (
            "wrong-grow-signature",
            r#"(module (memory (export "memory") 1) (func (export "handle") (param i32 i32) (result i64) i64.const 0) (func (export "sepia_grow") (param i64) (result i32) i32.const 0))"#,
            100,
        ),
        (
            "wrong-host-import",
            r#"(module (import "env" "host_call" (func $call (param i32) (result i32))) (memory (export "memory") 1) (func (export "handle") (param i32 i32) (result i64) i64.const 0))"#,
            100,
        ),
        (
            "start-trap",
            r#"(module (memory (export "memory") 1) (func $start unreachable) (start $start) (func (export "handle") (param i32 i32) (result i64) i64.const 0))"#,
            100,
        ),
        (
            "start-exhausts-fuel",
            r#"(module (memory (export "memory") 1) (func $start (loop $again (br $again))) (start $start) (func (export "handle") (param i32 i32) (result i64) i64.const 0))"#,
            1,
        ),
        (
            "too-large-memory",
            r#"(module (memory (export "memory") 17) (func (export "handle") (param i32 i32) (result i64) i64.const 0))"#,
            100,
        ),
    ];
    for (id, wat, timeout_ms) in invalid_modules {
        let wasm = wat::parse_str(wat).unwrap();
        let mut manifest = manifest_json();
        manifest["id"] = json!(id);
        manifest["name"] = json!(id);
        manifest["timeout_ms"] = json!(timeout_ms);
        manifest["memory_mib"] = json!(1);
        let rejected = install(
            &client,
            &base,
            &cookie,
            package_bytes_with_wasm(&manifest, &wasm, Some("ok")),
        )
        .await;
        assert_eq!(rejected.status, 202, "{id}: {rejected:?}");
        assert_eq!(rejected.job["phase"], "failed", "{id}: {rejected:?}");
        assert!(
            rejected.job["error"]
                .as_str()
                .is_some_and(|error| !error.is_empty()),
            "{id}: {rejected:?}"
        );
        assert!(store.plugin(id).await.unwrap().is_none(), "{id} was stored");
    }

    // Valid exports with trapping bodies must still install: preflight checks
    // their ABI but never calls the entry, alloc or growth functions.
    let mut guest_functions_trap = manifest_json();
    guest_functions_trap["id"] = json!("guest-functions-trap");
    guest_functions_trap["name"] = json!("guest-functions-trap");
    let wasm = wat::parse_str(
        r#"(module
            (memory (export "memory") 1)
            (func (export "handle") (param i32 i32) (result i64) unreachable)
            (func (export "alloc") (param i32) (result i32) unreachable)
            (func (export "sepia_grow") (param i32) (result i32) unreachable))"#,
    )
    .unwrap();
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes_with_wasm(&guest_functions_trap, &wasm, Some("ok")),
    )
    .await;

    // An invalid replacement is refused during validation, before running the
    // old plugin's migration or replacing its stored bytes.
    let mut replacement = manifest_json();
    replacement["version"] = json!("2.0.0");
    let invalid_replacement = wat::parse_str(
        r#"(module (func (export "handle") (param i32 i32) (result i64) i64.const 0))"#,
    )
    .unwrap();
    let failed = install(
        &client,
        &base,
        &cookie,
        package_bytes_with_wasm(&replacement, &invalid_replacement, Some("ok")),
    )
    .await;
    assert_eq!(failed.status, 202, "{failed:?}");
    assert_eq!(failed.job["phase"], "failed", "{failed:?}");
    let retained = store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(retained.version, installed.version);
    assert_eq!(retained.sha256, installed.sha256);
    assert!(retained.enabled);
}

#[tokio::test]
async fn multipart_install_requires_clean_eof_after_a_valid_package() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("multipart.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let post = || {
        client
            .post(format!("{base}/api/v1/plugins/install"))
            .header(http::header::COOKIE, &cookie)
    };
    let package = package_bytes(&manifest_json(), Some("ok"));
    let mut fields = b"--upload\r\nContent-Disposition: form-data; name=\"package\"; filename=\"plugin.zip\"\r\n\r\n".to_vec();
    fields.extend_from_slice(&package);
    let router = Router::new()
        .nest("/api/v1", sepia_gateway::admin::router(state.clone()))
        .with_state(state.clone());
    multipart::assert_rejections(router, post(), fields, "package field required").await;

    let (status, body) = post_install(&client, &base, &cookie, b"invalid archive".to_vec()).await;
    assert_eq!(status, 400);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("invalid zip")
    );
    // Registration precedes the worker that validates, migrates, stores and reloads.
    assert!(state.plugin_install_jobs.get().is_none());
    assert!(state.plugin_install_jobs.get_for("echo").is_none());
    assert!(store.plugin_records().await.unwrap().is_empty());

    let form = reqwest::multipart::Form::new()
        .text("package", "superseded")
        .part(
            "package",
            reqwest::multipart::Part::bytes(package).file_name("plugin.zip"),
        )
        .text("extra", "ignored");
    let response = post().multipart(form).send().await.unwrap();
    assert_eq!(response.status(), 202);
    let started = response.json().await.unwrap();
    let done = wait_for_install(&client, &base, &cookie, &started).await;
    assert_eq!(done["phase"], "done");
    assert_eq!(store.plugin_records().await.unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_install_per_plugin_runs_at_a_time_and_keeps_its_own_job() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("install-claimed.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let package = package_bytes(&manifest_json(), Some("ok"));

    // Validation waits for the runtime's write lock, so the first job is
    // still running when the second package of the same plugin arrives.
    let runtime = state.plugins.write().await;
    let (status, first) = post_install(&client, &base, &cookie, package.clone()).await;
    assert_eq!(status, 202, "{first}");
    assert_eq!(first["plugin_id"], "echo");

    // A second package of the running plugin is refused, not queued: it
    // would otherwise migrate and store against a record read before the
    // first job's outcome.
    let (status, refused) = post_install(&client, &base, &cookie, package).await;
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["error"]["code"], "plugin_install_busy", "{refused}");

    // Another plugin installs meanwhile; the console of each follows its
    // own plugin's job.
    let mut other_manifest = manifest_json();
    other_manifest["id"] = json!("echo-two");
    other_manifest["name"] = json!("Echo Two");
    let (status, other) = post_install(
        &client,
        &base,
        &cookie,
        package_bytes(&other_manifest, Some("ok")),
    )
    .await;
    assert_eq!(status, 202, "{other}");
    assert_eq!(other["plugin_id"], "echo-two");
    let latest: Value = client
        .get(format!("{base}/api/v1/plugins/install"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(latest["started_at"], other["started_at"], "{latest}");
    assert_eq!(latest["plugin_id"], "echo-two", "{latest}");
    assert_eq!(
        install_job_of(&client, &base, &cookie, "echo").await["started_at"],
        first["started_at"]
    );
    assert_eq!(
        install_job_of(&client, &base, &cookie, "missing").await,
        Value::Null
    );
    drop(runtime);

    let done = wait_for_install(&client, &base, &cookie, &first).await;
    assert_eq!(done["phase"], "done", "{done}");
    let other_done = wait_for_install(&client, &base, &cookie, &other).await;
    assert_eq!(other_done["phase"], "done", "{other_done}");

    // The slot is free again: the next package of the plugin is checked
    // against what the first job stored.
    let installed = install(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("ok")),
    )
    .await;
    assert_eq!(installed.status, 202, "{installed:?}");
    assert_eq!(installed.job["from_version"], "1.0.0", "{installed:?}");
    assert_eq!(installed.job["phase"], "done", "{installed:?}");
    let listed: Value = client
        .get(format!("{base}/api/v1/plugins"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .filter(|plugin| plugin["id"] == "echo")
            .count(),
        1
    );
}

#[tokio::test]
async fn plugin_preview_is_read_only_and_binds_the_package() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("review.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}/api/v1/plugins");
    let (client, cookie) = admin(address, &state).await;
    let mut manifest = manifest_json();
    manifest["http_origins"] = json!(["https://one.example/", "http://two.example:8080"]);
    let upload = |path: &str, bytes| {
        client
            .post(format!("{base}/install{path}"))
            .header("cookie", &cookie)
            .multipart(reqwest::multipart::Form::new().part(
                "package",
                reqwest::multipart::Part::bytes(bytes).file_name("plugin.zip"),
            ))
    };
    let version = store.config_version().await.unwrap();
    // Preview applies the same manifest validation as install: an origin
    // install rejects is reported instead of offering a package that can
    // never be installed.
    let mut rejected = manifest.clone();
    rejected["http_origins"] = json!(["https://one.example/", "https://other.example/path"]);
    assert_eq!(
        upload("/preview", package_bytes(&rejected, Some("ok")))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(state.plugin_install_jobs.get().is_none());
    let package = package_bytes(&manifest, Some("ok"));
    let preview: Value = upload("/preview", package.clone())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        preview["http_origins"],
        json!(["https://one.example", "http://two.example:8080"])
    );
    assert_eq!(preview["http_origins_invalid"], false);
    assert!(preview.get("config").is_none());
    assert_eq!(store.config_version().await.unwrap(), version);
    let digest = preview["sha256"].as_str().unwrap();
    let query = format!("?reviewed_version=1.0.0&reviewed_sha256={digest}");
    let swapped = upload(&query, package_bytes(&manifest, Some("changed")))
        .send()
        .await
        .unwrap();
    assert_eq!(swapped.status(), 409);
    assert!(state.plugin_install_jobs.get().is_none());
    assert!(store.plugin("echo").await.unwrap().is_none());

    let response = upload(&query, package).send().await.unwrap();
    assert_eq!(response.status(), 202);
    let job = response.json::<Value>().await.unwrap();
    let done = wait_for_install(&client, &format!("http://{address}"), &cookie, &job).await;
    assert_eq!(done["phase"], "done");
    let listed: Value = client
        .get(&base)
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed[0]["http_origins"], preview["http_origins"]);
    let enable = |query: &str| {
        client
            .post(format!("{base}/echo/enabled{query}"))
            .header("cookie", &cookie)
            .json(&json!({"enabled": true}))
    };
    let stale = format!("?reviewed_version=2.0.0&reviewed_sha256={digest}");
    assert_eq!(enable(&stale).send().await.unwrap().status(), 409);
    assert!(!store.plugin("echo").await.unwrap().unwrap().enabled);
    assert_eq!(enable(&query).send().await.unwrap().status(), 200);
}

#[tokio::test]
async fn upgrade_review_binds_the_installed_package_and_enabled_state() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("upgrade-review.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;
    let old = package_bytes(&manifest_json(), Some("old"));
    let mut manifest = manifest_json();
    manifest["version"] = json!("2.0.0");
    let candidate = package_bytes(&manifest, Some("new"));
    let digest = sepia_gateway::plugin::parse_package(&candidate)
        .unwrap()
        .sha256;
    let upload = |review: &str| {
        client
            .post(format!("{base}/api/v1/plugins/install?reviewed_version=2.0.0&reviewed_sha256={digest}{review}"))
            .header("cookie", &cookie)
            .multipart(reqwest::multipart::Form::new().part(
                "package",
                reqwest::multipart::Part::bytes(candidate.clone()).file_name("plugin.zip"),
            ))
    };

    install_stored(&client, &base, &cookie, old).await;
    let installed = store.plugin("echo").await.unwrap().unwrap();
    let hash = format!("&reviewed_installed_sha256={}", installed.sha256);
    let disabled = format!("{hash}&reviewed_installed_enabled=false");
    let enabled = format!("{hash}&reviewed_installed_enabled=true");
    // Another administrator enables the same package after a disabled preview.
    store
        .set_plugin_enabled("echo", true, "enabled")
        .await
        .unwrap();
    let wrong = format!("&reviewed_installed_sha256={digest}&reviewed_installed_enabled=true");
    for stale in ["", &hash, &disabled, &wrong] {
        let response = upload(stale).send().await.unwrap();
        assert_eq!(response.status(), 409);
        let body = response.json::<Value>().await.unwrap();
        assert_eq!(body["error"]["code"], "plugin_review_changed");
    }
    assert_eq!(
        state.plugin_install_jobs.get().unwrap().snapshot().version,
        "1.0.0"
    );

    // Pause validation and flip the switch after acceptance in both directions.
    for (review, next, status, reason) in [
        (&enabled, false, "disabled", "before migration"),
        (&disabled, true, "enabled", "during installation"),
    ] {
        let runtime = state.plugins.write().await;
        let accepted = upload(review).send().await.unwrap();
        assert_eq!(accepted.status(), 202);
        let job = accepted.json::<Value>().await.unwrap();
        store
            .set_plugin_enabled("echo", next, status)
            .await
            .unwrap();
        drop(runtime);
        let failed = wait_for_install(&client, &base, &cookie, &job).await;
        assert_eq!(failed["phase"], "failed");
        assert!(failed["error"].as_str().unwrap().contains(reason));
        let retained = store.plugin("echo").await.unwrap().unwrap();
        assert_eq!(retained.sha256, installed.sha256);
        assert_eq!(retained.enabled, next);
    }

    let accepted = upload(&enabled).send().await.unwrap();
    assert_eq!(accepted.status(), 202);
    let job = accepted.json::<Value>().await.unwrap();
    let done = wait_for_install(&client, &base, &cookie, &job).await;
    assert_eq!(done["phase"], "done", "{done}");
    let upgraded = store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(upgraded.sha256, digest);
    assert!(upgraded.enabled);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn install_runs_as_a_job_with_phases() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("install-job.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let base = format!("http://{address}");
    let (client, cookie) = admin(address, &state).await;

    // Before any install there is no job to follow.
    let before = client
        .get(format!("{base}/api/v1/plugins/install"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    let before_status = before.status();
    let allowed = before
        .headers()
        .get("allow")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_string();
    let before = before.text().await.unwrap();
    assert_eq!(before_status, 200, "{before_status} {allowed:?} {before}");
    assert_eq!(before, "null");

    // The package is read and unpacked, then the request answers at once;
    // compiling, storing and reloading the module is the job's.
    let runtime = state.plugins.write().await;
    let started = std::time::Instant::now();
    let accepted = client
        .post(format!("{base}/api/v1/plugins/install"))
        .header("cookie", &cookie)
        .multipart(
            reqwest::multipart::Form::new().part(
                "package",
                reqwest::multipart::Part::bytes(package_bytes(&manifest_json(), Some("ok")))
                    .file_name("plugin.zip"),
            ),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), 202);
    let answered = started.elapsed();
    assert!(
        answered < std::time::Duration::from_secs(1),
        "the install request waited for the job: {answered:?}"
    );
    let job: Value = accepted.json().await.unwrap();
    assert_eq!(job["plugin_id"], "echo");
    assert_eq!(job["version"], "1.0.0");
    assert!(job["from_version"].is_null(), "{job}");
    assert!(
        matches!(
            job["phase"].as_str(),
            Some("validating" | "migrating" | "storing" | "reloading" | "done")
        ),
        "{job}"
    );

    // Keep validation paused until the 202 body and its request guard are gone.
    let version = store.config_version().await.unwrap();
    let maintenance = state.maintenance();
    assert!(
        maintenance
            .enter(std::time::Duration::from_millis(20))
            .await
            .is_err()
    );
    drop(runtime);

    // The job endpoint reaches `done`, and the plugin is listed with the
    // new version.
    let done = wait_for_install(&client, &base, &cookie, &job).await;
    assert_eq!(done["phase"], "done", "{done}");
    assert!(done["error"].is_null(), "{done}");
    // The final version bump runs after the job reports done.
    maintenance
        .enter(std::time::Duration::from_secs(2))
        .await
        .unwrap();
    assert!(store.config_version().await.unwrap() > version);
    let listed: Value = client
        .get(format!("{base}/api/v1/plugins"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let plugin = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["id"] == "echo")
        .expect("the installed plugin is listed");
    assert_eq!(plugin["version"], "1.0.0");
    assert_eq!(plugin["status"], "disabled");
}

// A package that changes both kinds of plugin data before returning its result.
// Its reads check the migration sees its own changes, including deletion.
fn data_migration(version: &str, output: &str) -> Vec<u8> {
    let mut manifest = manifest_json();
    manifest["version"] = json!(version);
    manifest.as_object_mut().unwrap().remove("ui");
    let mut data = String::new();
    let mut calls = String::new();
    for (i, (capability, payload, result)) in [
        ("kv.delete", json!({"key":"old"}), json!({})),
        ("kv.set", json!({"key":"schema","value":version}), json!({})),
        ("kv.get", json!({"key":"schema"}), json!({"value":version})),
        ("kv.keys", json!({}), json!({"keys":["schema"]})),
        ("secret.delete", json!({"key":"old"}), json!({})),
        (
            "secret.set",
            json!({"key":"schema","value":version}),
            json!({}),
        ),
        (
            "secret.get",
            json!({"key":"schema"}),
            json!({"value":version}),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let request = json!({"capability":capability,"payload":payload}).to_string();
        let expected = json!({"ok":true,"result":result}).to_string();
        let ptr = 4096 + 256 * i;
        data.push_str(&format!("(data (i32.const {ptr}) {request:?})\n"));
        calls.push_str(&format!(
            "(local.set $reply (call $call (i32.const {ptr}) (i32.const {})))
             (if (i32.ne (i32.wrap_i64 (local.get $reply)) (i32.const {})) (then unreachable))
             (local.set $ptr (i32.wrap_i64 (i64.shr_u (local.get $reply) (i64.const 32))))\n",
            request.len(),
            expected.len()
        ));
        for (offset, byte) in expected.bytes().enumerate() {
            calls.push_str(&format!(
                "(if (i32.ne (i32.load8_u offset={offset} (local.get $ptr)) (i32.const {byte})) (then unreachable))\n"
            ));
        }
    }
    let wasm = wat::parse_str(format!(
        r#"(module
            (import "env" "host_call" (func $call (param i32 i32) (result i64)))
            (memory (export "memory") 1) (data (i32.const 0) {output:?}) {data}
            (func (export "handle") (param i32 i32) (result i64)
                (local $reply i64) (local $ptr i32) {calls} i64.const {}))"#,
        output.len()
    ))
    .unwrap();
    package_bytes_with_wasm(&manifest, &wasm, None)
}

struct PluginSite {
    _dir: tempfile::TempDir,
    pool: sqlx::SqlitePool,
    state: AppState,
    client: reqwest::Client,
    base: String,
    cookie: String,
}

impl PluginSite {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("plugins.db");
        let store = Store::connect(&path).await.unwrap();
        let state = AppState::for_testing(store).await;
        let address = serve(app(state.clone())).await;
        let (client, cookie) = admin(address, &state).await;
        let pool = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
            .await
            .unwrap();
        Self {
            _dir: dir,
            pool,
            state,
            client,
            base: format!("http://{address}"),
            cookie,
        }
    }

    async fn upgrade(&self, output: &str) -> Value {
        let package = data_migration("2.0.0", output);
        let result = install(&self.client, &self.base, &self.cookie, package).await;
        assert_eq!(result.status, 202, "{result:?}");
        result.job
    }

    /// An upgrade package identical to `data_migration` except the manifest
    /// grants one permission the installed version never declared (#433).
    async fn upgrade_widening(&self, permission: &str) -> Value {
        let package = {
            let mut manifest = manifest_json();
            manifest["version"] = json!("2.0.0");
            manifest.as_object_mut().unwrap().remove("ui");
            manifest["permissions"]
                .as_array_mut()
                .unwrap()
                .push(json!(permission));
            let wasm = wat::parse_str(
                r#"(module
                    (import "env" "host_call" (func $call (param i32 i32) (result i64)))
                    (memory (export "memory") 1) (data (i32.const 0) "{}")
                    (func (export "handle") (param i32 i32) (result i64) i64.const 2))"#,
            )
            .unwrap();
            package_bytes_with_wasm(&manifest, &wasm, None)
        };
        let result = install(&self.client, &self.base, &self.cookie, package).await;
        assert_eq!(result.status, 202, "{result:?}");
        result.job
    }

    async fn seed(&self, enabled: bool) {
        let old = data_migration("1.0.0", "{}");
        install_stored(&self.client, &self.base, &self.cookie, old).await;
        let store = &self.state.store;
        assert!(store.plugin_kv_keys("echo").await.unwrap().is_empty());
        if enabled {
            store
                .set_plugin_enabled("echo", true, "enabled")
                .await
                .unwrap();
        }
        store
            .plugin_kv_set("echo", "schema", "1.0.0")
            .await
            .unwrap();
        store.plugin_kv_set("echo", "old", "keep").await.unwrap();
        let (nonce, value) = self.state.keys.encrypt("fixture").unwrap();
        store
            .plugin_secret_set("echo", "old", &nonce, &value)
            .await
            .unwrap();
    }

    async fn check_version(&self, version: &str, enabled: bool) {
        let store = &self.state.store;
        let record = store.plugin("echo").await.unwrap().unwrap();
        assert_eq!(record.version, version);
        assert_eq!(record.enabled, enabled);
        assert_eq!(
            store
                .plugin_kv_get("echo", "schema")
                .await
                .unwrap()
                .as_deref(),
            Some(version)
        );
        let old = version == "1.0.0";
        assert_eq!(
            store.plugin_kv_get("echo", "old").await.unwrap().is_some(),
            old
        );
        assert_eq!(
            store
                .plugin_secret_get("echo", "old")
                .await
                .unwrap()
                .is_some(),
            old
        );
        let secret = store.plugin_secret_get("echo", "schema").await.unwrap();
        assert_eq!(secret.is_none(), old);
        if let Some((nonce, value)) = secret {
            assert_eq!(&*self.state.keys.decrypt(&nonce, &value).unwrap(), version);
        }
    }
}

#[tokio::test]
async fn upgrade_widening_permissions_disables_the_plugin_until_reviewed() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    // The same upgrade, but the new manifest also grants a permission the
    // installed version never had: the plugin must come back disabled, not
    // silently keep running with the wider trust boundary (#433). The
    // fixture skips the data migration, so only version/enabled are checked.
    let job = site.upgrade_widening("session").await;
    assert_eq!(job["phase"], "done", "{job}");
    let record = site.state.store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(record.version, "2.0.0");
    assert_eq!(record.enabled, false);
    assert_eq!(record.manifest.permissions.last().unwrap(), "session");
    // An administrator re-enabling it is the explicit re-approval.
    let response = site
        .client
        .post(format!("{}/api/v1/plugins/echo/enabled", site.base))
        .header("cookie", &site.cookie)
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let record = site.state.store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(record.version, "2.0.0");
    assert_eq!(record.enabled, true);
}

#[tokio::test]
async fn upgrade_with_unchanged_permissions_keeps_the_enabled_state() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let job = site.upgrade("{}").await;
    assert_eq!(job["phase"], "done", "{job}");
    site.check_version("2.0.0", true).await;
}

#[tokio::test]
async fn upgrade_migration_data_is_discarded_on_guest_failure() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let job = site.upgrade("invalid-json").await;
    assert_eq!(job["phase"], "failed", "{job}");
    assert!(
        job["error"]
            .as_str()
            .unwrap()
            .contains("plugin output json"),
        "{job}"
    );
    site.check_version("1.0.0", true).await;
    let job = site.upgrade("{}").await;
    assert_eq!(job["phase"], "done", "{job}");
    site.check_version("2.0.0", true).await;
}

#[tokio::test]
async fn upgrade_migration_data_commits_only_with_the_package() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    sqlx::query("CREATE TRIGGER fail_package BEFORE UPDATE OF version ON plugins BEGIN SELECT RAISE(ABORT, 'package refused'); END")
        .execute(&site.pool).await.unwrap();
    let job = site.upgrade("{}").await;
    assert_eq!(job["phase"], "failed", "{job}");
    assert!(
        job["error"].as_str().unwrap().contains("package refused"),
        "{job}"
    );
    site.check_version("1.0.0", true).await;
}

#[tokio::test]
async fn zero_row_package_replacement_rolls_back_without_announcing_a_commit() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let version = site.state.store.config_version().await.unwrap();
    let mut events = site.state.events.subscribe();
    // IGNORE skips the replacement but does not itself roll back the trigger's write.
    sqlx::query(
        "CREATE TRIGGER skip_package BEFORE UPDATE OF version ON plugins BEGIN
           UPDATE plugin_kv SET value = 'partial' WHERE plugin_id = OLD.id AND key = 'schema';
           SELECT RAISE(IGNORE);
         END",
    )
    .execute(&site.pool)
    .await
    .unwrap();
    let job = site.upgrade("{}").await;
    assert_eq!(job["phase"], "failed", "{job}");
    assert_eq!(job["stored"], false, "{job}");
    assert_eq!(
        job["error"],
        "plugin changed during installation, review it again"
    );
    site.check_version("1.0.0", true).await;
    assert_eq!(site.state.store.config_version().await.unwrap(), version);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn upgrade_migration_data_storage_failure_rolls_back_every_write() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    sqlx::query("CREATE TRIGGER fail_secret BEFORE INSERT ON plugin_secrets BEGIN SELECT RAISE(ABORT, 'write refused'); END")
        .execute(&site.pool).await.unwrap();
    let job = site.upgrade("{}").await;
    assert_eq!(job["phase"], "failed", "{job}");
    site.check_version("1.0.0", true).await;
}

#[tokio::test]
async fn disabled_upgrade_migrates_before_storing_without_enabling() {
    let site = PluginSite::new().await;
    site.seed(false).await;
    let job = site.upgrade("invalid-json").await;
    assert_eq!(job["phase"], "failed", "{job}");
    site.check_version("1.0.0", false).await;
    let job = site.upgrade("{}").await;
    assert_eq!(job["phase"], "done", "{job}");
    site.check_version("2.0.0", false).await;
    let response = site
        .client
        .post(format!("{}/api/v1/plugins/echo/enabled", site.base))
        .header("cookie", &site.cookie)
        .json(&json!({"enabled":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    site.check_version("2.0.0", true).await;
}

#[tokio::test]
async fn plugin_mutations_reject_non_manifest_ids_without_changing_the_installation() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let store = &site.state.store;
    let before = store.plugin("echo").await.unwrap().unwrap();
    let job = install_job_of(&site.client, &site.base, &site.cookie, "echo").await;
    let version = store.config_version().await.unwrap();
    let mut events = site.state.events.subscribe();

    // A missing row can also yield 400 on DELETE. Require the manifest's ID
    // rejection, not an error from trying to update the database.
    let mut manifest = manifest_json();
    manifest["id"] = json!("echo ");
    let bytes = package_bytes(&manifest, Some("ok"));
    let (status, rejection) = post_install(&site.client, &site.base, &site.cookie, bytes).await;
    assert_eq!(status, 400);
    for id in [
        "echo%20",
        "%20echo",
        "Echo",
        "e",
        "1echo",
        "echo_",
        "echo%C3%A9",
        &"a".repeat(65),
    ] {
        let url = format!("{}/api/v1/plugins/{id}", site.base);
        for request in [
            site.client
                .put(format!("{url}/config"))
                .json(&json!({"changed":true})),
            site.client
                .post(format!("{url}/enabled"))
                .json(&json!({"enabled":false})),
            site.client.delete(&url),
        ] {
            let response = request.header("cookie", &site.cookie).send().await.unwrap();
            assert_eq!(response.status(), 400, "{}", response.url());
            assert_eq!(response.json::<Value>().await.unwrap(), rejection, "{id}");
        }
    }
    for id in ["a0", &"a-".repeat(32)] {
        let response = site
            .client
            .put(format!("{}/api/v1/plugins/{id}/config", site.base))
            .header("cookie", &site.cookie)
            .json(&json!({}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{id}");
    }
    site.check_version("1.0.0", true).await;
    let after = store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(after.status, before.status);
    assert_eq!(after.config, before.config);
    assert_eq!(after.updated_at, before.updated_at);
    assert_eq!(
        install_job_of(&site.client, &site.base, &site.cookie, "echo").await,
        job
    );
    assert_eq!(store.config_version().await.unwrap(), version);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}

#[tokio::test]
async fn unpacked_install_rejects_an_invalid_id_before_registering_a_job() {
    use sepia_gateway::plugin_install::{InstallRefusal, InstalledReview, start_install};

    let site = PluginSite::new().await;
    let mut package = sepia_gateway::plugin::parse_package(&data_migration("1.0.0", "{}")).unwrap();
    package.manifest.id.push(' ');
    let result = start_install(&site.state, package, InstalledReview::Unreviewed).await;
    assert!(matches!(result, Err(InstallRefusal::Rejected(_))));
    assert!(site.state.plugin_install_jobs.get().is_none());
}

#[tokio::test]
async fn plugin_slot_protects_upgrade_against_uninstall_and_toggle() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let runtime = site.state.plugins.write().await;
    let package = data_migration("2.0.0", "{}");
    let (status, job) = post_install(&site.client, &site.base, &site.cookie, package).await;
    assert_eq!(status, 202);
    let url = format!("{}/api/v1/plugins/echo", site.base);
    // A padded ID must not be trimmed into a conflict on the real slot.
    let padded = site
        .client
        .put(format!("{url}%20/config"))
        .header("cookie", &site.cookie)
        .json(&json!({"changed":true}))
        .timeout(std::time::Duration::from_secs(2))
        .send()
        .await
        .unwrap();
    assert_eq!(padded.status(), 400);
    for request in [
        site.client.delete(&url),
        site.client
            .put(format!("{url}/config"))
            .json(&json!({"changed":true})),
        site.client
            .post(format!("{url}/enabled"))
            .json(&json!({"enabled":false})),
    ] {
        let reply = request
            .header("cookie", &site.cookie)
            .timeout(std::time::Duration::from_secs(2))
            .send()
            .await;
        let status = reply.ok().map(|r| r.status().as_u16());
        let retained = site.state.store.plugin("echo").await.unwrap().unwrap();
        assert_eq!((status, retained.status.as_str()), (Some(409), "enabled"));
    }
    drop(runtime);
    let done = wait_for_install(&site.client, &site.base, &site.cookie, &job).await;
    assert_eq!(done["phase"], "done", "{done}");
    site.check_version("2.0.0", true).await;
    let response = site
        .client
        .delete(&url)
        .header("cookie", &site.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(site.state.store.plugin("echo").await.unwrap().is_none());
}

#[tokio::test]
async fn plugin_slot_rejects_late_unreviewed_replacements() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let runtime = site.state.plugins.write().await;
    // A no-op migration isolates a zero-row replacement from host storage errors.
    let mut manifest = manifest_json();
    manifest["version"] = json!("2.0.0");
    let package = package_bytes(&manifest, Some("ok"));
    let (status, job) = post_install(&site.client, &site.base, &site.cookie, package).await;
    assert_eq!(status, 202);
    let store = &site.state.store;
    store.delete_plugin("echo").await.unwrap();
    drop(runtime);
    let failed = wait_for_install(&site.client, &site.base, &site.cookie, &job).await;
    assert_eq!(failed["phase"], "failed", "{failed}");
    assert!(store.plugin("echo").await.unwrap().is_none());
}

#[tokio::test]
async fn plugin_config_requires_an_existing_writable_row() {
    let site = PluginSite::new().await;
    let save = || {
        site.client
            .put(format!("{}/api/v1/plugins/echo/config", site.base))
            .header("cookie", &site.cookie)
            .json(&json!({"changed":true}))
            .send()
    };
    assert_eq!(save().await.unwrap().status(), 404);
    site.seed(false).await;
    let store = &site.state.store;
    let version = store.config_version().await.unwrap();
    let mut events = site.state.events.subscribe();
    sqlx::query("CREATE TRIGGER skip_config BEFORE UPDATE OF config ON plugins BEGIN SELECT RAISE(IGNORE); END")
        .execute(&site.pool).await.unwrap();
    assert!(!save().await.unwrap().status().is_success());
    sqlx::query("DROP TRIGGER skip_config")
        .execute(&site.pool)
        .await
        .unwrap();
    store
        .set_plugin_enabled("echo", false, "uninstalling")
        .await
        .unwrap();
    assert_eq!(save().await.unwrap().status(), 409);
    assert_eq!(
        store.plugin("echo").await.unwrap().unwrap().config,
        json!({})
    );
    assert_eq!(store.config_version().await.unwrap(), version);
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn plugin_slot_refuses_upgrades_during_interrupted_uninstall_but_allows_retry() {
    let site = PluginSite::new().await;
    site.seed(false).await;
    let store = &site.state.store;
    store
        .set_plugin_enabled("echo", false, "uninstalling")
        .await
        .unwrap();
    let package = data_migration("2.0.0", "{}");
    let (status, _) = post_install(&site.client, &site.base, &site.cookie, package).await;
    assert_eq!(status, 409);
    let response = site
        .client
        .delete(format!("{}/api/v1/plugins/echo", site.base))
        .header("cookie", &site.cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(store.plugin("echo").await.unwrap().is_none());
}

#[tokio::test]
async fn stored_upgrade_reload_failure_announces_the_committed_change() {
    let site = PluginSite::new().await;
    site.seed(true).await;
    let store = &site.state.store;
    // Keep the package valid; make a second row unreadable only after the
    // replacement. reload() then fails while loading all modules.
    let mut other = store.plugin("echo").await.unwrap().unwrap();
    other.id = "other".into();
    other.manifest.id = other.id.clone();
    store.insert_plugin(&other, false).await.unwrap();
    sqlx::query("CREATE TRIGGER fail_reload AFTER UPDATE OF version ON plugins BEGIN UPDATE plugins SET config = '{' WHERE id = 'other'; END")
        .execute(&site.pool).await.unwrap();
    let runtime = site.state.plugins.write().await;
    let package = data_migration("2.0.0", "{}");
    let (status, job) = post_install(&site.client, &site.base, &site.cookie, package).await;
    assert_eq!(status, 202);
    let mut events = site.state.events.subscribe();
    let version = store.config_version().await.unwrap();
    drop(runtime);
    let failed = wait_for_install(&site.client, &site.base, &site.cookie, &job).await;
    assert_eq!(failed["phase"], "failed", "{failed}");
    sqlx::query("UPDATE plugins SET config = '{}' WHERE id = 'other'")
        .execute(&site.pool)
        .await
        .unwrap();
    site.check_version("2.0.0", true).await;
    assert_eq!(failed["stored"], true, "{failed}");
    assert_eq!(store.config_version().await.unwrap(), version + 1);
    assert_eq!(events.try_recv().unwrap(), ["plugins"]);
    assert!(events.try_recv().is_err());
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
    fn migration_package_with_kv(version: &str, key: &str, value: &str) -> Vec<u8> {
        let mut manifest = manifest_json();
        manifest["version"] = json!(version);
        manifest.as_object_mut().unwrap().remove("ui");
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options: zip::write::FileOptions<'_, ()> = Default::default();
        zip.start_file("manifest.json", options).unwrap();
        zip.write_all(manifest.to_string().as_bytes()).unwrap();
        zip.start_file("plugin.wasm", options).unwrap();
        let call = json!({
            "capability": "kv.set",
            "payload": {"key": key, "value": value}
        })
        .to_string();
        let escaped_call = call
            .bytes()
            .map(|byte| format!("\\{byte:02x}"))
            .collect::<String>();
        let packed = (512_i64 << 32) | 2;
        let wat = format!(
            "(module
                (import \"env\" \"host_call\" (func $call (param i32 i32) (result i64)))
                (memory (export \"memory\") 1)
                (data (i32.const 0) \"{escaped_call}\")
                (data (i32.const 512) \"{{}}\")
                (func (export \"handle\") (param i32 i32) (result i64)
                    (drop (call $call (i32.const 0) (i32.const {})))
                    i64.const {packed}))",
            call.len(),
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
    install_stored(&client, &base, &cookie, old).await;
    store
        .set_plugin_enabled("echo", true, "enabled")
        .await
        .unwrap();
    state.plugins.reload_from_store(&store).await.unwrap();
    let upgraded = install(&client, &base, &cookie, migration_package("2.0.0", "{}")).await;
    assert_eq!(upgraded.status, 202, "{upgraded:?}");
    assert_eq!(upgraded.job["phase"], "done", "{upgraded:?}");
    assert_eq!(upgraded.job["from_version"], "1.0.0");
    assert_eq!(
        store.plugin("echo").await.unwrap().unwrap().version,
        "2.0.0"
    );

    store
        .plugin_kv_set("echo", "legacy", "old-value")
        .await
        .unwrap();
    store
        .set_plugin_enabled("echo", false, "disabled")
        .await
        .unwrap();
    let disabled_upgrade = install(
        &client,
        &base,
        &cookie,
        migration_package_with_kv("2.5.0", "migrated", "new-value"),
    )
    .await;
    assert_eq!(disabled_upgrade.status, 202, "{disabled_upgrade:?}");
    assert_eq!(
        disabled_upgrade.job["phase"], "done",
        "{disabled_upgrade:?}"
    );
    let disabled_record = store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(disabled_record.version, "2.5.0");
    assert_eq!(
        store
            .plugin_kv_get("echo", "migrated")
            .await
            .unwrap()
            .as_deref(),
        Some("new-value"),
        "disabled upgrades still invoke plugin.migrate"
    );
    assert_eq!(
        store
            .plugin_kv_get("echo", "legacy")
            .await
            .unwrap()
            .as_deref(),
        Some("old-value")
    );
    assert!(!disabled_record.enabled);
    assert_eq!(disabled_record.status, "disabled");
    store
        .set_plugin_enabled("echo", true, "enabled")
        .await
        .unwrap();
    state.plugins.reload_from_store(&store).await.unwrap();

    // The new module's migration fails inside the job: the record is stored
    // only after the migration succeeded, so the job ends failed and the
    // previously installed version stays active.
    let failed = install(
        &client,
        &base,
        &cookie,
        migration_package("3.0.0", "invalid-json"),
    )
    .await;
    assert_eq!(failed.status, 202, "{failed:?}");
    assert_eq!(failed.job["phase"], "failed", "{failed:?}");
    assert_eq!(failed.job["from_version"], "2.5.0");
    assert!(
        failed.job["error"]
            .as_str()
            .is_some_and(|error| error.starts_with("plugin migration failed")),
        "{failed:?}"
    );
    let retained = store.plugin("echo").await.unwrap().unwrap();
    assert_eq!(retained.version, "2.5.0");
    assert_eq!(retained.status, "enabled");
    assert!(retained.enabled);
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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(
            &manifest_json(),
            Some("<html><head></head><body>echo</body></html>"),
        ),
    )
    .await;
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
    assert_eq!(downgrade.status, 400, "{downgrade:?}");
    assert!(downgrade.job.is_null());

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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes_with_ui_assets(&manifest_json(), &assets),
    )
    .await;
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
    install_stored(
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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest_json(), Some("<html>echo</html>")),
    )
    .await;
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
    install_stored(
        &client,
        &base,
        &cookie,
        package_bytes(&manifest, Some("<html>echo</html>")),
    )
    .await;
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
    install_stored(client, base, cookie, probe_package(target)).await;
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
        state.plugins.reload_from_store(&store).await.unwrap();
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
        state.plugins.reload_from_store(&store).await.unwrap();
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
    state.plugins.reload_from_store(&store).await.unwrap();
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
    install_stored(&client, &base, &cookie, probe_package(target)).await;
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

#[tokio::test]
async fn plugin_kv_writes_are_capped_by_rows_bytes_and_value_size() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("kv-quota.db"))
        .await
        .unwrap();
    // The kv table references plugins(id); install minimal records first.
    async fn seed_plugin(store: &Store, id: &str) {
        let mut manifest: sepia_gateway::plugin::Manifest =
            serde_json::from_value(manifest_json()).unwrap();
        manifest.id = id.into();
        let record = sepia_gateway::store::PluginRecord {
            id: id.into(),
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            enabled: false,
            status: "stored".into(),
            manifest,
            config: json!({}),
            wasm: WASM.to_vec(),
            ui_bundle: json!({}),
            sha256: "fixture".into(),
            installed_at: "2027-01-02T00:00:00Z".into(),
            updated_at: "2027-01-02T00:00:00Z".into(),
        };
        store.insert_plugin(&record, false).await.unwrap();
    }
    seed_plugin(&store, "echo").await;
    seed_plugin(&store, "other").await;
    seed_plugin(&store, "bytey").await;
    // A single stored value cannot exceed 256 KiB.
    let oversize = "x".repeat(256 * 1024 + 1);
    let error = store
        .plugin_kv_set("echo", "big", &oversize)
        .await
        .unwrap_err();
    assert_eq!(error, "plugin KV value exceeds 256 KiB");
    // A key cannot exceed 1 KiB.
    let long_key = "k".repeat(1025);
    let error = store
        .plugin_kv_set("echo", &long_key, "v")
        .await
        .unwrap_err();
    assert_eq!(error, "plugin KV key exceeds 1 KiB");
    // Up to the row cap everything fits, and overwriting an existing key
    // never counts as a new row.
    for index in 0..1024 {
        store
            .plugin_kv_set("echo", &format!("key{index}"), "v")
            .await
            .unwrap();
    }
    let error = store.plugin_kv_set("echo", "extra", "v").await.unwrap_err();
    assert_eq!(error, "plugin KV quota exceeded");
    store
        .plugin_kv_set("echo", "key0", "replaced")
        .await
        .unwrap();
    // A second plugin has its own row budget.
    store.plugin_kv_set("other", "extra", "v").await.unwrap();
    // The per-plugin byte cap: fifteen 256 KiB rows fit with their keys;
    // the sixteenth crosses 4 MiB and is rejected.
    let near_cap = "y".repeat(256 * 1024);
    for index in 0..15 {
        store
            .plugin_kv_set("bytey", &format!("blob{index}"), &near_cap)
            .await
            .unwrap();
    }
    let error = store
        .plugin_kv_set("bytey", "blob15", &near_cap)
        .await
        .unwrap_err();
    assert_eq!(error, "plugin KV quota exceeded");
    // Overwriting an existing row with a same-size value never trips the cap.
    store
        .plugin_kv_set("bytey", "blob0", &near_cap)
        .await
        .unwrap();
}

#[tokio::test]
async fn one_invocation_cannot_write_kv_past_the_host_budget() {
    // A guest that loops kv.set inside one callback must hit the host-side
    // per-invocation budget (#418): the writes do not consume wasm fuel or
    // epoch time, so only a host-side cap bounds them.
    let mut manifest = manifest_json();
    manifest.as_object_mut().unwrap().remove("ui");
    // Sixty-four capped writes plus the reads they perform must fit the
    // invocation budget; the reference manifest's 2 s is too tight here.
    let call = json!({"capability":"kv.set", "payload":{"key":"loop", "value":"v"}}).to_string();
    let escaped_call: String = call.bytes().map(|byte| format!("\\{byte:02x}")).collect();
    // The loop keeps writing until the host answers with an error: the
    // response's 7th byte is 'f' (102) in {"ok":false and 't' in {"ok":true.
    // Output is `{}` at offset 512.
    let packed = (512_i64 << 32) | 2;
    let wasm = wat::parse_str(format!(
        r#"(module
            (import "env" "host_call" (func $call (param i32 i32) (result i64)))
            (memory (export "memory") 1)
            (data (i32.const 0) "{escaped_call}")
            (data (i32.const 512) "\7b\7d")
            (func (export "handle") (param i32 i32) (result i64)
                (local $reply i64) (local $ptr i32)
                (loop $again
                    (local.set $reply (call $call (i32.const 0) (i32.const {})))
                    (local.set $ptr (i32.wrap_i64 (i64.shr_u (local.get $reply) (i64.const 32))))
                    (br_if $again (i64.eqz (local.get $reply)))
                    (br_if $again (i32.ne (i32.load8_u (local.get $ptr)) (i32.const 102)))
                )
                i64.const {packed}))"#,
        call.len(),
    ))
    .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("kv-budget.db"))
        .await
        .unwrap();
    let state = AppState::for_testing(store.clone()).await;
    let address = serve(app(state.clone())).await;
    let (client, cookie) = admin(address, &state).await;
    install_stored(
        &client,
        &format!("http://{address}"),
        &cookie,
        package_bytes_with_wasm(&manifest, &wasm, None),
    )
    .await;
    store
        .set_plugin_enabled("echo", true, "enabled")
        .await
        .unwrap();
    state.plugins.reload_from_store(&store).await.unwrap();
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
            json!({"path":"echo", "body":{}}),
            None,
            None,
            None,
        )
        .await;
    // The guest sees the budget error as an ordinary capability response
    // and stops on its own; the invocation itself must not fail. The full
    // 64-write budget plus the reads can brush the 2 s wall clock on slower
    // hosts, so a timeout after the writes landed is also acceptable — what
    // is never acceptable is the row missing (no write went through) or the
    // loop trapping forever.
    let ok = result.is_ok() || matches!(&result, Err(error) if error.contains("timed out"));
    assert!(ok, "{result:?}");
    let keys = store.plugin_kv_keys("echo").await.unwrap();
    assert_eq!(
        keys,
        vec!["loop".to_string()],
        "one row, overwritten in place"
    );
}
