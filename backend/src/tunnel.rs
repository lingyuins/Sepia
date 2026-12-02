//! sing-box sidecar supervisor for airport tunnel nodes (vmess/vless/trojan/ss).
//!
//! The gateway cannot speak these protocols itself, so it runs one local
//! sing-box process that exposes a loopback SOCKS inlet per tunnel entry; the
//! pool/health/round-robin machinery then treats each inlet as an ordinary
//! socks5 proxy. The supervisor reconciles the desired inlet set every few
//! seconds: a changed spec/credential set regenerates the config and restarts
//! the child, a dead child is respawned, and no tunnel entries means no child.
//!
//! Binary resolution: workspace setting `sing_box_path` (a local executable)
//! wins; otherwise `<data>/sing-box/sing-box[.exe]`, auto-downloaded from the
//! official GitHub release (SHA256-verified via the asset `digest` field) the
//! first time tunnel nodes exist and the pool switch is on.

use crate::Store;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::process::{Child, Command};

const RELEASE_API: &str = "https://api.github.com/repos/SagerNet/sing-box/releases/latest";
const MAX_API_BYTES: u64 = 2 * 1024 * 1024;
const RECONCILE_SECONDS: u64 = 5;

/// What the console shows about the sidecar. `state` is one of
/// idle / downloading / running / error; `ready` counts live inlets.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct TunnelStatus {
    pub state: String,
    pub binary_path: String,
    pub version: String,
    pub error: String,
    pub entries: i64,
    pub ready: i64,
}

#[derive(Default)]
struct SupervisorState {
    status: TunnelStatus,
    child: Option<Child>,
    /// Spec fingerprint the running child was started with.
    running_fingerprint: String,
    /// Inlets confirmed listening (TCP connect probe).
    ready: HashSet<i64>,
    downloading: bool,
}

/// Process-wide sidecar supervisor. Cheap to clone (Arc).
#[derive(Clone, Default)]
pub struct TunnelSupervisor {
    inner: Arc<Mutex<SupervisorState>>,
}

pub fn shared() -> TunnelSupervisor {
    TunnelSupervisor::default()
}

impl TunnelSupervisor {
    pub fn status(&self) -> TunnelStatus {
        let state = self.inner.lock().unwrap();
        let mut status = state.status.clone();
        status.ready = state.ready.len() as i64;
        status
    }

    fn set_status(&self, state: &str, error: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.status.state = state.into();
        inner.status.error = error.into();
    }

