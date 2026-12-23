//! In-app self-update: check GitHub releases, download + SHA256-verify the
//! release archive for this platform, stage it under the data directory and
//! restart into the staged binary. Staging lives in `SEPIA_DATA_DIR` so an
//! update survives container restarts even when the image binary is read-only.
//!
//! The download runs off the apply request (a reverse proxy drops a request
//! that stays unanswered for minutes); the console follows it through
//! `GET /update/status`.

use crate::server::AppState;
use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Component, Path, PathBuf};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_SOURCE: &str = "https://api.github.com/repos/lingyuins/Sepia/releases/latest";
const MAX_API_BYTES: u64 = 2 * 1024 * 1024;
const MAX_SHA_BYTES: u64 = 4 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_ENTRY_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;
/// Parent PID handed to the child spawned by a Windows in-app update restart.
/// The child waits for the parent to exit before binding the listen port, so
/// the handoff cannot lose a bind race against the process it replaces.
pub const HANDOFF_PARENT_PID_ENV: &str = "SEPIA_HANDOFF_PARENT_PID";
/// Longest silence allowed inside the archive transfer. A stalled route
/// fails the attempt instead of holding the update open indefinitely.
const DOWNLOAD_IDLE: std::time::Duration = std::time::Duration::from_secs(30);
/// Archive transfers per update: dropped and stalled connections are common
/// on slow routes, and none of them is a verdict on the release itself.
const DOWNLOAD_ATTEMPTS: usize = 3;
const DOWNLOAD_RETRY_DELAY: std::time::Duration = std::time::Duration::from_secs(2);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    #[default]
    Idle,
    Downloading,
    Verifying,
    Restarting,
    Failed,
}

/// The console's view of the update. An archive of unknown size leaves
/// `total_bytes` empty rather than reporting a made-up figure.
#[derive(Clone, Debug, Default, Serialize)]
pub struct UpdateJob {
    pub phase: UpdatePhase,
    pub version: Option<String>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub error: Option<String>,
}

/// The gateway's one in-app update, shared by the apply handler, the job it
/// spawns and the console's status poll.
#[derive(Clone, Default)]
pub struct UpdateJobs(std::sync::Arc<std::sync::Mutex<UpdateJob>>);

impl UpdateJobs {
    fn change<T>(&self, change: impl FnOnce(&mut UpdateJob) -> T) -> T {
        let mut job = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut job)
    }
    pub fn snapshot(&self) -> UpdateJob {
        self.change(|job| job.clone())
    }
    /// Claims the updater for `version`. Refused while another update is
    /// downloading or about to restart the gateway.
    fn begin(&self, version: &str) -> bool {
        self.change(|job| {
            if matches!(
                job.phase,
                UpdatePhase::Downloading | UpdatePhase::Verifying | UpdatePhase::Restarting
            ) {
                return false;
            }
            *job = UpdateJob {
                phase: UpdatePhase::Downloading,
                version: Some(version.to_string()),
                ..UpdateJob::default()
            };
            true
        })
    }
    fn set_phase(&self, phase: UpdatePhase) {
        self.change(|job| job.phase = phase);
    }
    fn progress(&self, downloaded_bytes: u64, total_bytes: Option<u64>) {
        self.change(|job| {
            job.downloaded_bytes = downloaded_bytes;
            if total_bytes.is_some() {
                job.total_bytes = total_bytes;
            }
        });
    }
    fn fail(&self, message: impl Into<String>) {
        let message = message.into();
        self.change(|job| {
            job.phase = UpdatePhase::Failed;
            job.error = Some(message);
        });
    }
}

