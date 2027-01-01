use axum::{Json, Router, extract::State, response::IntoResponse, routing::get};
use sepia_gateway::{
    KeyStore, Store, self_update,
    self_update::{
        CURRENT_VERSION, current_version, platform_artifact, read_marker, staged_binary_path,
        updates_directory,
    },
    server::{AppState, app},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use tokio::net::TcpListener;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

fn newer_version() -> String {
    let mut version = current_version();
    version.minor += 1;
    version.to_string()
}

fn package_prefix(version: &str) -> String {
    format!("sepia-{version}-{}", platform_artifact().unwrap())
}

fn archive_bytes_entries(_version: &str, entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (path, contents) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, path, *contents).unwrap();
    }
    let raw = builder.into_inner().unwrap();
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    std::io::Write::write_all(&mut encoder, &raw).unwrap();
    encoder.finish().unwrap()
}

fn archive_bytes(version: &str, binary: &[u8], frontend: &[u8]) -> Vec<u8> {
    let prefix = package_prefix(version);
    let binary_path = format!("{prefix}/bin/{}", self_update::binary_name());
    let frontend_path = format!("{prefix}/frontend/dist/index.html");
    let license_path = format!("{prefix}/LICENSE");
    archive_bytes_entries(
        version,
        &[
            (&binary_path, binary),
            (&frontend_path, frontend),
            (&license_path, b"license".as_slice()),
        ],
    )
}

#[derive(Clone)]
struct MockRelease {
    version: String,
    archive: Vec<u8>,
    checksum: String,
    notes: String,
}

impl MockRelease {
    fn new(version: &str, binary: &[u8], frontend: &[u8], checksum_override: Option<&str>) -> Self {
        let archive = archive_bytes(version, binary, frontend);
        let checksum = checksum_override
            .map(str::to_string)
            .unwrap_or_else(|| hex::encode(Sha256::digest(&archive)));
        Self {
            version: version.into(),
            archive,
            checksum,
            notes: "self-update test release".into(),
        }
    }

    fn from_archive(version: &str, archive: Vec<u8>) -> Self {
        let checksum = hex::encode(Sha256::digest(&archive));
        Self {
            version: version.into(),
            archive,
            checksum,
            notes: "self-update test release".into(),
        }
    }

    fn body(&self, base: &str) -> Value {
        let prefix = package_prefix(&self.version);
        let archive_name = format!("{prefix}.tar.gz");
        json!({
            "tag_name": format!("v{}", self.version),
            "body": self.notes,
            "published_at": "2026-11-19T00:00:00Z",
            "html_url": format!("{base}/release"),
            "assets": [
                {"name": archive_name, "browser_download_url": format!("{base}/download/{archive_name}")},
                {"name": format!("{archive_name}.sha256"), "browser_download_url": format!("{base}/download/{archive_name}.sha256")},
            ]
        })
    }
}

async fn mock_release_server(release: MockRelease) -> SocketAddr {
    let handler = get(
        move |State(release): State<MockRelease>, request: axum::extract::Request| {
            let release = release.clone();
            async move {
                let path = request.uri().path().to_string();
                let prefix = package_prefix(&release.version);
                if path == "/latest" {
                    let base = format!(
                        "http://{}",
                        request
                            .headers()
                            .get("host")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("127.0.0.1")
                    );
                    Json(release.body(&base)).into_response()
                } else if path == format!("/download/{prefix}.tar.gz") {
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/gzip")],
                        release.archive.clone(),
                    )
                        .into_response()
                } else if path == format!("/download/{prefix}.tar.gz.sha256") {
                    format!("{}  {prefix}.tar.gz\n", release.checksum).into_response()
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }
        },
    );
    serve(Router::new().fallback(handler).with_state(release)).await
}