    /// Reconcile once: desired inlets vs the running child. Called by the
    /// periodic sweep and (optionally) after a manual refresh.
    pub async fn reconcile(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        proxies: &crate::proxy::ProxyRuntime,
        data_directory: &Path,
    ) {
        let snapshot = store.settings().await.ok();
        let enabled = snapshot
            .as_ref()
            .and_then(|settings| settings.get("proxy_pool_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let configured_path = snapshot
            .as_ref()
            .and_then(|settings| settings.get("sing_box_path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let entries = match store.tunnel_entries().await {
            Ok(entries) => entries,
            Err(message) => {
                self.set_status("error", &message);
                return;
            }
        };
        // Only enabled entries in enabled pools get an inlet.
        let pools = store.proxy_pools().await.unwrap_or_default();
        let enabled_pools: HashSet<i64> = pools
            .iter()
            .filter(|pool| pool.enabled)
            .map(|pool| pool.id)
            .collect();
        let desired: Vec<_> = entries
            .into_iter()
            .filter(|entry| entry.enabled && enabled_pools.contains(&entry.pool_id))
            .collect();
        {
            let mut inner = self.inner.lock().unwrap();
            inner.status.entries = desired.len() as i64;
        }
        if !enabled || desired.is_empty() {
            self.stop_child();
            proxies.set_ready(HashSet::new());
            self.set_status("idle", "");
            return;
        }
        // Build the desired config: one socks inlet + one outbound per node.
        let mut inlets = Vec::new();
        let mut outbounds = Vec::new();
        let mut spec_fingerprint = String::new();
        let mut ports: Vec<(i64, i64)> = Vec::new();
        for entry in &desired {
            let Some(spec) = (match entry.tunnel_spec(keys) {
                Ok(spec) => spec,
                Err(message) => {
                    eprintln!("tunnel entry {} spec unreadable: {message}", entry.id);
                    None
                }
            }) else {
                continue;
            };
            let port = match entry.local_port {
                Some(port) => port,
                None => match store.ensure_tunnel_port(entry.id).await {
                    Ok(port) => port,
                    Err(message) => {
                        eprintln!("tunnel entry {} port: {message}", entry.id);
                        continue;
                    }
                },
            };
            let tag = format!("node-{}", entry.id);
            let mut outbound = spec;
            outbound["tag"] = json!(tag);
            inlets.push(json!({
                "type": "socks",
                "tag": format!("in-{tag}"),
                "listen": "127.0.0.1",
                "listen_port": port,
            }));
            spec_fingerprint.push_str(&format!("{tag}:{port}:{}\n", outbound));
            outbounds.push(outbound);
            ports.push((entry.id, port));
        }
        if inlets.is_empty() {
            self.stop_child();
            proxies.set_ready(HashSet::new());
            self.set_status("idle", "");
            return;
        }
        let config = json!({
            "log": {"level": "warn"},
            "inbounds": inlets,
            "outbounds": outbounds,
        });
        let fingerprint = {
            use sha2::{Digest, Sha256};
            hex::encode(Sha256::digest(spec_fingerprint.as_bytes()))
        };
        // Resolve the binary (download on first use when no path is configured).
        let binary = match self.resolve_binary(&configured_path, data_directory).await {
            Ok(binary) => binary,
            Err(message) => {
                self.set_status("error", &message);
                proxies.set_ready(HashSet::new());
                return;
            }
        };
        {
            let mut inner = self.inner.lock().unwrap();
            inner.status.binary_path = binary.display().to_string();
        }
        let needs_restart = {
            let inner = self.inner.lock().unwrap();
            inner.child.is_none() || inner.running_fingerprint != fingerprint
        };
        if needs_restart {
            self.stop_child();
            let config_path = sing_box_directory(data_directory).join("config.json");
            if let Err(message) = write_config(&config_path, &config).await {
                self.set_status("error", &message);
                return;
            }
            match spawn(&binary, &config_path) {
                Ok(child) => {
                    let mut inner = self.inner.lock().unwrap();
                    inner.child = Some(child);
                    inner.running_fingerprint = fingerprint;
                    inner.ready.clear();
                }
                Err(message) => {
                    self.set_status("error", &message);
                    return;
                }
            }
        }
        // Detect a dead child and respawn on the next tick.
        let dead = {
            let mut inner = self.inner.lock().unwrap();
            match inner.child.as_mut() {
                Some(child) => match child.try_wait() {
                    Ok(Some(_)) => true,
                    Ok(None) => false,
                    Err(_) => true,
                },
                None => true,
            }
        };
        if dead {
            self.stop_child();
            proxies.set_ready(HashSet::new());
            self.set_status("error", "sing-box exited; will respawn");
            return;
        }
        // Probe each inlet; publish the live set to the proxy runtime.
        let mut ready = HashSet::new();
        for (entry_id, port) in &ports {
            if probe_port(*port).await {
                ready.insert(*entry_id);
            }
        }
        proxies.set_ready(ready.clone());
        {
            let mut inner = self.inner.lock().unwrap();
            inner.ready = ready;
        }
        self.set_status("running", "");
    }

    fn stop_child(&self) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(mut child) = inner.child.take() {
            let _ = child.start_kill();
        }
        inner.running_fingerprint.clear();
        inner.ready.clear();
    }

    async fn resolve_binary(
        &self,
        configured_path: &str,
        data_directory: &Path,
    ) -> Result<PathBuf, String> {
        if !configured_path.is_empty() {
            let path = PathBuf::from(configured_path);
            if path.is_file() {
                return Ok(path);
            }
            return Err(format!("sing_box_path does not exist: {configured_path}"));
        }
        let path = default_binary_path(data_directory);
        if path.is_file() {
            return Ok(path);
        }
        // Serialize downloads: only one reconcile may fetch at a time.
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.downloading {
                return Err("sing-box download already in progress".into());
            }
            inner.downloading = true;
        }
        self.set_status("downloading", "");
        let result = download_binary(data_directory, &path).await;
        self.inner.lock().unwrap().downloading = false;
        result.map(|_| path)
    }
}

pub fn sing_box_directory(data_directory: &Path) -> PathBuf {
    data_directory.join("sing-box")
}

fn default_binary_path(data_directory: &Path) -> PathBuf {
    sing_box_directory(data_directory).join(if cfg!(windows) {
        "sing-box.exe"
    } else {
        "sing-box"
    })
}

async fn write_config(path: &Path, config: &Value) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("sing-box directory: {e}"))?;
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    tokio::fs::write(path, text)
        .await
        .map_err(|e| format!("sing-box config: {e}"))
}