pub fn current_version() -> semver::Version {
    semver::Version::parse(CURRENT_VERSION).expect("crate version is valid semver")
}
pub fn update_source() -> String {
    std::env::var("SEPIA_UPDATE_SOURCE").unwrap_or_else(|_| DEFAULT_SOURCE.into())
}
pub fn platform_artifact() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("windows-x64"),
        ("macos", "x86_64") => Some("macos-x64"),
        ("macos", "aarch64") => Some("macos-arm64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        _ => None,
    }
}
pub fn binary_name() -> &'static str {
    if cfg!(windows) {
        "sepia-gateway.exe"
    } else {
        "sepia-gateway"
    }
}
fn github_client() -> Result<reqwest::Client, String> {
    // GitHub release assets redirect to object storage, so this client must
    // follow redirects (the shared inference client deliberately does not).
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::limited(10))
        .connect_timeout(std::time::Duration::from_secs(10))
        .user_agent(concat!("Sepia/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|error| error.to_string())
}

/// Redirect-following GitHub client reused by the sing-box sidecar downloader.
pub fn github_client_for_tunnel() -> Result<reqwest::Client, String> {
    github_client()
}

#[derive(Debug, Clone)]
pub struct Release {
    pub version: semver::Version,
    pub notes: String,
    pub published_at: Option<String>,
    pub url: String,
    pub assets: Vec<(String, String)>,
}
pub fn parse_release(body: &Value) -> Result<Release, String> {
    let tag = body
        .get("tag_name")
        .and_then(Value::as_str)
        .ok_or("release has no tag_name")?;
    let version = semver::Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .map_err(|error| format!("release tag {tag} is not semver: {error}"))?;
    let assets = body
        .get("assets")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some((
                        item.get("name")?.as_str()?.to_string(),
                        item.get("browser_download_url")?.as_str()?.to_string(),
                    ))
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(Release {
        version,
        notes: body
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        published_at: body
            .get("published_at")
            .and_then(Value::as_str)
            .map(String::from),
        url: body
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        assets,
    })
}
async fn capped_body(response: reqwest::Response, cap: u64) -> Result<Vec<u8>, String> {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("update source unreadable: {error}"))?;
        if body.len() as u64 + chunk.len() as u64 > cap {
            return Err("update source response too large".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Capped body reader reused by the sing-box release-JSON fetch.
pub async fn capped_body_for_tunnel(
    response: reqwest::Response,
    cap: u64,
) -> Result<Vec<u8>, String> {
    capped_body(response, cap).await
}
/// Fetch the latest release through one caller-selected proxy. The second
/// element is the proxy-health verdict (Some(true) reached response,
/// Some(false) connect fault or 407, None neutral) — same convention as
/// probe.rs; body/parse errors never damage a healthy entry.
pub async fn fetch_release(
    client: &reqwest::Client,
    source: &str,
    token: Option<&str>,
) -> (Result<Release, String>, Option<bool>) {
    let mut request = client
        .get(source)
        .header("Accept", "application/vnd.github+json");
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    let sent = request.send().await;
    let proxy_health = match &sent {
        Ok(response) => Some(response.status().as_u16() != 407),
        Err(error) => error.is_connect().then_some(false),
    };
    let result = async {
        let response = sent.map_err(|error| format!("update source unreachable: {error}"))?;
        let status = response.status();
        let bytes = capped_body(response, MAX_API_BYTES).await?;
        if !status.is_success() {
            let detail = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|body| {
                    body.get("message")
                        .and_then(Value::as_str)
                        .map(|message| format!(": {message}"))
                })
                .unwrap_or_default();
            return Err(format!("update source HTTP {status}{detail}"));
        }
        let body: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("update source unreadable: {error}"))?;
        parse_release(&body)
    }
    .await;
    (result, proxy_health)
}
pub fn parse_sha256_sidecar(text: &str) -> Result<String, String> {
    let hash = text
        .split_whitespace()
        .next()
        .ok_or("checksum file is empty")?
        .to_ascii_lowercase();
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("checksum file does not contain a SHA256 hash".into());
    }
    Ok(hash)
}
fn release_asset_urls(release: &Release) -> Result<(String, String, String), String> {
    let artifact = platform_artifact().ok_or("self-update is not available on this platform")?;
    let archive_name = format!("sepia-{}-{artifact}.tar.gz", release.version);
    let checksum_name = format!("{archive_name}.sha256");
    let find = |name: &str| {
        release
            .assets
            .iter()
            .find(|(asset, _)| asset == name)
            .map(|(_, url)| url.clone())
            .ok_or_else(|| format!("release is missing asset {name}"))
    };
    Ok((
        find(&archive_name)?,
        find(&checksum_name)?,
        format!("sepia-{}-{artifact}", release.version),
    ))
}