// Keep the TempDir alive in the caller: dropping it deletes the SQLite files
// while pooled connections still reference them (disk I/O errors on Linux).
async fn gateway(directory: &std::path::Path) -> (SocketAddr, String) {
    let store = Store::connect(&directory.join("self-update.db"))
        .await
        .unwrap();
    let state = AppState {
        store: store.clone(),
        keys: KeyStore::testing(),
        http: std::sync::Arc::new(std::sync::Mutex::new((10, reqwest::Client::new()))),
        bootstrap_token: "bootstrap".into(),
        data_directory: directory.to_path_buf(),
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
    client
        .post(url("/api/v1/auth/bootstrap"))
        .json(&json!({"username":"admin","password":"correct horse","token":"bootstrap"}))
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
    (address, cookie)
}

fn stage_fixture(directory: &std::path::Path, version: &str) {
    let binary = staged_binary_path(directory, version);
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::write(&binary, b"staged binary").unwrap();
    let frontend = updates_directory(directory)
        .join(version)
        .join("frontend/dist");
    std::fs::create_dir_all(&frontend).unwrap();
    std::fs::write(frontend.join("index.html"), b"<html>").unwrap();
    let marker = json!({"version": version, "staged_at": "2026-11-19T00:00:00Z"});
    std::fs::create_dir_all(updates_directory(directory)).unwrap();
    std::fs::write(
        updates_directory(directory).join("current.json"),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn version_is_public_and_update_requires_a_session() {
    let directory = tempfile::tempdir().unwrap();
    let (address, cookie) = gateway(directory.path()).await;
    let client = reqwest::Client::new();
    let url = |path: &str| format!("http://{address}{path}");
    let version: Value = client
        .get(url("/api/v1/version"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(version["version"], CURRENT_VERSION);
    let denied = client.post(url("/api/v1/update")).send().await.unwrap();
    assert_eq!(denied.status(), 401);
    let denied_check = client
        .get(url("/api/v1/update/check"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_check.status(), 401);
    let source_guard = ENV_LOCK.lock().await;
    // SAFETY: single-threaded env access while the lock is held.
    unsafe { std::env::set_var("SEPIA_UPDATE_SOURCE", "http://127.0.0.1:1/latest") };
    let unreachable = client
        .get(url("/api/v1/update/check"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    unsafe { std::env::remove_var("SEPIA_UPDATE_SOURCE") };
    drop(source_guard);
    assert_eq!(unreachable.status(), 502);
    let body: Value = unreachable.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("update source unreachable")
    );
}

#[tokio::test]
async fn check_reports_a_newer_release_from_the_configured_source() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"binary", b"<html>", None);
    let source_address = mock_release_server(release).await;
    let directory = tempfile::tempdir().unwrap();
    let (address, cookie) = gateway(directory.path()).await;
    let source_guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var(
            "SEPIA_UPDATE_SOURCE",
            format!("http://{source_address}/latest"),
        )
    };
    let response = reqwest::Client::new()
        .get(format!("http://{address}/api/v1/update/check"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    unsafe { std::env::remove_var("SEPIA_UPDATE_SOURCE") };
    drop(source_guard);
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["current_version"], CURRENT_VERSION);
    assert_eq!(body["latest_version"], version);
    assert_eq!(body["update_available"], true);
    assert_eq!(body["platform_supported"], true);
    assert_eq!(body["release_notes"], "self-update test release");
    assert_eq!(body["published_at"], "2026-11-19T00:00:00Z");

    // The same lookup feeds the topbar hint, which every signed-in role
    // reads without contacting the release source again.
    let denied_hint = reqwest::Client::new()
        .get(format!("http://{address}/api/v1/update/hint"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied_hint.status(), 401);
    let hint: Value = reqwest::Client::new()
        .get(format!("http://{address}/api/v1/update/hint"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hint["refreshing"], false, "fresh from the check above");
    assert_eq!(hint["hint"]["latest_version"], version);
    assert_eq!(hint["hint"]["update_available"], true);
    assert_eq!(hint["hint"]["error"], Value::Null);
}

#[tokio::test]
async fn stage_release_verifies_checksum_and_stages_binary_and_frontend() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"new binary", b"<html>new</html>", None);
    let source_address = mock_release_server(release.clone()).await;
    let base = format!("http://{source_address}");
    let parsed = self_update::parse_release(&release.body(&base)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();
    self_update::stage_release(
        &client,
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await
    .0
    .unwrap();
    let binary = staged_binary_path(directory.path(), &version);
    assert_eq!(std::fs::read(&binary).unwrap(), b"new binary");
    let marker = read_marker(directory.path()).unwrap();
    assert_eq!(marker.version, version);
    assert!(
        marker.directory.is_some(),
        "new markers name their immutable staging directory"
    );
    let (handoff_binary, handoff_frontend) = self_update::handoff_target(directory.path()).unwrap();
    assert_eq!(handoff_binary, binary);
    assert_eq!(
        std::fs::read(handoff_frontend.join("index.html")).unwrap(),
        b"<html>new</html>"
    );
    assert!(
        !updates_directory(directory.path())
            .join(".download-")
            .exists()
    );
}

/// A route that answers nothing (a dead accelerator): the official URL
/// behind it must still carry the download.
async fn dead_route_server() -> SocketAddr {
    serve(
        Router::new()
            .fallback(|| async { (axum::http::StatusCode::BAD_GATEWAY, "mirror is down") }),
    )
    .await
}

#[tokio::test]
async fn a_dead_accelerator_route_fails_over_to_the_official_download() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"new binary", b"<html>new</html>", None);
    let source_address = mock_release_server(release.clone()).await;
    let base = format!("http://{source_address}");
    let parsed = self_update::parse_release(&release.body(&base)).unwrap();
    let (archive_url, _, _) = self_update::release_asset_urls(&parsed).unwrap();
    let dead = dead_route_server().await;
    let directory = tempfile::tempdir().unwrap();
    let (result, _) = self_update::stage_release(
        &reqwest::Client::new(),
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[format!("http://{dead}/{archive_url}")],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    result.unwrap();
    let binary = staged_binary_path(directory.path(), &version);
    assert_eq!(std::fs::read(&binary).unwrap(), b"new binary");
}

#[tokio::test]
async fn mirror_probe_measures_every_route_of_the_newest_release() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"binary", b"<html>", None);
    let source_address = mock_release_server(release).await;
    let directory = tempfile::tempdir().unwrap();
    let (address, cookie) = gateway(directory.path()).await;
    let _guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var(
            "SEPIA_UPDATE_SOURCE",
            format!("http://{source_address}/latest"),
        )
    };
    let denied = reqwest::Client::new()
        .post(format!("http://{address}/api/v1/update/mirrors/probe"))
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), 401);
    let body: Value = reqwest::Client::new()
        .post(format!("http://{address}/api/v1/update/mirrors/probe"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let results = body["results"].as_array().unwrap();
    // Accelerators proxy GitHub only: this source hosts its own archive, so
    // the built-in mirrors are neither probed nor reported.
    assert_eq!(results.len(), 1, "{body}");
    let official = &results[0];
    assert!(official["mirror"].is_null(), "{official}");
    assert_eq!(
        official["url"],
        format!(
            "http://{source_address}/download/{}",
            package_prefix(&version)
        ) + ".tar.gz"
    );
    assert!(
        official["bytes_per_second"].as_f64().unwrap() > 0.0,
        "{official}"
    );
    assert!(official["error"].is_null(), "{official}");
    // A failing or missing source is reported, never a 500.
    unsafe { std::env::set_var("SEPIA_UPDATE_SOURCE", "http://127.0.0.1:9/latest") };
    let failed = reqwest::Client::new()
        .post(format!("http://{address}/api/v1/update/mirrors/probe"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), 502);
}

#[tokio::test]
async fn staging_a_second_release_replaces_the_marker() {
    // The second in-app update used to fail on Windows because publishing the
    // marker with `rename` cannot replace the existing current.json there.
    let client = reqwest::Client::new();
    let directory = tempfile::tempdir().unwrap();
    for offset in [1u64, 2] {
        let mut version = current_version();
        version.minor += offset;
        let release = MockRelease::new(&version.to_string(), b"binary", b"<html>", None);
        let source_address = mock_release_server(release.clone()).await;
        let base = format!("http://{source_address}");
        let parsed = self_update::parse_release(&release.body(&base)).unwrap();
        self_update::stage_release(
            &client,
            directory.path(),
            &parsed,
            &Default::default(),
            &Default::default(),
            &[],
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .0
        .unwrap();
        let marker = read_marker(directory.path()).unwrap();
        assert_eq!(marker.version, version.to_string());
    }
    let leftovers = std::fs::read_dir(updates_directory(directory.path()))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().starts_with(".current-"))
        .count();
    assert_eq!(leftovers, 0, "temporary marker files must not survive");
}

#[tokio::test]
async fn stage_release_rejects_a_checksum_mismatch_without_staging() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"binary", b"<html>", Some(&"0".repeat(64)));
    let source_address = mock_release_server(release.clone()).await;
    let base = format!("http://{source_address}");
    let parsed = self_update::parse_release(&release.body(&base)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();
    let error = self_update::stage_release(
        &client,
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await
    .0
    .unwrap_err();
    assert!(error.contains("SHA256 mismatch"), "{error}");
    assert!(read_marker(directory.path()).is_none());
    assert!(!staged_binary_path(directory.path(), &version).exists());
    assert!(
        !updates_directory(directory.path())
            .join(".download-")
            .exists()
    );
}

#[tokio::test]
async fn staging_the_same_version_again_preserves_the_complete_previous_update() {
    let version = newer_version();
    let directory = tempfile::tempdir().unwrap();
    let client = reqwest::Client::new();

    let original = MockRelease::new(&version, b"old binary", b"<html>old</html>", None);
    let original_address = mock_release_server(original.clone()).await;
    let base = format!("http://{original_address}");
    let parsed = self_update::parse_release(&original.body(&base)).unwrap();
    self_update::stage_release(
        &client,
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await
    .0
    .unwrap();
    let first_marker = read_marker(directory.path()).unwrap();
    let first_directory =
        updates_directory(directory.path()).join(first_marker.directory.as_ref().unwrap());
    let (first_binary, first_frontend) = self_update::handoff_target(directory.path()).unwrap();
    assert_eq!(std::fs::read(&first_binary).unwrap(), b"old binary");

    // A same-version retry whose archive stops after writing the binary must
    // not touch the directory the valid marker still references.
    let prefix = package_prefix(&version);
    let binary_path = format!("{prefix}/bin/{}", self_update::binary_name());
    let incomplete = MockRelease::from_archive(
        &version,
        archive_bytes_entries(&version, &[(&binary_path, b"partial binary".as_slice())]),
    );
    let incomplete_address = mock_release_server(incomplete.clone()).await;
    let base = format!("http://{incomplete_address}");
    let parsed = self_update::parse_release(&incomplete.body(&base)).unwrap();
    let error = self_update::stage_release(
        &client,
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await
    .0
    .unwrap_err();
    assert!(error.contains("no frontend bundle"), "{error}");
    let unchanged_marker = read_marker(directory.path()).unwrap();
    assert_eq!(unchanged_marker.directory, first_marker.directory);
    let (unchanged_binary, unchanged_frontend) =
        self_update::handoff_target(directory.path()).unwrap();
    assert_eq!(unchanged_binary, first_binary);
    assert_eq!(unchanged_frontend, first_frontend);
    assert_eq!(std::fs::read(&unchanged_binary).unwrap(), b"old binary");
    assert_eq!(
        std::fs::read(unchanged_frontend.join("index.html")).unwrap(),
        b"<html>old</html>"
    );
    let leftover_stage = std::fs::read_dir(updates_directory(directory.path()))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .any(|entry| entry.file_name().to_string_lossy().starts_with(".stage-"));
    assert!(
        !leftover_stage,
        "failed staging must remove its temp directory"
    );

    // A complete retry switches the marker but keeps a valid directory
    // for installed launchers that resolve the version directly.
    let retry = MockRelease::new(&version, b"new binary", b"<html>new</html>", None);
    let retry_address = mock_release_server(retry.clone()).await;
    let base = format!("http://{retry_address}");
    let parsed = self_update::parse_release(&retry.body(&base)).unwrap();
    self_update::stage_release(
        &client,
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await
    .0
    .unwrap();
    let retried_marker = read_marker(directory.path()).unwrap();
    assert_ne!(retried_marker.directory, first_marker.directory);
    let (new_binary, new_frontend) = self_update::handoff_target(directory.path()).unwrap();
    assert_eq!(std::fs::read(&new_binary).unwrap(), b"new binary");
    assert_eq!(
        std::fs::read(new_frontend.join("index.html")).unwrap(),
        b"<html>new</html>"
    );
    assert_eq!(
        first_directory,
        updates_directory(directory.path()).join(&version)
    );
    assert_eq!(std::fs::read(first_binary).unwrap(), b"old binary");
}

#[tokio::test]
async fn handoff_accepts_legacy_markers_and_requires_a_complete_frontend() {
    let directory = tempfile::tempdir().unwrap();
    let version = newer_version();
    let updates = updates_directory(directory.path());
    let canonical = updates.join(&version);
    let binary = canonical.join("bin").join(self_update::binary_name());
    std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
    std::fs::write(&binary, b"legacy binary").unwrap();
    std::fs::create_dir_all(&updates).unwrap();
    // Pre-fix marker shape: no `directory` field, staging in <updates>/<version>.
    std::fs::write(
        updates.join("current.json"),
        serde_json::to_vec(&json!({
            "version": version,
            "staged_at": "2026-11-19T00:00:00Z"
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(
        self_update::handoff_target(directory.path()).is_none(),
        "a binary without the console entry must not be selected"
    );
    let frontend = canonical.join("frontend/dist");
    std::fs::create_dir_all(&frontend).unwrap();
    std::fs::write(frontend.join("index.html"), b"<html>legacy</html>").unwrap();
    let (selected_binary, selected_frontend) =
        self_update::handoff_target(directory.path()).unwrap();
    assert_eq!(selected_binary, binary);
    assert_eq!(selected_frontend, frontend);

    // A marker naming a path outside the updates directory is rejected even
    // when its binary and frontend exist.
    let outside = directory.path().join("outside");
    std::fs::create_dir_all(outside.join("bin")).unwrap();
    std::fs::write(
        outside.join("bin").join(self_update::binary_name()),
        b"outside",
    )
    .unwrap();
    std::fs::create_dir_all(outside.join("frontend/dist")).unwrap();
    std::fs::write(outside.join("frontend/dist/index.html"), b"<html>").unwrap();
    std::fs::write(
        updates.join("current.json"),
        serde_json::to_vec(&json!({
            "version": version,
            "staged_at": "2026-11-19T00:00:00Z",
            "directory": "../outside"
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(self_update::handoff_target(directory.path()).is_none());
}

#[tokio::test]
async fn failed_handoff_resumes_probing_and_reports_the_error() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("handoff-failure.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let tunnels = sepia_gateway::tunnel::shared();
    let proxies = sepia_gateway::proxy::ProxyRuntime::shared();
    proxies.set_ready([(7, 19000)].into_iter().collect());
    let version = newer_version();
    stage_fixture(directory.path(), &version);
    let operation = store.maintenance().try_operation().unwrap();
    self_update::schedule_restart(
        directory.path().to_path_buf(),
        tunnels.clone(),
        proxies.clone(),
        operation,
        Default::default(),
        store.maintenance().clone(),
    );
    let mut reported = false;
    for _ in 0..80 {
        if tunnels
            .status()
            .error
            .contains("self-update handoff rejected")
        {
            reported = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        reported,
        "the console tunnel status must report the failed handoff: {:?}",
        tunnels.status()
    );
    assert!(
        proxies.tunnel_ready().contains(&(7, 19000)),
        "a preflight rejection must keep the current gateway's ready set"
    );
    // A failed launch leaves the supervisor paused=false and never sets the
    // terminal shutdown latch, so reconcile runs again (idle: no tunnel nodes).
    tunnels
        .reconcile(
            &store,
            &keys,
            &proxies,
            directory.path(),
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await;
    let status = tunnels.status();
    assert_eq!(status.state, "idle", "probe must resume: {status:?}");
    assert!(
        status.error.contains("self-update handoff rejected"),
        "the failure stays visible after recovery: {status:?}"
    );
    let mut retry_available = false;
    for _ in 0..40 {
        if let Ok(operation) = store.maintenance().try_operation() {
            drop(operation);
            retry_available = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(
        retry_available,
        "the failed handoff task must release the maintenance operation"
    );
}

#[tokio::test]
async fn handoff_pause_blocks_reconcile_until_resumed() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("handoff-pause.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    let tunnels = sepia_gateway::tunnel::shared();
    let proxies = sepia_gateway::proxy::ProxyRuntime::shared();
    tunnels.pause_for_handoff().await;
    tunnels
        .reconcile(
            &store,
            &keys,
            &proxies,
            directory.path(),
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await;
    assert_eq!(
        tunnels.status().state,
        "",
        "no reconcile may run while the handoff pause is held"
    );
    tunnels.resume_after_handoff(None).await;
    tunnels
        .reconcile(
            &store,
            &keys,
            &proxies,
            directory.path(),
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await;
    assert_eq!(
        tunnels.status().state,
        "idle",
        "resume must allow probing again"
    );
}

#[tokio::test]
async fn handoff_selects_newer_staging_and_cleans_stale_versions() {
    let directory = tempfile::tempdir().unwrap();
    assert!(self_update::handoff_target(directory.path()).is_none());

    let newer = newer_version();
    stage_fixture(directory.path(), &newer);
    let (binary, frontend) = self_update::handoff_target(directory.path()).unwrap();
    assert_eq!(binary, staged_binary_path(directory.path(), &newer));
    assert!(frontend.ends_with("frontend/dist"));
    assert!(binary.is_file());

    stage_fixture(directory.path(), CURRENT_VERSION);
    assert!(self_update::handoff_target(directory.path()).is_none());
    assert!(read_marker(directory.path()).is_none());
    assert!(
        updates_directory(directory.path())
            .join(CURRENT_VERSION)
            .is_dir()
    );

    let mut older = current_version();
    older.minor = older.minor.saturating_sub(1);
    let older = older.to_string();
    stage_fixture(directory.path(), &older);
    assert!(self_update::handoff_target(directory.path()).is_none());
    assert!(read_marker(directory.path()).is_none());
    assert!(!updates_directory(directory.path()).join(&older).exists());
}

/// Polls the console update status until `ready` accepts it.
async fn wait_for_update_status(
    client: &reqwest::Client,
    address: SocketAddr,
    cookie: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    for _ in 0..400 {
        let status: Value = client
            .get(format!("http://{address}/api/v1/update/status"))
            .header("cookie", cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if ready(&status) {
            return status;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("the update status never reached the expected phase");
}

/// Serves `release` with the archive download held open after its first 64
/// bytes until `release_gate` fires, so an update can be observed while it is
/// still downloading.
async fn gated_release_server(
    release: MockRelease,
    release_gate: std::sync::Arc<tokio::sync::Notify>,
) -> SocketAddr {
    let prefix = package_prefix(&release.version);
    let handler = get(
        move |State((release, release_gate)): State<(
            MockRelease,
            std::sync::Arc<tokio::sync::Notify>,
        )>,
              request: axum::extract::Request| {
            let (release, release_gate) = (release.clone(), release_gate.clone());
            async move {
                let path = request.uri().path().to_string();
                if path == "/latest" {
                    let host = request
                        .headers()
                        .get("host")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("127.0.0.1")
                        .to_string();
                    Json(release.body(&format!("http://{host}"))).into_response()
                } else if path == format!("/download/{prefix}.tar.gz") {
                    let held = 64usize.min(release.archive.len());
                    let total = release.archive.len().to_string();
                    let rest = release.archive[held..].to_vec();
                    let stream = async_stream::stream! {
                        yield Ok::<Vec<u8>, std::io::Error>(release.archive[..held].to_vec());
                        release_gate.notified().await;
                        for part in rest.chunks(4096) {
                            yield Ok(part.to_vec());
                        }
                    };
                    (
                        [
                            (axum::http::header::CONTENT_TYPE, "application/gzip"),
                            (axum::http::header::CONTENT_LENGTH, total.as_str()),
                        ],
                        axum::body::Body::from_stream(stream),
                    )
                        .into_response()
                } else if path == format!("/download/{prefix}.tar.gz.sha256") {
                    format!("{}  {prefix}.tar.gz\n", release.checksum).into_response()
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }
        },
    );
    serve(
        Router::new()
            .fallback(handler)
            .with_state((release, release_gate)),
    )
    .await
}

/// The apply request must not wait for the download. A reverse proxy in
/// front of the gateway drops a request that stays unanswered for a few
/// minutes (504 in production), which used to abort the update with it. The
/// download now runs on its own and reports its progress; the request returns
/// at once and a second apply while it runs is refused.
#[tokio::test]
async fn apply_update_returns_while_the_download_is_still_running() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"new binary", b"<html>new</html>", None);
    let release_gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let source_address = gated_release_server(release.clone(), release_gate.clone()).await;
    let directory = tempfile::tempdir().unwrap();
    let (address, cookie) = gateway(directory.path()).await;
    let source_guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var(
            "SEPIA_UPDATE_SOURCE",
            format!("http://{source_address}/latest"),
        )
    };
    let client = reqwest::Client::new();
    let apply = client
        .post(format!("http://{address}/api/v1/update"))
        .header("cookie", &cookie)
        .send();
    let response = tokio::time::timeout(std::time::Duration::from_secs(5), apply)
        .await
        .expect("apply must return before the download finishes")
        .unwrap();
    unsafe { std::env::remove_var("SEPIA_UPDATE_SOURCE") };
    drop(source_guard);
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["version"], version);
    assert_eq!(body["status"], "downloading");
    assert!(read_marker(directory.path()).is_none());

    let downloading = wait_for_update_status(&client, address, &cookie, |status| {
        status["downloaded_bytes"].as_u64().unwrap_or(0) >= 64
    })
    .await;
    assert_eq!(downloading["phase"], "downloading");
    assert_eq!(downloading["downloaded_bytes"], 64);
    assert_eq!(downloading["total_bytes"], release.archive.len() as u64);
    assert_eq!(downloading["version"], version);

    let refused = client
        .post(format!("http://{address}/api/v1/update"))
        .header("cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), 409, "one update at a time");

    release_gate.notify_one();
    let staged = wait_for_update_status(&client, address, &cookie, |status| {
        status["phase"] == "restarting" || status["phase"] == "failed"
    })
    .await;
    assert_eq!(
        staged["phase"], "restarting",
        "the completed download stages the release: {staged}"
    );
    assert_eq!(staged["downloaded_bytes"], release.archive.len() as u64);
    assert_eq!(
        std::fs::read(staged_binary_path(directory.path(), &version)).unwrap(),
        b"new binary"
    );
    assert_eq!(read_marker(directory.path()).unwrap().version, version);

    // schedule_restart fires after 750ms; the staged fixture bytes are not a
    // real executable, so the startup check rejects the handoff and the
    // console must see that failure instead of waiting for a restart that
    // never comes. The test process itself is never replaced.
    let failed = wait_for_update_status(&client, address, &cookie, |status| {
        status["phase"] == "failed"
    })
    .await;
    let error = failed["error"].as_str().unwrap();
    assert!(error.contains("self-update handoff rejected"), "{error}");
    assert!(read_marker(directory.path()).is_none());
}

/// A connection that drops in the middle of the archive is retried from the
/// start instead of failing the update: the third attempt completes and the
/// release stages.
#[tokio::test]
async fn a_dropped_download_is_retried_before_the_update_fails() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"new binary", b"<html>new</html>", None);
    let prefix = package_prefix(&version);
    let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let handler = get(
        move |State((release, hits)): State<(
            MockRelease,
            std::sync::Arc<std::sync::atomic::AtomicUsize>,
        )>,
              request: axum::extract::Request| {
            let (release, hits) = (release.clone(), hits.clone());
            async move {
                let path = request.uri().path().to_string();
                if path == "/latest" {
                    let host = request
                        .headers()
                        .get("host")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("127.0.0.1")
                        .to_string();
                    Json(release.body(&format!("http://{host}"))).into_response()
                } else if path == format!("/download/{prefix}.tar.gz") {
                    let attempt = hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    // The first two attempts promise the whole archive but
                    // drop the connection after its first 32 bytes.
                    let total = release.archive.len().to_string();
                    let head = release.archive[..32].to_vec();
                    let body = if attempt <= 2 {
                        axum::body::Body::from_stream(async_stream::stream! {
                            yield Ok::<Vec<u8>, std::io::Error>(head);
                        })
                    } else {
                        axum::body::Body::from(release.archive.clone())
                    };
                    ([(axum::http::header::CONTENT_LENGTH, total.as_str())], body).into_response()
                } else if path == format!("/download/{prefix}.tar.gz.sha256") {
                    format!("{}  {prefix}.tar.gz\n", release.checksum).into_response()
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }
        },
    );
    let source_address = serve(
        Router::new()
            .fallback(handler)
            .with_state((release, hits.clone())),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let (address, cookie) = gateway(directory.path()).await;
    let source_guard = ENV_LOCK.lock().await;
    unsafe {
        std::env::set_var(
            "SEPIA_UPDATE_SOURCE",
            format!("http://{source_address}/latest"),
        )
    };
    let client = reqwest::Client::new();
    let response = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client
            .post(format!("http://{address}/api/v1/update"))
            .header("cookie", &cookie)
            .send(),
    )
    .await
    .expect("apply must return before the download finishes")
    .unwrap();
    unsafe { std::env::remove_var("SEPIA_UPDATE_SOURCE") };
    drop(source_guard);
    assert_eq!(response.status(), 202);

    let finished = wait_for_update_status(&client, address, &cookie, |status| {
        status["phase"] == "failed"
    })
    .await;
    let error = finished["error"].as_str().unwrap();
    assert!(
        error.contains("self-update handoff rejected"),
        "both dropped transfers are retried and the complete archive is staged: {error}"
    );
    assert_eq!(
        hits.load(std::sync::atomic::Ordering::SeqCst),
        3,
        "two dropped transfers, then one complete download"
    );
}

/// A reached checksum response must never be erased by a later NEUTRAL archive
/// verdict (timeout/decode): failure dominates, success is retained over None.
/// The old code overwrote `proxy_health` unconditionally with `archive_health`,
/// so an archive timeout after a successful checksum left the entry's failure
/// streak uncleared even though the proxy had demonstrably forwarded.
#[tokio::test]
async fn stage_release_keeps_a_reached_checksum_over_a_neutral_archive_verdict() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"binary", b"<html>", None);
    let prefix = package_prefix(&version);
    // Checksum answers normally (reached response → Some(true)); the archive
    // sends headers then stalls, so the client read-times-out (neutral None).
    let handler = get(
        move |State(release): State<MockRelease>, request: axum::extract::Request| {
            let release = release.clone();
            async move {
                let path = request.uri().path().to_string();
                if path == format!("/download/{prefix}.tar.gz.sha256") {
                    format!("{}  {prefix}.tar.gz\n", release.checksum).into_response()
                } else if path == format!("/download/{prefix}.tar.gz") {
                    let stream = async_stream::stream! {
                        yield Ok::<Vec<u8>, std::io::Error>(vec![0x1f, 0x8b]);
                        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    };
                    (
                        [(axum::http::header::CONTENT_TYPE, "application/gzip")],
                        axum::body::Body::from_stream(stream),
                    )
                        .into_response()
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(release.clone())).await;
    let base = format!("http://{address}");
    let parsed = self_update::parse_release(&release.body(&base)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    // A short total timeout makes the stalled archive body fail fast (neutral).
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(500))
        .build()
        .unwrap();
    let (result, health) = self_update::stage_release(
        &client,
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    assert!(result.is_err(), "the stalled archive must fail staging");
    assert_eq!(
        health,
        Some(true),
        "a reached checksum response must survive a neutral archive timeout"
    );
    assert!(read_marker(directory.path()).is_none());
}

#[tokio::test]
async fn a_stalled_checksum_download_fails_within_the_idle_budget() {
    let version = newer_version();
    let release = MockRelease::new(&version, b"binary", b"<html>", None);
    let prefix = package_prefix(&version);
    // The checksum sidecar never answers; the update must not hang on it.
    let handler = get(
        move |State(release): State<MockRelease>, request: axum::extract::Request| {
            let release = release.clone();
            async move {
                let path = request.uri().path().to_string();
                if path == format!("/download/{prefix}.tar.gz.sha256") {
                    std::future::pending::<axum::response::Response>().await
                } else if path == format!("/download/{prefix}.tar.gz") {
                    release.checksum.into_response()
                } else {
                    axum::http::StatusCode::NOT_FOUND.into_response()
                }
            }
        },
    );
    let address = serve(Router::new().fallback(handler).with_state(release.clone())).await;
    let base = format!("http://{address}");
    let parsed = self_update::parse_release(&release.body(&base)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let (result, _) = self_update::stage_release(
        &reqwest::Client::new(),
        directory.path(),
        &parsed,
        &Default::default(),
        &Default::default(),
        &[],
        &sepia_gateway::traffic::TrafficMeter::new(),
    )
    .await;
    let message = result.expect_err("a stalled checksum must fail staging");
    assert!(message.contains("checksum download stalled"), "{message}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(60),
        "the checksum wait must be bounded"
    );
    assert!(read_marker(directory.path()).is_none());
}

/// Minimal SOCKS5 exit used by the real sing-box handoff recovery test. It
/// completes the handshake, counts the CONNECT and answers the tunnelled HTTP
/// request with the exit label as the body.
async fn mock_socks_exit(
    label: &'static str,
) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                break;
            };
            let counter = counter.clone();
            tokio::spawn(async move {
                let mut header = [0u8; 2];
                if socket.read_exact(&mut header).await.is_err() {
                    return;
                }
                let mut methods = vec![0u8; header[1] as usize];
                if socket.read_exact(&mut methods).await.is_err() {
                    return;
                }
                if socket.write_all(&[5, 0]).await.is_err() {
                    return;
                }
                let mut request = [0u8; 4];
                if socket.read_exact(&mut request).await.is_err() {
                    return;
                }
                let address_len = match request[3] {
                    1 => 4,
                    3 => {
                        let mut length = [0u8; 1];
                        if socket.read_exact(&mut length).await.is_err() {
                            return;
                        }
                        length[0] as usize
                    }
                    4 => 16,
                    _ => return,
                };
                let mut rest = vec![0u8; address_len + 2];
                if socket.read_exact(&mut rest).await.is_err() {
                    return;
                }
                if socket
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .is_err()
                {
                    return;
                }
                let mut buffer = Vec::new();
                let mut byte = [0u8; 1];
                while !buffer.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).await.is_err() {
                        return;
                    }
                    buffer.push(byte[0]);
                    if buffer.len() > 8192 {
                        return;
                    }
                }
                counter.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\n{label}"
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (port, hits)
}

/// Real sing-box path: a failed self-update launch must not strand the live
/// gateway in terminal tunnel shutdown; probing resumes and requests keep
/// leaving through the tunnel's original exit.
#[tokio::test]
async fn failed_handoff_resumes_the_original_tunnel_exit() {
    let Ok(configured) = std::env::var("SEPIA_TEST_SING_BOX") else {
        eprintln!("skipping real handoff tunnel test: set SEPIA_TEST_SING_BOX");
        return;
    };
    let (exit_port, hits) = mock_socks_exit("A").await;
    let directory = tempfile::tempdir().unwrap();
    let store = Store::connect(&directory.path().join("handoff-tunnel.db"))
        .await
        .unwrap();
    let keys = KeyStore::testing();
    store
        .set_setting("proxy_pool_enabled", &json!(true))
        .await
        .unwrap();
    store
        .set_setting("sing_box_path", &json!(configured))
        .await
        .unwrap();
    let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
    let node = sepia_gateway::proxy_feed::FeedNode {
        scheme: "ss".into(),
        host: "a.example".into(),
        port: exit_port as i64,
        username: String::new(),
        password: String::new(),
        tunnel: Some(json!({
            "type": "socks",
            "server": "127.0.0.1",
            "server_port": exit_port,
            "version": "5",
        })),
    };
    // A manually added node: no subscription, so the candidate filter does
    // not require an enabled subscription row for it.
    store
        .add_tunnel_entry(pool.id, None, &node, &keys)
        .await
        .unwrap();
    let proxies = sepia_gateway::proxy::ProxyRuntime::shared();
    let tunnels = sepia_gateway::tunnel::shared();
    sepia_gateway::tunnel::spawn_sweep(
        tunnels.clone(),
        store.clone(),
        keys.clone(),
        proxies.clone(),
        directory.path().to_path_buf(),
        sepia_gateway::traffic::TrafficMeter::new(),
    );
    let mut up = false;
    for _ in 0..150 {
        if proxies.tunnel_ready().len() == 1 {
            up = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(up, "tunnel never came up: {:?}", tunnels.status());
    let selection = proxies
        .select(
            &store,
            &keys,
            Some(pool.id),
            true,
            10,
            reqwest::Client::new(),
        )
        .await;
    assert!(
        selection.entry_id.is_some(),
        "initial selection fell back to direct"
    );
    let body = selection
        .client
        .get("http://exit-test.invalid/")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "A");
    let initial_hits = hits.load(std::sync::atomic::Ordering::SeqCst);
    assert!(initial_hits >= 1);

    let version = newer_version();
    stage_fixture(directory.path(), &version);
    let operation = store.maintenance().try_operation().unwrap();
    self_update::schedule_restart(
        directory.path().to_path_buf(),
        tunnels.clone(),
        proxies.clone(),
        operation,
        Default::default(),
        store.maintenance().clone(),
    );
    let mut failed = false;
    for _ in 0..100 {
        if tunnels
            .status()
            .error
            .contains("self-update handoff rejected")
        {
            failed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        failed,
        "handoff failure was not reported: {:?}",
        tunnels.status()
    );
    let mut recovered = false;
    for _ in 0..150 {
        if proxies.tunnel_ready().len() == 1 && tunnels.status().state == "running" {
            recovered = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(
        recovered,
        "tunnel probing did not recover after failed handoff: {:?}",
        tunnels.status()
    );
    let selection = proxies
        .select(
            &store,
            &keys,
            Some(pool.id),
            true,
            10,
            reqwest::Client::new(),
        )
        .await;
    assert!(
        selection.entry_id.is_some(),
        "selection fell back to direct after recovery"
    );
    let body = selection
        .client
        .get("http://exit-test.invalid/")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(body, "A", "recovered tunnel left through the wrong exit");
    assert!(
        hits.load(std::sync::atomic::Ordering::SeqCst) > initial_hits,
        "the recovered tunnel did not forward through the original exit"
    );
    let status = tunnels.status();
    assert_eq!(status.state, "running", "status: {status:?}");
    assert!(status.error.contains("self-update handoff rejected"));
    tunnels.shutdown().await;
}