fn spawn(binary: &Path, config_path: &Path) -> Result<Child, String> {
    let mut command = Command::new(binary);
    command
        .arg("run")
        .arg("-c")
        .arg(config_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: never flash a console window on Windows.
        command.creation_flags(0x0800_0000);
    }
    command
        .spawn()
        .map_err(|e| format!("sing-box spawn failed: {e}"))
}

async fn probe_port(port: i64) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_millis(300),
        tokio::net::TcpStream::connect(("127.0.0.1", port as u16)),
    )
    .await
    .map(|result| result.is_ok())
    .unwrap_or(false)
}

/// The release asset name for this platform, e.g. sing-box-1.14.7-windows-amd64.zip.
fn platform_asset(version: &str) -> Option<(String, bool)> {
    let (os, arch) = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => ("windows", "amd64"),
        ("windows", "aarch64") => ("windows", "arm64"),
        ("linux", "x86_64") => ("linux", "amd64"),
        ("linux", "aarch64") => ("linux", "arm64"),
        ("macos", "x86_64") => ("darwin", "amd64"),
        ("macos", "aarch64") => ("darwin", "arm64"),
        _ => return None,
    };
    let zip = os == "windows";
    let ext = if zip { "zip" } else { "tar.gz" };
    Some((format!("sing-box-{version}-{os}-{arch}.{ext}"), zip))
}

/// Download + SHA256-verify + extract the sing-box binary for this platform.
/// Reuses the self-update download/verify facilities; the release JSON carries
/// a per-asset `digest` ("sha256:<hex>"), so no sidecar file is needed.
async fn download_binary(data_directory: &Path, destination: &Path) -> Result<(), String> {
    let client = crate::self_update::github_client_for_tunnel()?;
    let response = client
        .get(RELEASE_API)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", concat!("Sepia/", env!("CARGO_PKG_VERSION")))
        .send()
        .await
        .map_err(|e| format!("sing-box release unreachable: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("sing-box release HTTP {}", response.status()));
    }
    let bytes = crate::self_update::capped_body_for_tunnel(response, MAX_API_BYTES).await?;
    let body: Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("sing-box release unreadable: {e}"))?;
    let version = body
        .get("tag_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches('v')
        .to_string();
    if version.is_empty() {
        return Err("sing-box release has no version".into());
    }
    let (asset_name, zip) =
        platform_asset(&version).ok_or("sing-box is not available on this platform")?;
    let asset = body
        .get("assets")
        .and_then(Value::as_array)
        .and_then(|assets| {
            assets.iter().find(|asset| {
                asset.get("name").and_then(Value::as_str) == Some(asset_name.as_str())
            })
        })
        .ok_or_else(|| format!("sing-box release is missing asset {asset_name}"))?;
    let url = asset
        .get("browser_download_url")
        .and_then(Value::as_str)
        .ok_or("sing-box asset has no download url")?;
    let expected = asset
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .ok_or("sing-box asset has no sha256 digest")?
        .to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("sing-box asset digest is not a SHA256 hash".into());
    }
    let directory = sing_box_directory(data_directory);
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| format!("sing-box directory: {e}"))?;
    let temporary = directory.join(format!(".download-{}", uuid::Uuid::new_v4()));
    let result = async {
        let digest =
            crate::self_update::download_archive_for_tunnel(&client, url, &temporary).await?;
        if digest != expected {
            return Err(format!(
                "sing-box archive SHA256 mismatch: expected {expected}, got {digest}"
            ));
        }
        let archive = temporary.clone();
        let target = destination.to_path_buf();
        let prefix = format!("sing-box-{version}-{}", platform_suffix());
        tokio::task::spawn_blocking(move || extract_binary(&archive, &target, &prefix, zip))
            .await
            .map_err(|e| format!("sing-box extraction: {e}"))??;
        if !destination.is_file() {
            return Err("sing-box archive has no binary".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("sing-box permissions: {e}"))?;
        }
        Ok(())
    }
    .await;
    let _ = tokio::fs::remove_file(&temporary).await;
    result
}