pub fn updates_directory(data_directory: &Path) -> PathBuf {
    data_directory.join("updates")
}
fn version_directory(data_directory: &Path, version: &str) -> PathBuf {
    updates_directory(data_directory).join(version)
}
/// Resolve the staged directory named by a marker. New markers name an
/// immutable per-install directory so restaging the same version never
/// mutates the directory the previous marker referenced; markers written
/// before that field existed keep resolving to `<updates>/<version>`.
fn marker_stage_directory(data_directory: &Path, marker: &UpdateMarker) -> Option<PathBuf> {
    match marker.directory.as_deref() {
        None => Some(version_directory(data_directory, &marker.version)),
        Some(name) => {
            let suffix = name
                .strip_prefix(&marker.version)
                .and_then(|tail| tail.strip_prefix('-'));
            if (name != marker.version
                && !suffix.is_some_and(|id| {
                    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                }))
                || name.contains('/')
                || name.contains('\\')
            {
                return None;
            }
            let mut components = Path::new(name).components();
            match (components.next(), components.next()) {
                (Some(Component::Normal(part)), None) => {
                    Some(updates_directory(data_directory).join(part))
                }
                _ => None,
            }
        }
    }
}
pub fn staged_binary_path(data_directory: &Path, version: &str) -> PathBuf {
    let directory = read_marker(data_directory)
        .filter(|marker| marker.version == version)
        .and_then(|marker| marker_stage_directory(data_directory, &marker))
        .unwrap_or_else(|| version_directory(data_directory, version));
    directory.join("bin").join(binary_name())
}
fn marker_path(data_directory: &Path) -> PathBuf {
    updates_directory(data_directory).join("current.json")
}
#[derive(Debug, Serialize, Deserialize)]
pub struct UpdateMarker {
    pub version: String,
    pub staged_at: String,
    /// Directory name relative to `<data>/updates`. Absent in markers
    /// written by older builds, which used `<updates>/<version>` directly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}
pub fn read_marker(data_directory: &Path) -> Option<UpdateMarker> {
    let bytes = std::fs::read(marker_path(data_directory)).ok()?;
    serde_json::from_slice(&bytes).ok()
}
#[cfg(test)]
fn write_marker(data_directory: &Path, version: &str) -> Result<(), String> {
    write_marker_record(data_directory, version, None)
}
fn write_marker_record(
    data_directory: &Path,
    version: &str,
    directory: Option<&str>,
) -> Result<(), String> {
    let updates = updates_directory(data_directory);
    std::fs::create_dir_all(&updates).map_err(|error| format!("updates directory: {error}"))?;
    let marker = UpdateMarker {
        version: version.into(),
        staged_at: chrono::Utc::now().to_rfc3339(),
        directory: directory.map(str::to_string),
    };
    let temporary = updates.join(format!(".current-{}.json", uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec(&marker).map_err(|error| error.to_string())?;
    if let Err(error) = std::fs::write(&temporary, bytes) {
        let _ = std::fs::remove_file(&temporary);
        return Err(format!("update marker: {error}"));
    }
    if let Err(error) = replace_file(&temporary, &marker_path(data_directory)) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

/// Publish `source` at `destination`, replacing any existing file. On Unix
/// `rename` already replaces atomically; on Windows `rename` fails when the
/// destination exists, so the swap goes through `ReplaceFileW`.
fn replace_file(source: &Path, destination: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let replacing = destination.exists();
        if replacing && windows_replace_file(source, destination).is_ok() {
            return Ok(());
        }
        if replacing {
            // ReplaceFileW also fails on filesystems that lack its support
            // (some network shares), so fall back to the working pair.
            std::fs::remove_file(destination).map_err(|error| format!("update marker: {error}"))?;
        }
    }
    std::fs::rename(source, destination).map_err(|error| format!("update marker: {error}"))
}

/// `kernel32!ReplaceFileW` replaces `destination` with `source` in one
/// operation, deleting the old file and keeping its attributes.
#[cfg(windows)]
fn windows_replace_file(source: &Path, destination: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn ReplaceFileW(
            replaced_file_name: *const u16,
            replacement_file_name: *const u16,
            backup_file_name: *const u16,
            replace_flags: u32,
            exclude: *mut core::ffi::c_void,
            reserved: *mut core::ffi::c_void,
        ) -> i32;
    }

    fn wide(path: &Path) -> Vec<u16> {
        let mut units: Vec<u16> = path.as_os_str().encode_wide().collect();
        units.push(0);
        units
    }

    let replaced = wide(destination);
    let replacement = wide(source);
    // SAFETY: both arguments are NUL-terminated UTF-16 buffers that outlive the
    // call, no backup file is requested and the reserved pointers are NULL.
    let replaced_ok = unsafe {
        ReplaceFileW(
            replaced.as_ptr(),
            replacement.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if replaced_ok == 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

/// Staged update newer than the running binary, if any. An older marker means
/// the installation (e.g. a rebuilt container image) moved past the staged
/// update, so the stale staging is removed instead.
pub fn handoff_target(data_directory: &Path) -> Option<(PathBuf, PathBuf)> {
    let marker = read_marker(data_directory)?;
    let staged = semver::Version::parse(&marker.version).ok()?;
    let current = current_version();
    if staged < current {
        let _ = std::fs::remove_file(marker_path(data_directory));
        if let Some(directory) = marker_stage_directory(data_directory, &marker) {
            let _ = std::fs::remove_dir_all(directory);
        }
        let _ = std::fs::remove_dir_all(version_directory(data_directory, &staged.to_string()));
        return None;
    }
    if staged == current {
        return None;
    }
    let directory = marker_stage_directory(data_directory, &marker)?;
    let binary = directory.join("bin").join(binary_name());
    let frontend = directory.join("frontend/dist");
    // Only hand off to a complete bundle: a binary alone can come from a
    // legacy interrupted extraction and would boot without the console.
    if !binary.is_file() || !frontend.join("index.html").is_file() {
        return None;
    }
    Some((binary, frontend))
}

/// Check that a staged gateway can be loaded and reach its argument parser
/// before replacing the running process. This catches dynamic-loader failures,
/// including a binary built against a newer glibc than the host provides.
pub async fn validate_staged_binary(
    binary: &Path,
    frontend_directory: &Path,
    data_directory: &Path,
) -> Result<(), String> {
    let mut command = tokio::process::Command::new(binary);
    command
        .arg("--version")
        .env("SEPIA_DATA_DIR", data_directory)
        .env("SEPIA_FRONTEND_DIR", frontend_directory)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: never flash a console window on Windows.
        command.creation_flags(0x0800_0000);
    }
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), command.output())
        .await
        .map_err(|_| "staged gateway startup check timed out".to_string())?
        .map_err(|error| format!("staged gateway could not start: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let detail = String::from_utf8_lossy(&output.stderr);
    let detail = detail.trim();
    if detail.is_empty() {
        Err(format!(
            "staged gateway startup check failed ({:?})",
            output.status
        ))
    } else {
        Err(format!(
            "staged gateway startup check failed ({:?}): {}",
            output.status,
            detail.chars().take(512).collect::<String>()
        ))
    }
}

/// Remove a staged update that cannot be loaded, leaving the current gateway
/// available for another update attempt.
pub fn discard_staged_update(data_directory: &Path) {
    let Some(marker) = read_marker(data_directory) else {
        return;
    };
    let directory = marker_stage_directory(data_directory, &marker);
    let _ = std::fs::remove_file(marker_path(data_directory));
    if let Some(directory) = directory {
        let _ = std::fs::remove_dir_all(directory);
    }
}

/// Replace the current process with the staged binary. On Unix `exec` keeps
/// the PID (required for container PID 1); on Windows the child is spawned and
/// the parent exits, so the child waits for the parent to release the listen
/// port before it binds. Only returns on failure.
pub fn restart_process(
    binary: &Path,
    frontend_directory: &Path,
    data_directory: &Path,
) -> Result<(), String> {
    let mut command = std::process::Command::new(binary);
    command
        .args(std::env::args_os().skip(1))
        .env("SEPIA_DATA_DIR", data_directory)
        .env("SEPIA_FRONTEND_DIR", frontend_directory);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        Err(format!("exec {}: {error}", binary.display()))
    }
    #[cfg(windows)]
    {
        // The child binds the same listen address, so it must wait for this
        // process to exit and release the port before it starts listening.
        command.env(HANDOFF_PARENT_PID_ENV, std::process::id().to_string());
        command
            .spawn()
            .map_err(|error| format!("spawn {}: {error}", binary.display()))?;
        std::process::exit(0);
    }
}
/// A failed archive transfer. Only `retryable` ones are attempted again: a
/// size-limit breach or a full disk fails the same way every time.
#[derive(Debug)]
struct DownloadFailure {
    message: String,
    retryable: bool,
}
impl DownloadFailure {
    fn retryable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: true,
        }
    }
    fn fatal(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            retryable: false,
        }
    }
}
/// Failure dominates, a reached response is never erased by a later neutral
/// verdict: the proxy-health rule shared by every update request.
fn merge_health(current: Option<bool>, next: Option<bool>) -> Option<bool> {
    match (current, next) {
        (Some(false), _) | (_, Some(false)) => Some(false),
        (Some(true), _) | (_, Some(true)) => Some(true),
        _ => None,
    }
}

/// Reports a failed handoff without letting a dead stderr abort the failure
/// handling. A gateway that took over through a Windows handoff inherits its
/// launcher's pipes; once their reader is gone every write fails, and
/// `eprintln!` would panic before the staged update is discarded and the
/// console is told, leaving the update stuck on "restarting".
fn report_handoff_failure(writer: &mut impl std::io::Write, message: &str) {
    let _ = writeln!(writer, "{message}");
}

pub fn schedule_restart(
    data_directory: PathBuf,
    tunnels: crate::tunnel::TunnelSupervisor,
    proxies: crate::proxy::ProxyRuntime,
    operation: crate::maintenance::OperationGuard,
    updates: UpdateJobs,
) {
    tokio::spawn(async move {
        let _operation = operation;
        // Let the HTTP response flush before the process is replaced.
        tokio::time::sleep(std::time::Duration::from_millis(750)).await;
        if let Some((binary, frontend)) = handoff_target(&data_directory) {
            if let Err(message) = validate_staged_binary(&binary, &frontend, &data_directory).await
            {
                let report = format!("self-update handoff rejected: {message}");
                report_handoff_failure(&mut std::io::stderr(), &report);
                discard_staged_update(&data_directory);
                // The gateway stays up: the console must stop waiting for a
                // restart and show why.
                updates.fail(report.clone());
                tunnels.resume_after_handoff(Some(report)).await;
                return;
            }
            // Pause the sidecar recoverably: exec/exit runs no destructors, so
            // the child must be gone before the handoff, but a failed launch
            // must not leave the live gateway's tunnel permanently stopped.
            tunnels.pause_for_handoff().await;
            proxies.set_ready(std::collections::HashSet::new());
            if let Err(message) = restart_process(&binary, &frontend, &data_directory) {
                let report = format!("self-update handoff failed: {message}");
                report_handoff_failure(&mut std::io::stderr(), &report);
                discard_staged_update(&data_directory);
                updates.fail(report.clone());
                tunnels.resume_after_handoff(Some(report)).await;
            }
        }
    });
}

fn safe_relative_path(path: &Path, package_prefix: &str) -> Result<PathBuf, String> {
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(top)) if top == package_prefix => {}
        _ => {
            return Err(format!(
                "archive entry outside package directory: {}",
                path.display()
            ));
        }
    }
    let mut relative = PathBuf::new();
    for component in components {
        match component {
            Component::Normal(part) => relative.push(part),
            _ => return Err(format!("unsafe archive path: {}", path.display())),
        }
    }
    Ok(relative)
}
fn extract_archive(
    archive_path: &Path,
    destination: &Path,
    package_prefix: &str,
) -> Result<(), String> {
    let file =
        std::fs::File::open(archive_path).map_err(|error| format!("update archive: {error}"))?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    archive.set_preserve_permissions(true);
    archive.set_overwrite(true);
    let mut total = 0u64;
    for entry in archive
        .entries()
        .map_err(|error| format!("update archive: {error}"))?
    {
        let mut entry = entry.map_err(|error| format!("update archive: {error}"))?;
        let kind = entry.header().entry_type();
        if matches!(
            kind,
            tar::EntryType::XGlobalHeader | tar::EntryType::XHeader
        ) {
            continue;
        }
        let path = entry
            .path()
            .map_err(|error| format!("update archive: {error}"))?
            .into_owned();
        let relative = safe_relative_path(&path, package_prefix)?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let target = destination.join(&relative);
        match kind {
            tar::EntryType::Directory => {
                std::fs::create_dir_all(&target)
                    .map_err(|error| format!("extract {}: {error}", target.display()))?;
            }
            tar::EntryType::Regular => {
                let size = entry.header().size().map_err(|error| error.to_string())?;
                if size > MAX_ENTRY_BYTES {
                    return Err(format!("archive entry too large: {}", path.display()));
                }
                total += size;
                if total > MAX_EXTRACTED_BYTES {
                    return Err("update archive expands beyond the size limit".into());
                }
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|error| format!("extract {}: {error}", parent.display()))?;
                }
                entry
                    .unpack(&target)
                    .map_err(|error| format!("extract {}: {error}", target.display()))?;
            }
            _ => return Err(format!("unsupported archive entry: {}", path.display())),
        }
    }
    Ok(())
}
async fn download_archive(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
    progress: &(dyn Fn(u64, Option<u64>) + Sync),
) -> (Result<String, DownloadFailure>, Option<bool>) {
    let sent = client.get(url).send().await;
    let proxy_health = match &sent {
        Ok(response) => Some(response.status().as_u16() != 407),
        Err(error) => error.is_connect().then_some(false),
    };
    let response = match sent {
        Ok(response) => response,
        Err(error) => {
            return (
                Err(DownloadFailure::retryable(format!(
                    "update download unreachable: {error}"
                ))),
                proxy_health,
            );
        }
    };
    let status = response.status();
    if !status.is_success() {
        return (
            Err(DownloadFailure::retryable(format!(
                "update download HTTP {status}"
            ))),
            proxy_health,
        );
    }
    let total_bytes = response.content_length();
    let result = async {
        let file = tokio::fs::File::create(destination)
            .await
            .map_err(|error| DownloadFailure::fatal(format!("update download: {error}")))?;
        stream_archive(
            response.bytes_stream(),
            file,
            DOWNLOAD_IDLE,
            total_bytes,
            progress,
        )
        .await
    }
    .await;
    (result, proxy_health)
}