fn platform_suffix() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-amd64",
        ("windows", "aarch64") => "windows-arm64",
        ("linux", "x86_64") => "linux-amd64",
        ("linux", "aarch64") => "linux-arm64",
        ("macos", "x86_64") => "darwin-amd64",
        ("macos", "aarch64") => "darwin-arm64",
        _ => "unknown",
    }
}

/// Extract just the sing-box executable from the release archive, guarding
/// against path traversal. `prefix` is the top-level directory inside it.
fn extract_binary(
    archive_path: &Path,
    destination: &Path,
    prefix: &str,
    zip: bool,
) -> Result<(), String> {
    let binary_name = if cfg!(windows) {
        "sing-box.exe"
    } else {
        "sing-box"
    };
    if zip {
        let file =
            std::fs::File::open(archive_path).map_err(|e| format!("sing-box archive: {e}"))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
            let name = entry.name().to_string();
            let Some(relative) = name.strip_prefix(&format!("{prefix}/")) else {
                continue;
            };
            if relative != binary_name {
                continue;
            }
            if relative.contains("..") || relative.contains('/') || relative.contains('\\') {
                return Err("unsafe sing-box archive path".into());
            }
            let mut output = std::fs::File::create(destination).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut output).map_err(|e| e.to_string())?;
            return Ok(());
        }
        Err("sing-box zip has no binary".into())
    } else {
        let file =
            std::fs::File::open(archive_path).map_err(|e| format!("sing-box archive: {e}"))?;
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
        for entry in archive.entries().map_err(|e| e.to_string())? {
            let mut entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path().map_err(|e| e.to_string())?.into_owned();
            let Some(relative) = path.strip_prefix(prefix).ok().and_then(|p| p.to_str()) else {
                continue;
            };
            if relative != binary_name {
                continue;
            }
            if relative.contains("..") {
                return Err("unsafe sing-box archive path".into());
            }
            entry
                .unpack(destination)
                .map_err(|e| format!("sing-box extract: {e}"))?;
            return Ok(());
        }
        Err("sing-box archive has no binary".into())
    }
}

/// Periodic sweep: reconcile the sidecar every few seconds. Spawned once at
/// startup; it exits only when the process does.
pub fn spawn_sweep(
    supervisor: TunnelSupervisor,
    store: Store,
    keys: crate::KeyStore,
    proxies: crate::proxy::ProxyRuntime,
    data_directory: PathBuf,
) {
    tokio::spawn(async move {
        loop {
            supervisor
                .reconcile(&store, &keys, &proxies, &data_directory)
                .await;
            tokio::time::sleep(std::time::Duration::from_secs(RECONCILE_SECONDS)).await;
        }
    });
}