/// Streams the archive body to `file` while hashing it and reporting every
/// chunk. A transfer that falls silent for `idle` or ends short of the size
/// it announced is retryable: neither says anything about the release.
async fn stream_archive<S, C, E>(
    mut stream: S,
    mut file: tokio::fs::File,
    idle: std::time::Duration,
    total_bytes: Option<u64>,
    progress: &(dyn Fn(u64, Option<u64>) + Sync),
) -> Result<String, DownloadFailure>
where
    S: futures_util::Stream<Item = Result<C, E>> + Unpin,
    C: AsRef<[u8]>,
    E: std::fmt::Display,
{
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    loop {
        let chunk = match tokio::time::timeout(idle, stream.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(error))) => {
                return Err(DownloadFailure::retryable(format!(
                    "update download: {error}"
                )));
            }
            Ok(None) => break,
            Err(_) => {
                return Err(DownloadFailure::retryable(format!(
                    "update download stalled: no data for {} seconds",
                    idle.as_secs()
                )));
            }
        };
        let bytes = chunk.as_ref();
        downloaded += bytes.len() as u64;
        if downloaded > MAX_ARCHIVE_BYTES {
            return Err(DownloadFailure::fatal(
                "update archive exceeds the size limit",
            ));
        }
        hasher.update(bytes);
        tokio::io::AsyncWriteExt::write_all(&mut file, bytes)
            .await
            .map_err(|error| DownloadFailure::fatal(format!("update download: {error}")))?;
        progress(downloaded, total_bytes);
    }
    if let Some(total) = total_bytes
        && downloaded != total
    {
        return Err(DownloadFailure::retryable(format!(
            "update download ended early: {downloaded} of {total} bytes"
        )));
    }
    tokio::io::AsyncWriteExt::flush(&mut file)
        .await
        .map_err(|error| DownloadFailure::fatal(format!("update download: {error}")))?;
    Ok(hex::encode(hasher.finalize()))
}

/// Streamed SHA256-hashing download reused by the sing-box archive fetch.
pub async fn download_archive_for_tunnel(
    client: &reqwest::Client,
    url: &str,
    destination: &Path,
) -> Result<String, String> {
    download_archive(client, url, destination, &|_: u64, _: Option<u64>| {})
        .await
        .0
        .map_err(|failure| failure.message)
}
/// Download, verify and extract the release for this platform into a fresh
/// temporary directory, validate the complete bundle, then atomically publish
/// an immutable version directory reference in the update marker. `job`
/// receives the archive transfer's progress and the phases after it.
pub async fn stage_release(
    client: &reqwest::Client,
    data_directory: &Path,
    release: &Release,
    job: &UpdateJobs,
) -> (Result<(), String>, Option<bool>) {
    let mut proxy_health: Option<bool> = None;
    let stage = async {
        let (archive_url, checksum_url, package_prefix) = release_asset_urls(release)?;
        let version = release.version.to_string();
        let updates = updates_directory(data_directory);
        tokio::fs::create_dir_all(&updates)
            .await
            .map_err(|error| format!("updates directory: {error}"))?;
        let sent = client.get(&checksum_url).send().await;
        proxy_health = match &sent {
            Ok(response) => Some(response.status().as_u16() != 407),
            Err(error) => error.is_connect().then_some(false),
        };
        let checksum_response =
            sent.map_err(|error| format!("checksum download unreachable: {error}"))?;
        if !checksum_response.status().is_success() {
            return Err(format!(
                "checksum download HTTP {}",
                checksum_response.status()
            ));
        }
        let checksum_bytes = capped_body(checksum_response, MAX_SHA_BYTES).await?;
        let expected = parse_sha256_sidecar(&String::from_utf8_lossy(&checksum_bytes))?;
        let temporary = updates.join(format!(".download-{}.tar.gz", uuid::Uuid::new_v4()));
        let result = async {
            let progress = |downloaded: u64, total: Option<u64>| job.progress(downloaded, total);
            let mut attempts_left = DOWNLOAD_ATTEMPTS - 1;
            let digest = loop {
                // A retry starts the transfer over, so the progress does too.
                job.progress(0, None);
                let (attempted, archive_health) =
                    download_archive(client, &archive_url, &temporary, &progress).await;
                // Failure dominates; a reached checksum response is never
                // erased by a later neutral (timeout/decode) archive verdict.
                proxy_health = merge_health(proxy_health, archive_health);
                match attempted {
                    Ok(digest) => break digest,
                    Err(failure) if failure.retryable && attempts_left > 0 => {
                        attempts_left -= 1;
                        tokio::time::sleep(DOWNLOAD_RETRY_DELAY).await;
                    }
                    Err(failure) => return Err(failure.message),
                }
            };
            job.set_phase(UpdatePhase::Verifying);
            if digest != expected {
                return Err(format!(
                    "update archive SHA256 mismatch: expected {expected}, got {digest}"
                ));
            }
            // Extract into a private staging directory; the directory the
            // previous marker references stays untouched until the complete
            // bundle has been validated and the marker is switched.
            let staging = updates.join(format!(".stage-{}", uuid::Uuid::new_v4()));
            tokio::fs::create_dir_all(&staging)
                .await
                .map_err(|error| format!("staging directory: {error}"))?;
            let prepared = async {
                let archive_path = temporary.clone();
                let prefix = package_prefix.clone();
                let target = staging.clone();
                tokio::task::spawn_blocking(move || {
                    extract_archive(&archive_path, &target, &prefix)
                })
                .await
                .map_err(|error| format!("update extraction: {error}"))??;
                let binary = staging.join("bin").join(binary_name());
                if !binary.is_file() {
                    return Err("update archive has no gateway binary".to_string());
                }
                if !staging.join("frontend/dist/index.html").is_file() {
                    return Err("update archive has no frontend bundle".to_string());
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755))
                        .map_err(|error| format!("binary permissions: {error}"))?;
                }
                Ok::<(), String>(())
            }
            .await;
            if let Err(message) = prepared {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return Err(message);
            }
            let previous = read_marker(data_directory);
            // Older installed launchers resolve the version directory directly.
            let legacy = version_directory(data_directory, &version);
            let final_name = if legacy.exists() {
                format!("{version}-{}", uuid::Uuid::new_v4().simple())
            } else {
                version.clone()
            };
            let destination = updates.join(&final_name);
            if let Err(error) = tokio::fs::rename(&staging, &destination).await {
                let _ = tokio::fs::remove_dir_all(&staging).await;
                return Err(format!("staging directory: {error}"));
            }
            if let Err(message) = write_marker_record(data_directory, &version, Some(&final_name)) {
                let _ = tokio::fs::remove_dir_all(&destination).await;
                return Err(message);
            }
            // The marker now points at the complete new directory. Drop only
            // the superseded same-version staging; other versions are cleaned
            // by handoff_target once the installation passes them.
            if let Some(previous) = previous
                && previous.version == version
                && let Some(previous_directory) = marker_stage_directory(data_directory, &previous)
                && previous_directory != destination
                && previous_directory != legacy
            {
                let _ = tokio::fs::remove_dir_all(previous_directory).await;
            }
            Ok(())
        }
        .await;
        let _ = tokio::fs::remove_file(&temporary).await;
        result
    }
    .await;
    (stage, proxy_health)
}

fn error(status: StatusCode, message: impl Into<String>) -> axum::response::Response {
    (status, Json(json!({"error":{"message":message.into()}}))).into_response()
}
pub async fn version() -> axum::response::Response {
    Json(json!({"version": CURRENT_VERSION})).into_response()
}
pub async fn check_update(State(state): State<AppState>) -> axum::response::Response {
    match check_update_value(&state).await {
        Ok(result) => Json(result).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}
/// Latest-release lookup shared by the console System page and the MCP
/// `check_update` tool. Reads GitHub only; nothing is downloaded or staged.
pub(crate) async fn check_update_value(state: &AppState) -> Result<Value, String> {
    let client = github_client()?;
    let snapshot = state.snapshots.get();
    let client = state
        .proxies
        .select_default(
            &state.store,
            &state.keys,
            snapshot.proxy_pool_enabled,
            snapshot.connect_timeout_seconds,
            true,
            client,
        )
        .await;
    let token = std::env::var("SEPIA_GITHUB_TOKEN").ok();
    let (checked, proxy_health) =
        fetch_release(&client.client, &update_source(), token.as_deref()).await;
    if let Some(healthy) = proxy_health {
        state
            .proxies
            .record(&state.store, &client, healthy, 0, "update check failed")
            .await;
    }
    let release = checked?;
    Ok(json!({
        "current_version": CURRENT_VERSION,
        "latest_version": release.version.to_string(),
        "update_available": release.version > current_version(),
        "release_notes": release.notes,
        "published_at": release.published_at,
        "release_url": release.url,
        "platform_supported": platform_artifact().is_some(),
    }))
}
/// Snapshot of the running or last finished update. The console polls it
/// while an update is in progress.
pub async fn update_status(State(state): State<AppState>) -> axum::response::Response {
    Json(state.self_update.snapshot()).into_response()
}
pub async fn apply_update(State(state): State<AppState>) -> axum::response::Response {
    if platform_artifact().is_none() {
        return error(
            StatusCode::BAD_REQUEST,
            "self-update is not available on this platform",
        );
    }
    let Ok(operation) = state.maintenance().try_operation() else {
        return error(
            StatusCode::CONFLICT,
            "a database switch or update is already in progress",
        );
    };
    let client = match github_client() {
        Ok(client) => client,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let snapshot = state.snapshots.get();
    let client = state
        .proxies
        .select_default(
            &state.store,
            &state.keys,
            snapshot.proxy_pool_enabled,
            snapshot.connect_timeout_seconds,
            true,
            client,
        )
        .await;
    let token = std::env::var("SEPIA_GITHUB_TOKEN").ok();
    let (checked, check_health) =
        fetch_release(&client.client, &update_source(), token.as_deref()).await;
    if let Some(healthy) = check_health {
        state
            .proxies
            .record(&state.store, &client, healthy, 0, "update check failed")
            .await;
    }
    let release = match checked {
        Ok(release) => release,
        Err(message) => return error(StatusCode::BAD_GATEWAY, message),
    };
    if release.version <= current_version() {
        return error(StatusCode::BAD_REQUEST, "no newer release is available");
    }
    let version = release.version.to_string();
    if !state.self_update.begin(&version) {
        return error(StatusCode::CONFLICT, "an update is already in progress");
    }
    // The archive transfer takes minutes on a slow route, far longer than a
    // reverse proxy keeps a request open, so it runs on its own.
    tokio::spawn(install_update(state.clone(), client, release, operation));
    (
        StatusCode::ACCEPTED,
        Json(json!({"version": version, "status": "downloading"})),
    )
        .into_response()
}

/// Downloads, verifies and stages the release off the request, then hands
/// over to `schedule_restart`. A failure releases the maintenance operation
/// and reaches the console through the job state.
async fn install_update(
    state: AppState,
    client: crate::proxy::Selection,
    release: Release,
    operation: crate::maintenance::OperationGuard,
) {
    let (staged, stage_health) = stage_release(
        &client.client,
        &state.data_directory,
        &release,
        &state.self_update,
    )
    .await;
    if let Some(healthy) = stage_health {
        state
            .proxies
            .record(&state.store, &client, healthy, 0, "update download failed")
            .await;
    }
    match staged {
        Ok(()) => {
            state.self_update.set_phase(UpdatePhase::Restarting);
            schedule_restart(
                state.data_directory.clone(),
                state.tunnels.clone(),
                state.proxies.clone(),
                operation,
                state.self_update.clone(),
            );
        }
        Err(message) => state.self_update.fail(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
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

    // The tar writer refuses `..` paths, so craft the hostile header bytes
    // directly to prove the reader-side guard rejects a malicious archive.
    fn raw_path_archive_bytes(path: &str, contents: &[u8]) -> Vec<u8> {
        let mut header = tar::Header::new_gnu();
        header.set_size(contents.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        let name = header.as_old_mut().name.as_mut_slice();
        name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, contents).unwrap();
        let raw = builder.into_inner().unwrap();
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        std::io::Write::write_all(&mut encoder, &raw).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn safe_relative_path_strips_prefix_and_rejects_traversal() {
        let prefix = "sepia-1.2.3-linux-x64";
        assert_eq!(
            safe_relative_path(Path::new("sepia-1.2.3-linux-x64/bin/sepia-gateway"), prefix)
                .unwrap(),
            PathBuf::from("bin/sepia-gateway")
        );
        assert!(
            safe_relative_path(Path::new("sepia-1.2.3-linux-x64/../../etc/passwd"), prefix)
                .is_err()
        );
        assert!(safe_relative_path(Path::new("/etc/passwd"), prefix).is_err());
        assert!(safe_relative_path(Path::new("other-package/bin/sepia-gateway"), prefix).is_err());
    }

    #[test]
    fn write_marker_replaces_an_existing_marker() {
        let directory = tempfile::tempdir().unwrap();
        write_marker(directory.path(), "9.8.7").unwrap();
        assert_eq!(read_marker(directory.path()).unwrap().version, "9.8.7");
        // A second update rewrites current.json in place. `rename` cannot
        // replace an existing file on Windows, so this is the regression: the
        // second in-app update used to fail while the first one succeeded.
        write_marker(directory.path(), "9.8.8").unwrap();
        assert_eq!(read_marker(directory.path()).unwrap().version, "9.8.8");
        let leftovers = std::fs::read_dir(updates_directory(directory.path()))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(".current-"))
            .count();
        assert_eq!(leftovers, 0, "temporary marker files must not survive");
    }

    #[test]
    fn parse_sha256_sidecar_accepts_sum_format_and_rejects_garbage() {
        let hash = "a".repeat(64);
        assert_eq!(
            parse_sha256_sidecar(&format!(
                "{}  sepia-1.2.3-linux-x64.tar.gz\n",
                hash.to_uppercase()
            ))
            .unwrap(),
            hash
        );
        assert!(parse_sha256_sidecar("").is_err());
        assert!(parse_sha256_sidecar("not-a-hash").is_err());
        assert!(parse_sha256_sidecar(&"a".repeat(63)).is_err());
    }

    #[test]
    fn parse_release_reads_tag_notes_and_assets() {
        let body = json!({
            "tag_name": "v1.2.3",
            "body": "release notes",
            "published_at": "2026-11-19T00:00:00Z",
            "html_url": "https://example.test/release",
            "assets": [
                {"name": "sepia-1.2.3-linux-x64.tar.gz", "browser_download_url": "https://example.test/archive"},
                {"name": "sepia-1.2.3-linux-x64.tar.gz.sha256", "browser_download_url": "https://example.test/checksum"},
                {"name": "incomplete"}
            ]
        });
        let release = parse_release(&body).unwrap();
        assert_eq!(release.version.to_string(), "1.2.3");
        assert_eq!(release.notes, "release notes");
        assert_eq!(release.assets.len(), 2);
        assert!(parse_release(&json!({"tag_name": "not-semver"})).is_err());
        assert!(parse_release(&json!({})).is_err());
    }

    async fn receive(
        directory: &Path,
        chunks: impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> + Unpin,
        announced: Option<u64>,
    ) -> (Result<String, DownloadFailure>, Vec<(u64, Option<u64>)>) {
        let file = tokio::fs::File::create(directory.join("archive.part"))
            .await
            .unwrap();
        let reported = std::sync::Mutex::new(Vec::new());
        let result = stream_archive(
            chunks,
            file,
            std::time::Duration::from_secs(5),
            announced,
            &|downloaded: u64, total: Option<u64>| {
                reported.lock().unwrap().push((downloaded, total))
            },
        )
        .await;
        (result, reported.into_inner().unwrap())
    }

    // A silent source must fail the transfer: the old loop awaited the next
    // chunk forever, and the update hung until a reverse proxy dropped it.
    #[tokio::test]
    async fn a_stalled_archive_transfer_fails_instead_of_hanging() {
        let directory = tempfile::tempdir().unwrap();
        let chunks = futures_util::stream::iter([Ok::<Vec<u8>, std::io::Error>(vec![1, 2, 3])])
            .chain(futures_util::stream::pending());
        let file = tokio::fs::File::create(directory.path().join("archive.part"))
            .await
            .unwrap();
        let failure = stream_archive(
            chunks,
            file,
            std::time::Duration::from_millis(100),
            Some(10),
            &|_, _| {},
        )
        .await
        .unwrap_err();
        assert!(failure.retryable, "{failure:?}");
        assert!(failure.message.contains("stalled"), "{failure:?}");
    }

    #[tokio::test]
    async fn a_finished_transfer_returns_its_hash_and_reports_each_chunk() {
        let directory = tempfile::tempdir().unwrap();
        let chunks = futures_util::stream::iter([
            Ok::<Vec<u8>, std::io::Error>(b"ab".to_vec()),
            Ok(b"cd".to_vec()),
        ]);
        let (result, reported) = receive(directory.path(), chunks, Some(4)).await;
        let digest = result.unwrap();
        assert_eq!(
            digest,
            "88d4266fd4e6338d13b845fcf289579d209c897823b9217da3e161936f031589"
        );
        assert_eq!(reported, vec![(2, Some(4)), (4, Some(4))]);
    }

    #[tokio::test]
    async fn a_transfer_short_of_its_announced_size_is_retried_not_rejected() {
        let directory = tempfile::tempdir().unwrap();
        let chunks = futures_util::stream::iter([Ok::<Vec<u8>, std::io::Error>(b"ab".to_vec())]);
        let (result, _) = receive(directory.path(), chunks, Some(4)).await;
        let failure = result.unwrap_err();
        // A cut-off transfer says nothing about the release, so it must not
        // surface as a checksum mismatch.
        assert!(failure.retryable, "{failure:?}");
        assert!(failure.message.contains("ended early"), "{failure:?}");
    }

    struct ClosedPipe;

    impl std::io::Write for ClosedPipe {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "the launcher's pipe has no reader",
            ))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            ))
        }
    }

    // A failed handoff used to be reported with `eprintln!`, which panics on
    // a closed stderr; the panic skipped the cleanup, and the update stayed
    // on "restarting" although the gateway was still running.
    #[test]
    fn a_failed_handoff_report_survives_a_dead_stderr() {
        report_handoff_failure(&mut ClosedPipe, "self-update handoff rejected");
    }

    #[test]
    fn extract_archive_rejects_entries_outside_the_package() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("escape.tar.gz");
        std::fs::write(&archive, raw_path_archive_bytes("../outside.txt", b"pwned")).unwrap();
        let destination = directory.path().join("staged");
        let error = extract_archive(&archive, &destination, "sepia-1.2.3-linux-x64").unwrap_err();
        assert!(error.contains("outside package directory"), "{error}");
        assert!(!directory.path().join("outside.txt").exists());
    }

    #[test]
    fn extract_archive_unpacks_regular_entries() {
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("package.tar.gz");
        std::fs::write(
            &archive,
            archive_bytes(&[
                ("sepia-1.2.3-linux-x64/bin/sepia-gateway", b"binary"),
                ("sepia-1.2.3-linux-x64/frontend/dist/index.html", b"<html>"),
            ]),
        )
        .unwrap();
        let destination = directory.path().join("staged");
        extract_archive(&archive, &destination, "sepia-1.2.3-linux-x64").unwrap();
        assert_eq!(
            std::fs::read(destination.join("bin/sepia-gateway")).unwrap(),
            b"binary"
        );
        assert_eq!(
            std::fs::read(destination.join("frontend/dist/index.html")).unwrap(),
            b"<html>"
        );
    }
}
