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
use std::time::Duration;
use tokio::process::{Child, Command};
use tokio::time::{Instant, timeout_at};

const RELEASE_API: &str = "https://api.github.com/repos/SagerNet/sing-box/releases/latest";
const MAX_API_BYTES: u64 = 2 * 1024 * 1024;
const RECONCILE_SECONDS: u64 = 5;
// Leave room for a bounded stop and cleanup within a 60s maintenance drain.
const RECONCILE_TIMEOUT: Duration = Duration::from_secs(55);
/// Resolve result while a detached archive download is running or was just
/// started: reconcile must report `downloading`, not an error.
const DOWNLOAD_PENDING: &str = "sing-box download in progress";
const FIRST_DOWNLOAD_RETRY: Duration = Duration::from_secs(30);
const MAX_DOWNLOAD_RETRY: Duration = Duration::from_secs(300);
/// Interrupted transfer leftovers (`.download-*`/`.staged-*`) younger than
/// this are left alone; anything older belongs to no live download.
const STALE_DOWNLOAD_AFTER: Duration = Duration::from_secs(5 * 60);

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

struct DownloadFailure {
    retry_at: Instant,
    delay: Duration,
    message: String,
}

#[derive(Default)]
struct SupervisorState {
    status: TunnelStatus,
    child: Option<Child>,
    /// A killed child whose exit was NOT confirmed within the bounded wait.
    /// Kept (kill_on_drop) so a wedged process is never forgotten: reconcile
    /// retries the wait and refuses to spawn a replacement that would race
    /// the old process for the inlet ports.
    stopping: Option<Child>,
    /// Cooperative stop flag for the periodic sweep. Shutdown sets the
    /// terminal latch, then polls this until the sweep confirms it has left
    /// reconcile — the sweep is NEVER aborted, because an abort can land
    /// inside write_config/download and strand the plaintext credential file.
    sweep_stop: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Set by the sweep right before it exits in response to `sweep_stop`.
    sweep_stopped: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// Config path the sweep last wrote and has not consumed (spawned sing-box
    /// parsed it) yet. Shutdown removes it after the sweep is confirmed gone:
    /// the cooperative stop can land between write and spawn, and the
    /// plaintext credentials must not survive the handoff.
    config_path: Option<PathBuf>,
    /// Spec fingerprint the running child was started with.
    running_fingerprint: String,
    /// Inlets confirmed listening (TCP connect probe).
    ready: crate::proxy::ReadyInlets,
    /// Binary path whose `sing-box version` output is cached in `status.version`.
    version_path: String,
    /// Binary path the running child was actually spawned with. A changed
    /// `sing_box_path` setting must restart the child, not just relabel status.
    running_binary: String,
    /// The detached sing-box archive download, if one was ever started.
    /// "A download is running" = the handle is present and not finished; a
    /// finished handle is simply replaced by the next download. Detached so
    /// the transfer is bounded only by the per-chunk idle limit and the size
    /// cap, never by the 5 s reconcile cadence or its total budget.
    download: Option<tokio::task::JoinHandle<()>>,
    /// The task can publish its result before its handle reports completion.
    /// Keep the handle for shutdown and serialization until it actually exits.
    download_published: bool,
    /// Independent of the console label: idle and manual paths can replace it.
    download_failure: Option<DownloadFailure>,
    /// Terminal flag set by `shutdown()`: once true no reconcile may ever
    /// spawn again (self-update exec/exit does not run destructors, so a
    /// post-shutdown respawn would orphan sing-box holding the inlet ports).
    shutting_down: bool,
    /// Recoverable latch for a self-update handoff: no reconcile may allocate,
    /// write or spawn while the replacement process is being launched. Cleared
    /// by `resume_after_handoff` if the launch fails.
    handoff_paused: bool,
    /// Last self-update handoff failure, kept visible to the console even
    /// after reconcile reports the sidecar running again.
    handoff_error: String,
}

/// Process-wide sidecar supervisor. Cheap to clone (Arc).
#[derive(Clone)]
pub struct TunnelSupervisor {
    inner: Arc<Mutex<SupervisorState>>,
    /// Serializes reconcile against handoff pause so an in-flight reconcile
    /// finishes (or observes the pause latch) before the child is killed.
    reconcile_lock: Arc<tokio::sync::Mutex<()>>,
    /// Wakes the sweep's sleep when a paused handoff fails and probing should
    /// resume immediately instead of waiting for the next reconcile interval.
    wake: Arc<tokio::sync::Notify>,
    release_api: Arc<str>,
    release_header_timeout: Duration,
    release_timeout: Duration,
    #[cfg(test)]
    before_probe: Arc<crate::job_test::Pause>,
    #[cfg(test)]
    before_download_cleanup: Arc<crate::job_test::Pause>,
    #[cfg(test)]
    after_download_publish: Arc<crate::job_test::Pause>,
}

impl Default for TunnelSupervisor {
    fn default() -> Self {
        Self {
            inner: Arc::new(Mutex::new(SupervisorState::default())),
            reconcile_lock: Arc::new(tokio::sync::Mutex::new(())),
            wake: Arc::new(tokio::sync::Notify::new()),
            release_api: RELEASE_API.into(),
            release_header_timeout: Duration::from_secs(8),
            release_timeout: Duration::from_secs(10),
            #[cfg(test)]
            before_probe: Default::default(),
            #[cfg(test)]
            before_download_cleanup: Default::default(),
            #[cfg(test)]
            after_download_publish: Default::default(),
        }
    }
}

pub fn shared() -> TunnelSupervisor {
    TunnelSupervisor::default()
}

impl TunnelSupervisor {
    pub fn status(&self) -> TunnelStatus {
        let state = self.inner.lock().unwrap();
        let mut status = state.status.clone();
        status.ready = state.ready.len() as i64;
        if !state.handoff_error.is_empty() {
            if status.error.is_empty() {
                status.error = state.handoff_error.clone();
            } else if !status.error.contains(&state.handoff_error) {
                status.error = format!("{}; {}", state.handoff_error, status.error);
            }
        }
        status
    }

    fn set_status(&self, state: &str, error: &str) {
        self.inner.lock().unwrap().set_status(state, error);
    }

    /// Reconcile once: desired inlets vs the running child. Called by the
    /// periodic sweep and (optionally) after a manual refresh.
    pub async fn reconcile(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        proxies: &crate::proxy::ProxyRuntime,
        data_directory: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) {
        let _reconcile = self.reconcile_lock.lock().await;
        let Some(_activity) = store.maintenance().try_activity() else {
            return;
        };
        // One budget from admission through extraction, version detection and
        // the last inlet. Per-request and per-probe limits can only shorten it.
        let deadline = Instant::now() + RECONCILE_TIMEOUT;
        let work = self.reconcile_once(store, keys, proxies, data_directory, traffic);
        if timeout_at(deadline, work).await.is_err() {
            self.set_status("error", "sing-box reconcile timed out");
            // The lock stays held until cleanup. If the child cannot be reaped
            // in time, stop_child keeps it for the next reconcile.
            let cleanup = self.clear_inlets(proxies, data_directory);
            let _ = timeout_at(deadline + Duration::from_secs(3), cleanup).await;
        }
    }

    async fn reconcile_once(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        proxies: &crate::proxy::ProxyRuntime,
        data_directory: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) {
        // Terminal and handoff-pause states: nothing may respawn. Checked at
        // entry AND again inside the spawn lock (a shutdown or handoff pause
        // racing an in-flight reconcile must win before the child is installed).
        {
            let inner = self.inner.lock().unwrap();
            if inner.shutting_down || inner.handoff_paused {
                return;
            }
        }
        // A previous kill whose exit was not confirmed yet: retry the bounded
        // wait. Until the old process is really gone nothing may respawn —
        // it could still hold the inlet ports the replacement needs.
        if self.inner.lock().unwrap().stopping.is_some() {
            self.stop_child().await;
            if self.inner.lock().unwrap().stopping.is_some() {
                proxies.set_ready(HashSet::new());
                self.set_status("error", "sing-box is still stopping; will retry");
                return;
            }
        }
        let snapshot = match store.settings().await {
            Ok(settings) => settings,
            Err(message) => {
                self.handle_read_error(
                    proxies,
                    data_directory,
                    &format!("read tunnel settings: {message}"),
                )
                .await;
                return;
            }
        };
        let enabled = snapshot
            .get("proxy_pool_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        // An explicit shutdown must not depend on reading entries or pools.
        if !enabled {
            self.inner.lock().unwrap().status.entries = 0;
            self.enter_idle(proxies, data_directory).await;
            return;
        }
        let configured_path = snapshot
            .get("sing_box_path")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let entries = match store.tunnel_entries().await {
            Ok(entries) => entries,
            Err(message) => {
                self.handle_read_error(proxies, data_directory, &message)
                    .await;
                return;
            }
        };
        // Only enabled entries in enabled pools get an inlet.
        let pools = match store.proxy_pools().await {
            Ok(pools) => pools,
            Err(message) => {
                self.handle_read_error(
                    proxies,
                    data_directory,
                    &format!("read proxy pools: {message}"),
                )
                .await;
                return;
            }
        };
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
        if desired.is_empty() {
            self.enter_idle(proxies, data_directory).await;
            return;
        }
        // Build the desired config: one socks inlet + one outbound per node,
        // each inlet bound to its own outbound by an explicit route rule.
        let mut nodes: Vec<(i64, Value, i64)> = Vec::new();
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
            nodes.push((entry.id, spec, port));
        }
        if nodes.is_empty() {
            self.enter_idle(proxies, data_directory).await;
            return;
        }
        let mut config = build_config(&nodes);
        let mut ports: Vec<(i64, i64)> = nodes.iter().map(|(id, _, port)| (*id, *port)).collect();
        let mut fingerprint = config_fingerprint(&config);
        // Resolve the binary (download on first use when no path is configured).
        let binary = match self
            .resolve_binary(&configured_path, data_directory, traffic)
            .await
        {
            Ok(binary) => binary,
            Err(message) => {
                // The old child runs a spec/binary that no longer resolves:
                // stop it instead of letting it serve (and keep decrypted
                // credentials in memory) until the next successful resolve.
                #[cfg(test)]
                self.before_download_cleanup.wait().await;
                self.clear_inlets(proxies, data_directory).await;
                // resolve_binary publishes progress before spawning the download.
                // Its result may already have arrived while clearing the inlets.
                if message != DOWNLOAD_PENDING {
                    self.set_status("error", &message);
                }
                return;
            }
        };
        let cached_version = {
            let mut inner = self.inner.lock().unwrap();
            inner.status.binary_path = binary.display().to_string();
            if inner.version_path == inner.status.binary_path {
                Some(inner.status.version.clone())
            } else {
                None
            }
        };
        if cached_version.is_none() {
            let version = binary_version(&binary).await;
            let mut inner = self.inner.lock().unwrap();
            inner.status.version = version;
            inner.version_path = inner.status.binary_path.clone();
        }
        let needs_restart = {
            let inner = self.inner.lock().unwrap();
            inner.child.is_none()
                || inner.running_fingerprint != fingerprint
                || inner.running_binary != binary.display().to_string()
        };
        if needs_restart {
            self.stop_child().await;
            // The old inlets are dead the moment the child is killed: clear the
            // runtime's ready set NOW so every failure path below falls back to
            // direct instead of selecting dead ports until the next probe.
            proxies.set_ready(HashSet::new());
            // The kill may have timed out: the old process can still hold the
            // inlet ports. Never write/spawn a replacement over it — retry next
            // tick once the exit is confirmed.
            if self.inner.lock().unwrap().stopping.is_some() {
                self.set_status("error", "sing-box is still stopping; will retry");
                return;
            }
            let mut reservations = Vec::with_capacity(nodes.len());
            for (id, _, port) in &mut nodes {
                match store.reserve_tunnel_port(*id).await {
                    Ok((reserved_port, listener)) => {
                        *port = reserved_port;
                        reservations.push(listener);
                    }
                    Err(message) => {
                        self.set_status("error", &message);
                        return;
                    }
                }
            }
            config = build_config(&nodes);
            ports = nodes.iter().map(|(id, _, port)| (*id, *port)).collect();
            fingerprint = config_fingerprint(&config);
            let config_path = sing_box_directory(data_directory).join("config.json");
            // Track the plaintext file from the moment the write STARTS (it
            // may have failed halfway, leaving a credential-bearing tmp).
            let previous_config = self
                .inner
                .lock()
                .unwrap()
                .config_path
                .replace(config_path.clone());
            if let Err(message) = write_config(&config_path, &config).await {
                // The temp guard owns cleanup. No rename took place, so keep
                // any previously published file and its shutdown tracking.
                self.inner.lock().unwrap().config_path = previous_config;
                self.set_status("error", &message);
                return;
            }
            // Re-check terminal/pause state immediately before spawning: a
            // shutdown or handoff pause racing this reconcile (during
            // write_config/resolve) must prevent the child install, not
            // merely abort the sweep.
            let spawned = {
                let mut inner = self.inner.lock().unwrap();
                if inner.shutting_down || inner.handoff_paused || inner.stopping.is_some() {
                    // Lost the race: never install a child after shutdown or
                    // over a still-stopping process. The guard drops at the end
                    // of this block, before any await below.
                    None
                } else {
                    drop(reservations);
                    match spawn(&binary, &config_path) {
                        Ok(child) => {
                            inner.child = Some(child);
                            inner.running_fingerprint = fingerprint;
                            inner.running_binary = binary.display().to_string();
                            inner.ready.clear();
                            Some(Ok(()))
                        }
                        Err(message) => Some(Err(message)),
                    }
                }
            };
            match spawned {
                None => {
                    remove_config(&config_path).await;
                    self.inner.lock().unwrap().config_path = None;
                    return;
                }
                Some(Err(message)) => {
                    self.set_status("error", &message);
                    remove_config(&config_path).await;
                    self.inner.lock().unwrap().config_path = None;
                    return;
                }
                Some(Ok(())) => {
                    // sing-box reads the config at startup; once any inlet
                    // probes live the file is removed below. Until then the
                    // path stays tracked so shutdown can clean it up.
                }
            }
        }
        // Detect a dead child and respawn on the next tick.
        if !self.child_is_running() {
            self.clear_inlets(proxies, data_directory).await;
            self.set_status("error", "sing-box exited; will respawn");
            return;
        }
        // Probe each inlet; publish the live set to the proxy runtime.
        let mut ready = HashSet::new();
        for (entry_id, port) in &ports {
            #[cfg(test)]
            self.before_probe.wait().await;
            if probe_port(*port).await {
                ready.insert((*entry_id, *port));
            }
        }
        // Once an inlet is listening, sing-box has parsed the config at startup
        // — the plaintext file (decrypted uuid/passwords) is no longer needed
        // and is removed so credentials never persist on disk beside the DB.
        if !ready.is_empty() {
            remove_config(&sing_box_directory(data_directory).join("config.json")).await;
            self.inner.lock().unwrap().config_path = None;
        }
        proxies.set_ready(ready.clone());
        {
            let mut inner = self.inner.lock().unwrap();
            inner.ready = ready;
        }
        self.set_status("running", "");
    }

    fn child_is_running(&self) -> bool {
        let mut inner = self.inner.lock().unwrap();
        inner
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    async fn handle_read_error(
        &self,
        proxies: &crate::proxy::ProxyRuntime,
        data_directory: &Path,
        message: &str,
    ) {
        // Keep the last good snapshot only while its child is still serving.
        self.set_status("error", message);
        if !self.child_is_running() {
            self.clear_inlets(proxies, data_directory).await;
        }
    }

    async fn clear_inlets(&self, proxies: &crate::proxy::ProxyRuntime, data_directory: &Path) {
        proxies.set_ready(HashSet::new());
        self.stop_child().await;
        remove_config(&sing_box_directory(data_directory).join("config.json")).await;
        self.inner.lock().unwrap().config_path = None;
    }

    async fn enter_idle(&self, proxies: &crate::proxy::ProxyRuntime, data_directory: &Path) {
        self.clear_inlets(proxies, data_directory).await;
        self.set_status("idle", "");
    }

    /// Reversible pause for a database switch. Maintenance has already drained
    /// reconcile, so the sweep remains alive but cannot allocate/write/spawn.
    pub async fn pause(&self) {
        self.stop_child().await;
        self.inner.lock().unwrap().ready.clear();
    }
    /// Recoverable pause for a self-update handoff. Unlike `shutdown()` this
    /// does not latch the terminal state: if `restart_process` fails, the old
    /// gateway calls `resume_after_handoff` and its tunnel starts probing again.
    pub async fn pause_for_handoff(&self) {
        {
            let mut inner = self.inner.lock().unwrap();
            inner.handoff_paused = true;
            inner.handoff_error.clear();
        }
        // Wait for an in-flight reconcile to finish while the pause latch
        // already stops any new one from starting; then stop the child and
        // remove the plaintext config before exec/exit can strand it.
        let _reconcile = self.reconcile_lock.lock().await;
        self.stop_child().await;
        for _ in 0..3 {
            if self.inner.lock().unwrap().stopping.is_none() {
                break;
            }
            self.stop_child().await;
        }
        let config_path = self.inner.lock().unwrap().config_path.take();
        if let Some(config_path) = config_path {
            remove_config(&config_path).await;
        }
        self.inner.lock().unwrap().ready.clear();
    }
    /// Undo `pause_for_handoff` after a failed handoff attempt. Reports the
    /// failure through `status()` and wakes the sweep so probing resumes now;
    /// the terminal `shutting_down` latch is never set by handoff pause.
    pub async fn resume_after_handoff(&self, failure: Option<String>) {
        {
            let mut inner = self.inner.lock().unwrap();
            // An explicit handoff resume wakes the sweep for an immediate try.
            if inner.handoff_paused {
                inner.download_failure = None;
            }
            inner.handoff_paused = false;
            if let Some(message) = failure {
                inner.handoff_error = message.clone();
                inner.status.state = "error".into();
                inner.status.error = message;
            }
        }
        self.wake.notify_one();
    }
    /// Stop the sidecar and clear its runtime bookkeeping. Public so the
    /// self-update restart path can kill the child BEFORE exec/exit — neither
    /// runs destructors, and a surviving sing-box would hold the inlet ports
    /// the restarted gateway's supervisor needs. The sweep is stopped
    /// COOPERATIVELY (never aborted — an abort could cancel write_config or
    /// download mid-await and strand plaintext credentials or a partial
    /// binary): set the terminal latch, signal the sweep, wait for it to
    /// confirm it has left reconcile, then clean up any tracked config.
    pub async fn shutdown(&self) {
        // Mark terminal FIRST so a concurrent reconcile cannot install a new
        // child while we are stopping the sweep/old process.
        let stop = {
            let mut inner = self.inner.lock().unwrap();
            inner.shutting_down = true;
            inner.sweep_stop.clone()
        };
        // A detached archive download must not outlive this process: abort
        // it (its Drop guards and the blocking extractor remove their temp
        // files; a Windows handle still held open is swept by the next start).
        if let Some(download) = self.inner.lock().unwrap().download.take() {
            download.abort();
        }
        if let Some(stop) = stop {
            stop.store(true, std::sync::atomic::Ordering::SeqCst);
            // The sweep checks the flag between reconciles and after each
            // sleep tick; an in-flight reconcile runs to its next checkpoint
            // (the shared deadline also covers all probes). The terminal
            // latch makes any racing reconcile inert before a child install.
            let stopped = self.inner.lock().unwrap().sweep_stopped.clone();
            if let Some(stopped) = stopped {
                for _ in 0..200 {
                    if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
        // The sweep is gone (or never existed): remove any plaintext config
        // it wrote but never consumed — the cooperative stop can land between
        // write_config and spawn, and shutdown must honor the same
        // credentials-never-persist contract as every stop/error path.
        let config_path = self.inner.lock().unwrap().config_path.take();
        if let Some(config_path) = config_path {
            remove_config(&config_path).await;
        }
        self.stop_child().await;
        // A child still stopping keeps kill_on_drop; give it bounded retries
        // so the handoff does not race it for the inlet ports. If it still
        // will not exit, report the wedge instead of silently proceeding.
        for _ in 0..3 {
            if self.inner.lock().unwrap().stopping.is_none() {
                break;
            }
            self.stop_child().await;
        }
        if self.inner.lock().unwrap().stopping.is_some() {
            self.set_status(
                "error",
                "sing-box did not exit; inlet ports may still be held",
            );
        }
    }

    /// Kill the child AND wait for it to exit: `start_kill` alone only requests
    /// termination, and on Windows the inlet ports are not released until the
    /// process is really gone. A child that has not exited within the bounded
    /// wait is kept in `stopping` (never dropped/forgotten) so the next call
    /// retries the wait and reconcile refuses to spawn until it is gone.
    async fn stop_child(&self) {
        let child = {
            let mut inner = self.inner.lock().unwrap();
            inner.running_fingerprint.clear();
            inner.ready.clear();
            inner.child.take().or_else(|| inner.stopping.take())
        };
        // A reconcile timeout can also interrupt this shorter wait.
        struct PendingStop<'a>(&'a TunnelSupervisor, Option<Child>);
        impl Drop for PendingStop<'_> {
            fn drop(&mut self) {
                if let Some(child) = self.1.take() {
                    self.0.inner.lock().unwrap().stopping = Some(child);
                }
            }
        }
        let mut pending = PendingStop(self, child);
        if let Some(child) = pending.1.as_mut() {
            let _ = child.start_kill();
            if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(2), child.wait()).await {
                pending.1 = None;
            }
        }
    }

    async fn resolve_binary(
        &self,
        configured_path: &str,
        data_directory: &Path,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<PathBuf, String> {
        let path = if configured_path.is_empty() {
            default_binary_path(data_directory)
        } else {
            PathBuf::from(configured_path)
        };
        if path.is_file() {
            self.inner.lock().unwrap().download_failure = None;
            return Ok(path);
        }
        if !configured_path.is_empty() {
            return Err(format!("sing_box_path does not exist: {configured_path}"));
        }
        // Never sweep under a running download: its own temp files must stay.
        if !self.downloading() {
            remove_stale_downloads(data_directory).await;
        }
        // Serialize downloads: only one may run at a time (re-checked under
        // the lock because the sweep yielded). The terminal and handoff
        // latches are re-checked here too, because this is the last point
        // where a download (a write into the data directory) starts; the task
        // itself never spawns a child, so shutdown only has to stop it.
        {
            let mut inner = self.inner.lock().unwrap();
            if inner.download_running() {
                // Returning from idle or a configured path reuses the transfer.
                // Restore progress only while its result is still pending.
                if !inner.download_published {
                    inner.set_status("downloading", "");
                }
                return Err(DOWNLOAD_PENDING.into());
            }
            if inner.shutting_down || inner.handoff_paused {
                return Err("sing-box download deferred: gateway is stopping".into());
            }
            if let Some(failure) = &inner.download_failure
                && Instant::now() < failure.retry_at
            {
                return Err(failure.message.clone());
            }
            // The task reports its own outcome; claim the slot and the status
            // under the same lock so the task can never publish over a stale
            // "idle"/"error" label set after it started.
            inner.download_published = false;
            inner.set_status("downloading", "");
            let supervisor = self.clone();
            let directory = data_directory.to_path_buf();
            let destination = path.clone();
            let traffic = traffic.clone();
            inner.download = Some(tokio::spawn(async move {
                let result = download_binary(&supervisor, &directory, &destination, &traffic).await;
                {
                    let mut inner = supervisor.inner.lock().unwrap();
                    inner.download_published = true;
                    match result {
                        // The binary is installed; the next reconcile spawns it.
                        Ok(()) => {
                            inner.download_failure = None;
                            inner.set_status("downloading", "");
                        }
                        Err(message) => {
                            let delay = inner
                                .download_failure
                                .as_ref()
                                .map_or(FIRST_DOWNLOAD_RETRY, |failure| {
                                    (failure.delay * 2).min(MAX_DOWNLOAD_RETRY)
                                });
                            inner.set_status("error", &message);
                            inner.download_failure = Some(DownloadFailure {
                                retry_at: Instant::now() + delay,
                                delay,
                                message,
                            });
                        }
                    }
                }
                #[cfg(test)]
                supervisor.after_download_publish.wait().await;
            }));
        }
        Err(DOWNLOAD_PENDING.into())
    }

    /// Whether a detached sing-box archive download is still running.
    fn downloading(&self) -> bool {
        self.inner.lock().unwrap().download_running()
    }
}

impl SupervisorState {
    fn set_status(&mut self, state: &str, error: &str) {
        self.status.state = state.into();
        self.status.error = error.into();
    }

    /// "A download is running": the handle exists and its task has not
    /// finished. A finished handle stays until the next download replaces it.
    fn download_running(&self) -> bool {
        self.download
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }
}

/// Best-effort removal of interrupted sing-box transfer leftovers: partial
/// archives (`.download-*`) and extracted binaries (`.staged-*`) whose owner
/// was cancelled or aborted (e.g. an aborted download cannot always unlink
/// its still-open temp file on Windows). Files younger than
/// `STALE_DOWNLOAD_AFTER` are left alone, as are the config and the binary.
async fn remove_stale_downloads(data_directory: &Path) {
    let Ok(mut entries) = tokio::fs::read_dir(sing_box_directory(data_directory)).await else {
        return;
    };
    let now = std::time::SystemTime::now();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let is_temporary = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(".download-") || name.starts_with(".staged-"));
        // Creation covers a file written once and then left open: NTFS may
        // not publish its last-write time until the handle closes.
        if !is_temporary {
            continue;
        }
        // Without a readable timestamp the file is treated as stale.
        let touched = entry.metadata().await.ok().and_then(|metadata| {
            metadata
                .modified()
                .ok()
                .into_iter()
                .chain(metadata.created().ok())
                .max()
        });
        let is_fresh = touched.is_some_and(|touched| {
            now.duration_since(touched).unwrap_or_default() < STALE_DOWNLOAD_AFTER
        });
        if !is_fresh {
            let _ = tokio::fs::remove_file(entry.path()).await;
        }
    }
}

fn config_fingerprint(config: &Value) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(config.to_string().as_bytes()))
}

/// Build the sing-box config for a set of `(entry_id, outbound_spec, port)`
/// nodes. Each node gets one loopback SOCKS inlet and one outbound, bound
/// together by an explicit `route` rule — sing-box does NOT pair inbounds to
/// outbounds by index, and an empty `route.final` would send every inlet
/// through the FIRST outbound, so per-inlet rules are mandatory for the pool's
/// round-robin to actually switch nodes. `route.final` falls back to the first
/// node for any inlet without a matching rule.
fn build_config(nodes: &[(i64, Value, i64)]) -> Value {
    let mut inbounds = Vec::new();
    let mut outbounds = Vec::new();
    let mut rules = Vec::new();
    for (id, spec, port) in nodes {
        let tag = format!("node-{id}");
        let inbound_tag = format!("in-{tag}");
        let mut outbound = spec.clone();
        outbound["tag"] = json!(tag);
        inbounds.push(json!({
            "type": "socks",
            "tag": inbound_tag,
            "listen": "127.0.0.1",
            "listen_port": port,
        }));
        outbounds.push(outbound);
        rules.push(json!({
            "inbound": [inbound_tag],
            "action": "route",
            "outbound": tag,
        }));
    }
    let final_tag = nodes
        .first()
        .map(|(id, _, _)| format!("node-{id}"))
        .unwrap_or_default();
    json!({
        "log": {"level": "warn"},
        "inbounds": inbounds,
        "outbounds": outbounds,
        "route": {"rules": rules, "final": final_tag},
    })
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

/// Write the sing-box config atomically with owner-only permissions (0600 on
/// Unix): it carries decrypted node credentials while sing-box reads it at
/// startup. The temp file is CREATED owner-only — never world-readable even
/// for the write window. The file is removed again once the inlets are up.
async fn write_config(path: &Path, config: &Value) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| format!("sing-box directory: {e}"))?;
    }
    let text = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    let temporary = path.with_extension("json.tmp");
    // From here on the tmp may carry decrypted credentials: any early return
    // or cancellation must remove it (the guard's Drop is synchronous).
    let mut cleanup = RemoveOnDrop(temporary.clone());
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .await
        .map_err(|e| format!("sing-box config: {e}"))?;
    file.write_all(text.as_bytes())
        .await
        .map_err(|e| format!("sing-box config: {e}"))?;
    // Tokio may still have the final write in flight. Observe its result
    // before syncing the file and publishing it with an atomic rename.
    file.flush()
        .await
        .map_err(|e| format!("sing-box config flush: {e}"))?;
    file.sync_all()
        .await
        .map_err(|e| format!("sing-box config sync: {e}"))?;
    drop(file);
    // A queued blocking rename could publish after timeout cleanup.
    std::fs::rename(&temporary, path).map_err(|e| format!("sing-box config: {e}"))?;
    // The rename consumed the tmp; the final config is tracked by the
    // supervisor and removed once sing-box has parsed it (or on shutdown).
    cleanup.defuse();
    Ok(())
}

/// Best-effort removal of the plaintext config (and any interrupted temp
/// write). A leftover file would keep decrypted credentials on disk after the
/// nodes are disabled/removed; failures are logged, never fatal.
async fn remove_config(path: &Path) {
    let temporary = path.with_extension("json.tmp");
    for candidate in [path.to_path_buf(), temporary] {
        match tokio::fs::remove_file(&candidate).await {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("sing-box config cleanup: {error}"),
        }
    }
}

/// Cancellation-safe cleanup of a partially written file. Dropping the guard
/// (normal error return OR task cancellation mid-await) removes the file with
/// a synchronous best-effort unlink — no async cleanup can itself be
/// cancelled. `defuse()` keeps the file after a successful rename.
struct RemoveOnDrop(PathBuf);

impl RemoveOnDrop {
    fn defuse(&mut self) {
        self.0 = PathBuf::new();
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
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

/// Best-effort `sing-box version` probe for the status panel: the first
/// output line, capped. A failure leaves the version blank rather than
/// blocking the reconcile.
async fn binary_version(binary: &Path) -> String {
    let mut command = Command::new(binary);
    command.arg("version").kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: never flash a console window on Windows.
        command.creation_flags(0x0800_0000);
    }
    let Ok(output) =
        tokio::time::timeout(std::time::Duration::from_secs(2), command.output()).await
    else {
        return String::new();
    };
    let Ok(output) = output else {
        return String::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .next()
        .unwrap_or("")
        .trim()
        .chars()
        .take(120)
        .collect()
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
async fn download_binary(
    supervisor: &TunnelSupervisor,
    data_directory: &Path,
    destination: &Path,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<(), String> {
    let client = crate::self_update::github_client_for_tunnel()?;
    // Shorter metadata limits: a dead release API must not hold the download
    // slot for long. The archive transfer itself is bounded only by the
    // per-chunk idle limit and the size cap inside `download_archive`.
    let metadata = async {
        let request = client
            .get(supervisor.release_api.as_ref())
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", concat!("Sepia/", env!("CARGO_PKG_VERSION")));
        let response = tokio::time::timeout(supervisor.release_header_timeout, request.send())
            .await
            .map_err(|_| "sing-box release response headers timed out")?
            .map_err(|e| format!("sing-box release unreachable: {e}"))?;
        if !response.status().is_success() {
            return Err(format!("sing-box release HTTP {}", response.status()));
        }
        crate::self_update::capped_body_for_tunnel(response, MAX_API_BYTES, traffic).await
    };
    let bytes = tokio::time::timeout(supervisor.release_timeout, metadata)
        .await
        .map_err(|_| "sing-box release metadata timed out")??;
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
    let archive = RemoveOnDrop(directory.join(format!(".download-{}", uuid::Uuid::new_v4())));
    let digest =
        crate::self_update::download_archive_for_tunnel(&client, url, &archive.0, traffic).await?;
    if digest != expected {
        return Err(format!(
            "sing-box archive SHA256 mismatch: expected {expected}, got {digest}"
        ));
    }
    let prefix = format!("sing-box-{version}-{}", platform_suffix());
    install_binary(archive, destination, move |archive, staged| {
        extract_binary(archive, staged, &prefix, zip)
    })
    .await
}

/// A blocking extractor can outlive the reconcile deadline. It owns both
/// temporary files, but only the waiting reconcile may publish the result.
async fn install_binary(
    archive: RemoveOnDrop,
    destination: &Path,
    extract: impl FnOnce(&Path, &Path) -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let staged =
        RemoveOnDrop(destination.with_file_name(format!(".staged-{}", uuid::Uuid::new_v4())));
    let mut staged = tokio::task::spawn_blocking(move || {
        extract(&archive.0, &staged.0)?;
        drop(archive);
        if !staged.0.is_file() {
            return Err("sing-box archive has no binary".to_string());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged.0, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("sing-box permissions: {e}"))?;
        }
        Ok(staged)
    })
    .await
    .map_err(|e| format!("sing-box extraction: {e}"))??;
    std::fs::rename(&staged.0, destination).map_err(|e| format!("sing-box install: {e}"))?;
    staged.defuse();
    Ok(())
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
/// startup; shutdown stops it COOPERATIVELY via the registered flags (never
/// aborts — cancellation mid-write_config would strand plaintext credentials).
pub fn spawn_sweep(
    supervisor: TunnelSupervisor,
    store: Store,
    keys: crate::KeyStore,
    proxies: crate::proxy::ProxyRuntime,
    data_directory: PathBuf,
    traffic: crate::traffic::TrafficMeter,
) {
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let mut inner = supervisor.inner.lock().unwrap();
        inner.sweep_stop = Some(stop.clone());
        inner.sweep_stopped = Some(stopped.clone());
    }
    tokio::spawn(async move {
        loop {
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
            supervisor
                .reconcile(&store, &keys, &proxies, &data_directory, &traffic)
                .await;
            // Sleep in short ticks so shutdown does not wait a full interval;
            // check the stop flag after every tick AND after reconcile returns.
            // A failed handoff wakes the sweep so the tunnel resumes promptly.
            for _ in 0..(RECONCILE_SECONDS * 10) {
                if stop.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
                    _ = supervisor.wake.notified() => break,
                }
            }
            if stop.load(std::sync::atomic::Ordering::SeqCst) {
                break;
            }
        }
        stopped.store(true, std::sync::atomic::Ordering::SeqCst);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reconcile_backs_off_failed_download_until_retry_or_local_install() {
        use axum::{Router, http::StatusCode, routing::get};
        let directory = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let supervisor = TunnelSupervisor {
            release_api: format!("http://{}/", listener.local_addr().unwrap()).into(),
            ..shared()
        };
        let router = Router::new().route("/", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let meter = crate::traffic::TrafficMeter::new();
        let resolve = || supervisor.resolve_binary("", directory.path(), &meter);
        let advance = |seconds| async move {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(seconds)).await;
            tokio::time::resume();
        };
        for delay in [30, 60, 120, 240, 300, 300] {
            assert_eq!(resolve().await.unwrap_err(), DOWNLOAD_PENDING);
            wait_for_download(&supervisor, Duration::from_secs(2)).await;
            let failure = supervisor.status().error;
            assert!(failure.contains("HTTP 503"));
            advance(delay - RECONCILE_SECONDS).await;
            assert_eq!(resolve().await.unwrap_err(), failure);
            assert_eq!(supervisor.status().state, "error");
            assert!(supervisor.inner.lock().unwrap().download.is_none());
            advance(RECONCILE_SECONDS).await;
        }
        assert_eq!(resolve().await.unwrap_err(), DOWNLOAD_PENDING);
        wait_for_download(&supervisor, Duration::from_secs(2)).await;
        let binary = default_binary_path(directory.path());
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"installed locally").unwrap();
        assert_eq!(resolve().await.unwrap(), binary);
        std::fs::rename(&binary, directory.path().join("moved-aside")).unwrap();
        assert_eq!(resolve().await.unwrap_err(), DOWNLOAD_PENDING);
        wait_for_download(&supervisor, Duration::from_secs(2)).await;
        server.abort();
    }

    #[tokio::test]
    async fn reenabled_tunnel_reports_the_download_still_in_progress() {
        check_download_reuse("proxy_pool_enabled", json!(false), "idle", json!(true)).await;
    }

    #[tokio::test]
    async fn clearing_missing_binary_path_restores_download_progress() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        check_download_reuse("sing_box_path", json!(missing), "error", json!("")).await;
    }

    #[tokio::test]
    async fn clearing_running_binary_path_restores_download_progress() {
        let Ok(configured) = std::env::var("SEPIA_TEST_SING_BOX") else {
            eprintln!("skipping running binary-path test: set SEPIA_TEST_SING_BOX");
            return;
        };
        check_download_reuse("sing_box_path", json!(configured), "running", json!("")).await;
    }

    async fn check_download_reuse(key: &str, changed: Value, expected: &str, original: Value) {
        use crate::job_test::{bounded, source};
        let (url, mut requests) = source().await;
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let supervisor = TunnelSupervisor {
            release_api: url.into(),
            ..shared()
        };
        start_snapshot(&store, &keys, &supervisor, &proxies).await;
        let meter = crate::traffic::TrafficMeter::new();
        let reconcile = || supervisor.reconcile(&store, &keys, &proxies, directory.path(), &meter);
        bounded(reconcile()).await;
        let response = bounded(requests.recv()).await.unwrap();
        for (value, state) in [(changed, expected), (original, "downloading")] {
            store.set_setting(key, &value).await.unwrap();
            bounded(reconcile()).await;
            assert!(supervisor.downloading());
            assert_eq!(supervisor.child_is_running(), state == "running");
            let status = supervisor.status();
            assert_eq!(status.state, state);
            if state == "error" {
                assert!(status.error.starts_with("sing_box_path does not exist:"));
            } else {
                assert!(status.error.is_empty());
            }
        }
        assert!(proxies.tunnel_ready().is_empty());

        // The same handle is still unfinished after publication. A refresh
        // in this window must not turn the reported failure back into progress.
        let (published, resume) = supervisor.after_download_publish.arm();
        response.send("{}").unwrap();
        bounded(published).await.unwrap();
        assert!(supervisor.downloading());
        assert_eq!(supervisor.status().error, "sing-box release has no version");
        bounded(reconcile()).await;
        assert_eq!(supervisor.status().state, "error");
        resume.send(()).unwrap();
        wait_for_download(&supervisor, Duration::from_secs(2)).await;
        assert!(requests.try_recv().is_err());
        assert_eq!(supervisor.status().error, "sing-box release has no version");
    }

    #[tokio::test]
    async fn stalled_release_body_allows_drain_handoff_and_retry() {
        check_stalled_release(true).await;
    }

    #[tokio::test]
    async fn stalled_release_headers_allow_drain_handoff_and_retry() {
        check_stalled_release(false).await;
    }

    async fn check_stalled_release(send_headers: bool) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::time::timeout;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(json!({"type": "direct"})),
        };
        store
            .add_tunnel_entry(pool.id, None, &node, &keys)
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let supervisor = TunnelSupervisor {
            release_api: format!("http://{}/latest", listener.local_addr().unwrap()).into(),
            release_header_timeout: Duration::from_millis(200),
            release_timeout: if send_headers {
                Duration::from_millis(200)
            } else {
                Duration::from_secs(1)
            },
            ..shared()
        };
        let proxies = crate::proxy::ProxyRuntime::shared();
        let meter = crate::traffic::TrafficMeter::new();
        let reconcile = || supervisor.reconcile(&store, &keys, &proxies, directory.path(), &meter);
        let limit = Duration::from_secs(2);

        let stall = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            if send_headers {
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 64\r\n\r\n{")
                    .await
                    .unwrap();
            }
            assert_eq!(supervisor.status().state, "downloading");
            // Keep the response open while maintenance waits for reconcile to exit.
            store
                .maintenance()
                .enter(limit)
                .await
                .expect("metadata download blocked maintenance");
            // The download is detached now: keep the connection open until it
            // has reported, or dropping the socket would turn the stall into
            // a connection error instead of the header/body timeout.
            timeout(limit, async {
                while supervisor.status().state == "downloading" {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("detached download did not report the stall");
        };
        timeout(limit * 2, async { tokio::join!(reconcile(), stall) })
            .await
            .unwrap();
        // Reconcile has left; the detached download reports the stall itself.
        wait_for_download(&supervisor, limit).await;
        assert_eq!(supervisor.status().state, "error");
        assert_eq!(
            supervisor.status().error,
            if send_headers {
                "sing-box release metadata timed out"
            } else {
                "sing-box release response headers timed out"
            }
        );
        assert!(!supervisor.downloading());

        timeout(limit, supervisor.pause_for_handoff())
            .await
            .unwrap();
        supervisor.resume_after_handoff(None).await;
        let retry = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
        };
        // A fast failure can be published while reconcile is still cleaning
        // up the previous inlets. Force that order instead of racing the OS.
        let (cleaning, resume) = supervisor.before_download_cleanup.arm();
        timeout(limit, async {
            tokio::join!(reconcile(), async {
                cleaning.await.unwrap();
                retry.await;
                wait_for_download(&supervisor, limit).await;
                assert!(supervisor.status().error.contains("HTTP 503"));
                resume.send(()).unwrap();
            });
        })
        .await
        .unwrap();
        let reported = supervisor.status().error;
        assert!(reported.contains("HTTP 503"), "retry result: {reported:?}");
    }

    /// Waits for the supervisor's detached download task to finish.
    async fn wait_for_download(supervisor: &TunnelSupervisor, limit: Duration) {
        let task = supervisor.inner.lock().unwrap().download.take();
        tokio::time::timeout(limit, task.unwrap())
            .await
            .expect("download task did not finish")
            .expect("download task panicked");
    }

    #[tokio::test]
    async fn stalled_archive_fails_by_idle_limit_and_removes_partial_file() {
        use axum::{Json, Router, body::Body, routing::get};
        use futures_util::StreamExt;
        let Some((asset, _)) = platform_asset("1.2.3") else {
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let metadata = json!({
            "tag_name": "v1.2.3",
            "assets": [{
                "name": asset,
                "browser_download_url": format!("{base}/archive"),
                "digest": format!("sha256:{}", "0".repeat(64))
            }]
        });
        let router = Router::new()
            .route("/", get(move || async move { Json(metadata) }))
            .route(
                "/archive",
                // One byte, then silence: the stream never idles between chunks
                // of a real transfer, so only the per-chunk idle limit can end it.
                get(|| async {
                    Body::from_stream(
                        futures_util::stream::once(async { Ok::<_, std::io::Error>(vec![1u8]) })
                            .chain(futures_util::stream::pending()),
                    )
                }),
            );
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let supervisor = TunnelSupervisor {
            release_api: base.into(),
            ..shared()
        };
        // The resolve returns at once: the transfer runs detached from the
        // reconcile budget, so a slow route is never restarted every 5 s.
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            supervisor.resolve_binary("", directory.path(), &crate::traffic::TrafficMeter::new()),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err(), DOWNLOAD_PENDING);
        assert_eq!(supervisor.status().state, "downloading");
        assert!(supervisor.downloading());
        wait_for_download(&supervisor, Duration::from_secs(10)).await;
        server.abort();
        assert!(!supervisor.downloading());
        let status = supervisor.status();
        assert_eq!(status.state, "error");
        assert!(
            status.error.contains("update download stalled"),
            "status: {:?}",
            status
        );
        assert_eq!(
            std::fs::read_dir(sing_box_directory(directory.path()))
                .unwrap()
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn cancelled_extraction_cleans_its_files_without_installing() {
        use crate::job_test::bounded;

        let directory = tempfile::tempdir().unwrap();
        let archive = RemoveOnDrop(directory.path().join(".download-test"));
        std::fs::write(&archive.0, b"archive").unwrap();
        let destination = directory.path().join("sing-box");
        let (started, extracting) = tokio::sync::oneshot::channel();
        let (finished, completed) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        let mut install = Box::pin(install_binary(
            archive,
            &destination,
            move |archive, staged| {
                std::fs::write(staged, b"partial").unwrap();
                started.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                assert!(archive.is_file());
                std::fs::write(staged, b"completed late").unwrap();
                finished.send(()).unwrap();
                Ok(())
            },
        ));
        assert!(futures_util::poll!(&mut install).is_pending());
        bounded(extracting).await.unwrap();
        // timeout_at drops the waiter while the blocking thread is still writing.
        drop(install);
        release.send(()).unwrap();
        bounded(completed).await.unwrap();
        bounded(async {
            while std::fs::read_dir(directory.path())
                .unwrap()
                .next()
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        assert!(!destination.exists());
    }

    #[tokio::test]
    async fn reused_entry_id_does_not_make_a_new_inlet_ready() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(json!({"type": "direct"})),
        };
        let keys = crate::KeyStore::testing();
        let entry = store
            .add_tunnel_entry(pool.id, None, &node, &keys)
            .await
            .unwrap();
        // Set the ports explicitly so this test does not depend on which
        // loopback ports happen to be available to the allocator.
        sqlx::query("UPDATE proxy_entries SET local_port = 19000 WHERE id = ?")
            .bind(entry.id)
            .execute(&store.pool)
            .await
            .unwrap();
        let proxies = crate::proxy::ProxyRuntime::shared();
        proxies.set_ready(HashSet::from([(entry.id, 19000)]));
        let direct = reqwest::Client::new();
        let selections = || async {
            let bound = proxies
                .select(&store, &keys, Some(pool.id), true, 5, direct.clone())
                .await;
            let default = proxies
                .select_default(&store, &keys, true, 5, true, direct.clone())
                .await;
            (bound.entry_id, default.entry_id)
        };
        assert_eq!(selections().await, (Some(entry.id), Some(entry.id)));

        // SQLite reuses the deleted row's id before the next probe.
        store.delete_proxy_entry(pool.id, entry.id).await.unwrap();
        let replacement = store
            .add_tunnel_entry(pool.id, None, &node, &keys)
            .await
            .unwrap();
        assert_eq!(replacement.id, entry.id);
        sqlx::query("UPDATE proxy_entries SET local_port = 19001 WHERE id = ?")
            .bind(replacement.id)
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(selections().await, (None, None));

        proxies.set_ready(HashSet::from([(replacement.id, 19001)]));
        assert_eq!(
            selections().await,
            (Some(replacement.id), Some(replacement.id))
        );
    }

    // A single small write is accepted by Tokio before the backing write
    // fails with ENOSPC. The directory still allows a successful rename.
    #[cfg(target_os = "linux")]
    fn config_with_failing_temp(directory: &Path) -> PathBuf {
        std::fs::create_dir_all(directory).unwrap();
        let path = directory.join("config.json");
        std::fs::write(&path, b"previous").unwrap();
        std::os::unix::fs::symlink("/dev/full", path.with_extension("json.tmp")).unwrap();
        path
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn final_write_failure_does_not_publish_the_temp_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = config_with_failing_temp(directory.path());
        let error = write_config(&path, &json!({}))
            .await
            .expect_err("published a failed write");
        assert!(error.starts_with("sing-box config"));
        assert!(!path.with_extension("json.tmp").exists());
        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"previous",
            "failed supervisor write must retain the previous config"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn final_write_failure_preserves_old_config_and_prevents_spawn() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(json!({"type": "direct"})),
        };
        store
            .add_tunnel_entry(pool.id, None, &node, &keys)
            .await
            .unwrap();
        // A harmless executable makes an accidental spawn succeed and leave
        // running_binary set even if the process has already exited.
        store
            .set_setting("sing_box_path", &json!("/bin/true"))
            .await
            .unwrap();
        let path = config_with_failing_temp(&sing_box_directory(directory.path()));
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;

        {
            let inner = supervisor.inner.lock().unwrap();
            assert!(
                inner.running_binary.is_empty(),
                "spawned after a failed write"
            );
            assert!(inner.child.is_none());
            assert!(inner.config_path.is_none());
        }
        assert_eq!(supervisor.status().state, "error");
        assert!(supervisor.status().error.starts_with("sing-box config"));
        assert!(!path.with_extension("json.tmp").exists());
        assert!(path.symlink_metadata().unwrap().is_file());
        assert_eq!(std::fs::read(path).unwrap(), b"previous");
    }

    /// The core routing contract: every inlet must carry an explicit route rule
    /// binding it to its OWN outbound. Without rules sing-box sends all inlets
    /// through the first outbound (route.final), so the pool's round-robin
    /// would only switch ports, never nodes.
    #[test]
    fn build_config_binds_each_inlet_to_its_own_outbound() {
        let nodes = vec![
            (
                7i64,
                json!({"type": "trojan", "server": "a.test", "server_port": 443, "password": "p1"}),
                19001i64,
            ),
            (
                9i64,
                json!({"type": "vmess", "server": "b.test", "server_port": 443, "uuid": "u2"}),
                19002i64,
            ),
        ];
        let config = build_config(&nodes);
        let inbounds = config["inbounds"].as_array().unwrap();
        let outbounds = config["outbounds"].as_array().unwrap();
        let rules = config["route"]["rules"].as_array().unwrap();
        assert_eq!(inbounds.len(), 2);
        assert_eq!(outbounds.len(), 2);
        assert_eq!(rules.len(), 2);
        // Inlet i listens on node i's port and is tagged in-node-{id}.
        assert_eq!(inbounds[0]["tag"], json!("in-node-7"));
        assert_eq!(inbounds[0]["listen_port"], json!(19001));
        assert_eq!(inbounds[1]["tag"], json!("in-node-9"));
        assert_eq!(inbounds[1]["listen_port"], json!(19002));
        // Outbound i keeps node i's spec and is tagged node-{id}.
        assert_eq!(outbounds[0]["tag"], json!("node-7"));
        assert_eq!(outbounds[0]["server"], json!("a.test"));
        assert_eq!(outbounds[1]["tag"], json!("node-9"));
        assert_eq!(outbounds[1]["server"], json!("b.test"));
        // Rule i binds inlet i to outbound i (NOT every inlet to the first).
        assert_eq!(rules[0]["inbound"], json!(["in-node-7"]));
        assert_eq!(rules[0]["action"], json!("route"));
        assert_eq!(rules[0]["outbound"], json!("node-7"));
        assert_eq!(rules[1]["inbound"], json!(["in-node-9"]));
        assert_eq!(rules[1]["outbound"], json!("node-9"));
        // final is a fallback only; it must not be the sole routing mechanism.
        assert_eq!(config["route"]["final"], json!("node-7"));
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// A minimal SOCKS5 server that answers CONNECT itself with a one-byte
    /// body identifying the exit ("A"/"B"), counting every CONNECT it serves.
    /// Used as a sing-box `socks` outbound target so the test can prove which
    /// node an inlet's traffic actually left through.
    async fn mock_socks_exit(label: &'static str) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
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
                    counter.fetch_add(1, Ordering::SeqCst);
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

    /// Real sing-box end-to-end: two inlets, two distinct SOCKS exits. Each
    /// inlet's request must leave through its OWN node — without per-inlet
    /// route rules sing-box sends everything through the first outbound and
    /// both requests would answer "A". Gated on SEPIA_TEST_SING_BOX pointing
    /// at a sing-box executable (>= 1.11 for rule actions); skipped otherwise.
    #[tokio::test]
    async fn real_sing_box_routes_each_inlet_to_its_own_outbound() {
        let Ok(configured) = std::env::var("SEPIA_TEST_SING_BOX") else {
            eprintln!(
                "skipping real sing-box routing test: set SEPIA_TEST_SING_BOX to a sing-box executable"
            );
            return;
        };
        let binary = PathBuf::from(configured);
        assert!(binary.is_file(), "SEPIA_TEST_SING_BOX is not a file");
        let (exit_a, hits_a) = mock_socks_exit("A").await;
        let (exit_b, hits_b) = mock_socks_exit("B").await;
        let inlet_a = free_port();
        let inlet_b = free_port();
        let nodes = vec![
            (
                1i64,
                json!({"type": "socks", "server": "127.0.0.1", "server_port": exit_a, "version": "5"}),
                inlet_a as i64,
            ),
            (
                2i64,
                json!({"type": "socks", "server": "127.0.0.1", "server_port": exit_b, "version": "5"}),
                inlet_b as i64,
            ),
        ];
        let config = build_config(&nodes);
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        write_config(&config_path, &config).await.unwrap();
        let _child = spawn(&binary, &config_path).unwrap();
        let mut up = false;
        for _ in 0..100 {
            if probe_port(inlet_a as i64).await && probe_port(inlet_b as i64).await {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(up, "sing-box inlets never came up");
        for (inlet, expected, hits) in [(inlet_a, "A", &hits_a), (inlet_b, "B", &hits_b)] {
            let client = reqwest::Client::builder()
                .proxy(reqwest::Proxy::all(format!("socks5h://127.0.0.1:{inlet}")).unwrap())
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap();
            let body = client
                .get("http://exit-test.invalid/")
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap();
            assert_eq!(
                body, expected,
                "inlet {inlet} exited through the wrong node"
            );
            assert!(hits.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        }
        assert_eq!(hits_a.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Production-path end-to-end: the supervisor reconciles real tunnel
    /// entries against a real sing-box, and the client comes from
    /// `ProxyRuntime::select` (i.e. `Store::candidates`' URL). The target host
    /// does not resolve on this machine, so a `socks5://` candidate URL would
    /// fail with a local DNS error — only `socks5h://` hands the hostname to
    /// the tunnel exit. Round-robin must also switch nodes, not just ports.
    #[tokio::test]
    async fn production_tunnel_selection_hands_the_hostname_to_the_exit() {
        let Ok(configured) = std::env::var("SEPIA_TEST_SING_BOX") else {
            eprintln!(
                "skipping production tunnel test: set SEPIA_TEST_SING_BOX to a sing-box executable"
            );
            return;
        };
        let (exit_a, hits_a) = mock_socks_exit("A").await;
        let (exit_b, hits_b) = mock_socks_exit("B").await;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        store
            .set_setting("sing_box_path", &json!(configured))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let subscription = store
            .create_proxy_subscription(pool.id, "https://example.invalid/feed", "auto", 3600, true)
            .await
            .unwrap();
        for (host, port) in [("a.example", exit_a), ("b.example", exit_b)] {
            let node = crate::proxy_feed::FeedNode {
                scheme: "ss".into(),
                host: host.into(),
                port: port as i64,
                username: String::new(),
                password: String::new(),
                tunnel: Some(json!({
                    "type": "socks",
                    "server": "127.0.0.1",
                    "server_port": port,
                    "version": "5",
                })),
            };
            store
                .add_tunnel_entry(pool.id, Some(subscription.id), &node, &keys)
                .await
                .unwrap();
        }
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        let mut up = false;
        for _ in 0..100 {
            if proxies.tunnel_ready().len() == 2 {
                up = true;
                break;
            }
            supervisor
                .reconcile(
                    &store,
                    &keys,
                    &proxies,
                    directory.path(),
                    &crate::traffic::TrafficMeter::new(),
                )
                .await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(up, "supervisor never brought both inlets up");
        // The plaintext config (decrypted node credentials) must be gone once
        // sing-box has parsed it and the inlets are live.
        let config_path = sing_box_directory(directory.path()).join("config.json");
        assert!(
            !config_path.exists(),
            "plaintext config must be removed once inlets are up"
        );
        assert!(!config_path.with_extension("json.tmp").exists());
        for expected in ["A", "B"] {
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
                "selection fell back to direct"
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
            assert_eq!(body, expected, "round-robin did not switch nodes");
        }
        assert_eq!(hits_a.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(hits_b.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Disabling the pool must drop the ready set immediately (no stale
        // candidates pointing at killed ports) and clean up any config file.
        store
            .set_setting("proxy_pool_enabled", &json!(false))
            .await
            .unwrap();
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        assert!(
            proxies.tunnel_ready().is_empty(),
            "disabled pool must clear the runtime ready set"
        );
        assert!(!config_path.exists());
    }

    /// Removing the last node must clear the runtime ready set at stop time:
    /// the old inlet is dead, and a stale set would keep selecting the killed
    /// port (failing every attempt) until some later successful probe. The
    /// plaintext config must also be gone once the child is stopped.
    #[tokio::test]
    async fn removed_last_node_clears_the_ready_set_immediately() {
        let Ok(configured) = std::env::var("SEPIA_TEST_SING_BOX") else {
            eprintln!(
                "skipping removed-node test: set SEPIA_TEST_SING_BOX to a sing-box executable"
            );
            return;
        };
        let (exit, _hits) = mock_socks_exit("A").await;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        store
            .set_setting("sing_box_path", &json!(configured))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: exit as i64,
            username: String::new(),
            password: String::new(),
            tunnel: Some(json!({
                "type": "socks",
                "server": "127.0.0.1",
                "server_port": exit,
                "version": "5",
            })),
        };
        store
            .add_tunnel_entry(pool.id, Some(0), &node, &keys)
            .await
            .unwrap();
        let entry = store.proxy_entries(pool.id).await.unwrap().remove(0);
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let mut up = false;
        for _ in 0..100 {
            supervisor
                .reconcile(
                    &store,
                    &keys,
                    &proxies,
                    directory.path(),
                    &crate::traffic::TrafficMeter::new(),
                )
                .await;
            if proxies.tunnel_ready().len() == 1 {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(up, "inlet never came up");
        // Remove the last node: the next reconcile has no desired nodes, kills
        // the child and must clear the ready set at stop time. A stale set
        // would keep selecting the killed port until some later successful
        // probe; the plaintext config must also be gone.
        store.delete_proxy_entry(pool.id, entry.id).await.unwrap();
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        assert!(
            proxies.tunnel_ready().is_empty(),
            "removing the last node must clear the ready set so selection falls back to direct"
        );
        assert_eq!(supervisor.status().state, "idle");
        let config_path = sing_box_directory(directory.path()).join("config.json");
        assert!(
            !config_path.exists(),
            "stop must not leave plaintext config"
        );
    }

    /// Changing `sing_box_path` must restart the child with the new binary,
    /// not just relabel the status panel while the old process keeps running.
    #[tokio::test]
    async fn changing_the_binary_path_restarts_the_child() {
        let Ok(configured) = std::env::var("SEPIA_TEST_SING_BOX") else {
            eprintln!("skipping binary-path test: set SEPIA_TEST_SING_BOX");
            return;
        };
        let (exit, _hits) = mock_socks_exit("A").await;
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        store
            .set_setting("sing_box_path", &json!(configured))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: exit as i64,
            username: String::new(),
            password: String::new(),
            tunnel: Some(json!({
                "type": "socks",
                "server": "127.0.0.1",
                "server_port": exit,
                "version": "5",
            })),
        };
        store
            .add_tunnel_entry(pool.id, Some(0), &node, &keys)
            .await
            .unwrap();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let mut up = false;
        for _ in 0..100 {
            supervisor
                .reconcile(
                    &store,
                    &keys,
                    &proxies,
                    directory.path(),
                    &crate::traffic::TrafficMeter::new(),
                )
                .await;
            if proxies.tunnel_ready().len() == 1 {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(up, "inlet never came up");
        let original_pid = supervisor
            .inner
            .lock()
            .unwrap()
            .child
            .as_ref()
            .and_then(|child| child.id())
            .expect("child running");
        // A second copy of the binary at a different path: the config is
        // unchanged, so only the binary-path change may trigger the restart.
        let alternate = directory.path().join("sing-box-copy.exe");
        std::fs::copy(&configured, &alternate).unwrap();
        store
            .set_setting("sing_box_path", &json!(alternate.display().to_string()))
            .await
            .unwrap();
        let mut restarted = false;
        for _ in 0..100 {
            supervisor
                .reconcile(
                    &store,
                    &keys,
                    &proxies,
                    directory.path(),
                    &crate::traffic::TrafficMeter::new(),
                )
                .await;
            let pid = supervisor
                .inner
                .lock()
                .unwrap()
                .child
                .as_ref()
                .and_then(|child| child.id());
            if pid.is_some_and(|pid| pid != original_pid) && proxies.tunnel_ready().len() == 1 {
                restarted = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(
            restarted,
            "changing sing_box_path must spawn a new child, not keep the old one"
        );
        assert_eq!(
            supervisor.status().binary_path,
            alternate.display().to_string()
        );
        supervisor.shutdown().await;
    }

    /// L1: when the configured binary path stops resolving (deleted/renamed),
    /// reconcile must STOP the running child and clear the ready set — not let
    /// the old process keep serving decrypted credentials until some later
    /// successful resolve. No real sing-box needed: a fake binary file satisfies
    /// resolve_binary's is_file check, and the child is whatever spawn produced.
    #[tokio::test]
    async fn binary_resolve_failure_stops_the_child_and_clears_ready() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        // A fake "binary" that exists (is_file passes) but is not executable;
        // spawn fails, so no child runs — we drive the resolve-failure path by
        // pointing sing_box_path at a file that we then delete.
        let fake = directory.path().join("fake-sing-box.exe");
        std::fs::write(&fake, b"not a real binary").unwrap();
        store
            .set_setting("sing_box_path", &json!(fake.display().to_string()))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(
                json!({"type":"shadowsocks","server":"a.example","server_port":8388,"method":"aes-256-gcm","password":"pw"}),
            ),
        };
        store
            .add_tunnel_entry(pool.id, Some(0), &node, &keys)
            .await
            .unwrap();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        // Seed a ready set as if a child were serving, then make the binary
        // path unresolvable: the next reconcile must clear ready + stop.
        let entry = store.proxy_entries(pool.id).await.unwrap().remove(0);
        proxies.set_ready(HashSet::from([(entry.id, entry.local_port.unwrap())]));
        std::fs::remove_file(&fake).unwrap();
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        assert!(
            proxies.tunnel_ready().is_empty(),
            "a binary resolve failure must clear the ready set (direct fallback)"
        );
        assert_eq!(supervisor.status().state, "error");
        assert!(
            supervisor.status().error.contains("does not exist"),
            "status: {:?}",
            supervisor.status()
        );
        let config_path = sing_box_directory(directory.path()).join("config.json");
        assert!(!config_path.exists(), "resolve failure must remove config");
        supervisor.shutdown().await;
    }

    /// A shutdown racing an in-flight reconcile must win BEFORE the child is
    /// installed: the terminal latch is re-checked inside the spawn lock, so
    /// no sing-box can be spawned after shutdown() (self-update exec/exit runs
    /// no destructors — a post-shutdown child would orphan the inlet ports).
    #[tokio::test]
    async fn shutdown_latch_prevents_a_racing_reconcile_from_spawning() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel-latch.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        // A fake binary that exists (resolve passes) but is not executable; the
        // latch must stop the spawn regardless of whether spawn would succeed.
        let fake = directory.path().join("fake-sing-box.exe");
        std::fs::write(&fake, b"not a real binary").unwrap();
        store
            .set_setting("sing_box_path", &json!(fake.display().to_string()))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(
                json!({"type":"shadowsocks","server":"a.example","server_port":8388,"method":"aes-256-gcm","password":"pw"}),
            ),
        };
        store
            .add_tunnel_entry(pool.id, Some(0), &node, &keys)
            .await
            .unwrap();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        // Terminal shutdown FIRST, then drive a reconcile that would otherwise
        // spawn: the entry latch returns immediately, no child, no config.
        supervisor.shutdown().await;
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        assert!(
            supervisor.inner.lock().unwrap().child.is_none(),
            "no child may be installed after shutdown"
        );
        assert!(
            supervisor.inner.lock().unwrap().stopping.is_none(),
            "shutdown must not leave a stopping child behind"
        );
        let config_path = sing_box_directory(directory.path()).join("config.json");
        assert!(
            !config_path.exists(),
            "no config may be written after shutdown"
        );
        // A second reconcile is equally inert (terminal state is irreversible).
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        assert!(supervisor.inner.lock().unwrap().child.is_none());
    }

    fn spawn_sleeper() -> Child {
        #[cfg(windows)]
        let mut command = Command::new("ping");
        #[cfg(windows)]
        command
            .args(["-n", "60", "127.0.0.1"])
            .creation_flags(0x0800_0000);
        #[cfg(not(windows))]
        let mut command = Command::new("sleep");
        #[cfg(not(windows))]
        command.arg("60");
        command
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("the tunnel supervisor test needs a live child")
    }

    /// The N2 guard: a child parked in `stopping` (a kill whose exit was not
    /// confirmed) must never be spawned over. stop_child takes `child` before
    /// `stopping`, so parking a live child in EACH slot reproduces the
    /// timed-out-kill state deterministically: the entry guard reaps `child`
    /// and finds `stopping` still occupied, then refuses to write/spawn.
    #[tokio::test]
    async fn reconcile_refuses_to_spawn_over_a_still_stopping_child() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel-stopping.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        let fake = directory.path().join("fake-sing-box.exe");
        std::fs::write(&fake, b"not a real binary").unwrap();
        store
            .set_setting("sing_box_path", &json!(fake.display().to_string()))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(
                json!({"type":"shadowsocks","server":"a.example","server_port":8388,"method":"aes-256-gcm","password":"pw"}),
            ),
        };
        store
            .add_tunnel_entry(pool.id, Some(0), &node, &keys)
            .await
            .unwrap();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let entry = store.proxy_entries(pool.id).await.unwrap().remove(0);
        proxies.set_ready(HashSet::from([(entry.id, entry.local_port.unwrap())]));
        // Two live children: one parked in `stopping` (as if a previous kill
        // timed out) and one in `child`. The entry guard's stop_child takes
        // `child` FIRST (child.take().or_else(stopping.take())), kills and reaps
        // it quickly, and leaves the `stopping` child parked — exactly the
        // timed-out-kill state. The guard must then refuse to spawn, report the
        // wedge, clear the ready set and write no config.
        let stopping_child = spawn_sleeper();
        let running_child = spawn_sleeper();
        {
            let mut inner = supervisor.inner.lock().unwrap();
            inner.stopping = Some(stopping_child);
            inner.child = Some(running_child);
        }
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
        {
            let inner = supervisor.inner.lock().unwrap();
            assert!(
                inner.child.is_none(),
                "no replacement may be spawned while the old child is still stopping"
            );
            assert!(
                inner.stopping.is_some(),
                "the wedged child must be retained, not dropped"
            );
        }
        assert_eq!(supervisor.status().state, "error");
        assert!(
            supervisor.status().error.contains("still stopping"),
            "status: {:?}",
            supervisor.status()
        );
        assert!(
            proxies.tunnel_ready().is_empty(),
            "the dead inlets must fall back to direct immediately"
        );
        let config_path = sing_box_directory(directory.path()).join("config.json");
        assert!(
            !config_path.exists(),
            "no config may be written over a still-stopping child"
        );
        supervisor.shutdown().await;
    }

    /// The cooperative stop can land between write_config and spawn: shutdown
    /// must remove the tracked plaintext config (and any interrupted tmp),
    /// not leave decrypted credentials beside the database through the handoff.
    #[tokio::test]
    async fn shutdown_removes_an_unconsumed_written_config() {
        let directory = tempfile::tempdir().unwrap();
        let supervisor = shared();
        let config_path = sing_box_directory(directory.path()).join("config.json");
        let config = build_config(&[(
            7i64,
            json!({"type": "trojan", "server": "a.test", "server_port": 443, "password": "secret"}),
            19001i64,
        )]);
        write_config(&config_path, &config).await.unwrap();
        // Simulate an interrupted tmp from a previous cancelled write.
        tokio::fs::write(config_path.with_extension("json.tmp"), b"partial")
            .await
            .unwrap();
        supervisor.inner.lock().unwrap().config_path = Some(config_path.clone());
        supervisor.shutdown().await;
        assert!(
            !config_path.exists(),
            "shutdown must remove the unconsumed plaintext config"
        );
        assert!(
            !config_path.with_extension("json.tmp").exists(),
            "shutdown must remove an interrupted temp write"
        );
        assert!(supervisor.inner.lock().unwrap().config_path.is_none());
    }

    /// Cancellation mid-write_config must not strand the credential-bearing
    /// tmp: the RemoveOnDrop guard unlinks it synchronously when the future is
    /// dropped, which no async cleanup could guarantee (it would itself be
    /// cancelled). Driven deterministically with a manually polled future:
    /// poll until the tmp exists (the write is in flight inside the blocking
    /// pool), then DROP the future — exactly what task cancellation does.
    #[tokio::test]
    async fn cancelled_write_config_leaves_no_temp_file() {
        let directory = tempfile::tempdir().unwrap();
        let config_path = directory.path().join("config.json");
        let temporary = config_path.with_extension("json.tmp");
        // ~8 MiB payload: write_all spans many blocking-pool round-trips, so
        // the future is still Pending (mid-write) when the tmp first appears.
        let big =
            json!({"outbounds": [{"type": "trojan", "password": "x".repeat(8 * 1024 * 1024)}]});
        let mut future = Box::pin(write_config(&config_path, &big));
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let mut started = false;
        for _ in 0..2000 {
            match future.as_mut().poll(&mut context) {
                std::task::Poll::Ready(result) => {
                    panic!("write finished before cancellation could land: {result:?}");
                }
                std::task::Poll::Pending => {}
            }
            if temporary.exists() {
                started = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        assert!(started, "write never started");
        // Cancel: dropping the pinned future runs the guard's synchronous Drop.
        drop(future);
        assert!(
            !temporary.exists(),
            "cancellation must unlink the credential-bearing tmp"
        );
        assert!(
            !config_path.exists(),
            "a cancelled write must not leave a final config either"
        );
    }

    /// spawn_sweep registers cooperative stop flags; shutdown waits for the
    /// sweep to confirm exit (never aborts it) and the terminal latch holds.
    #[tokio::test]
    async fn shutdown_stops_the_sweep_cooperatively() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("tunnel-sweep.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        spawn_sweep(
            supervisor.clone(),
            store.clone(),
            keys.clone(),
            proxies.clone(),
            directory.path().to_path_buf(),
            crate::traffic::TrafficMeter::new(),
        );
        // Let the sweep run at least one reconcile (idle: no pools).
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        supervisor.shutdown().await;
        let stopped = supervisor
            .inner
            .lock()
            .unwrap()
            .sweep_stopped
            .clone()
            .unwrap();
        assert!(
            stopped.load(std::sync::atomic::Ordering::SeqCst),
            "shutdown must wait for the sweep to confirm exit"
        );
        assert!(supervisor.inner.lock().unwrap().shutting_down);
    }

    async fn start_snapshot(
        store: &Store,
        keys: &crate::KeyStore,
        supervisor: &TunnelSupervisor,
        proxies: &crate::proxy::ProxyRuntime,
    ) -> (crate::proxy::ProxyEntry, u32) {
        store
            .set_setting("proxy_pool_enabled", &json!(true))
            .await
            .unwrap();
        let pool = store.create_proxy_pool("airport", 3, 60).await.unwrap();
        let node = crate::proxy_feed::FeedNode {
            scheme: "ss".into(),
            host: "a.example".into(),
            port: 8388,
            username: String::new(),
            password: String::new(),
            tunnel: Some(json!({"type": "direct"})),
        };
        let entry = store
            .add_tunnel_entry(pool.id, None, &node, keys)
            .await
            .unwrap();
        // Use a live child to distinguish keeping the same process from
        // merely keeping a stale ready set.
        let child = spawn_sleeper();
        let pid = child.id().unwrap();
        let ready = HashSet::from([(entry.id, entry.local_port.unwrap())]);
        {
            let mut inner = supervisor.inner.lock().unwrap();
            inner.child = Some(child);
            inner.ready = ready.clone();
            inner.status.state = "running".into();
            inner.status.entries = 1;
        }
        proxies.set_ready(ready);
        (entry, pid)
    }

    #[tokio::test]
    async fn reconcile_deadline_covers_inlet_probes_and_releases_maintenance() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let (entry, _) = start_snapshot(&store, &keys, &supervisor, &proxies).await;
        // Match the live child's config so this pass goes straight to probing.
        let binary = default_binary_path(directory.path());
        std::fs::create_dir_all(binary.parent().unwrap()).unwrap();
        std::fs::write(&binary, b"cached").unwrap();
        let config = build_config(&[(
            entry.id,
            entry.tunnel_spec(&keys).unwrap().unwrap(),
            entry.local_port.unwrap(),
        )]);
        {
            let mut inner = supervisor.inner.lock().unwrap();
            inner.running_binary = binary.display().to_string();
            inner.version_path = binary.display().to_string();
            inner.running_fingerprint = config_fingerprint(&config);
        }

        let (probing, _resume) = supervisor.before_probe.arm();
        let meter = crate::traffic::TrafficMeter::new();
        let reconcile = supervisor.reconcile(&store, &keys, &proxies, directory.path(), &meter);
        tokio::pin!(reconcile);
        tokio::select! {
            () = &mut reconcile => panic!("reconcile did not reach the inlet"),
            arrived = crate::job_test::bounded(probing) => arrived.unwrap(),
        }
        tokio::time::pause();
        tokio::time::advance(RECONCILE_TIMEOUT + Duration::from_millis(10)).await;
        tokio::time::resume();
        crate::job_test::bounded(reconcile).await;
        assert_eq!(supervisor.status().error, "sing-box reconcile timed out");
        assert!(proxies.tunnel_ready().is_empty());
        assert!(supervisor.inner.lock().unwrap().child.is_none());
        assert!(supervisor.reconcile_lock.try_lock().is_ok());
        let _freeze = store
            .maintenance()
            .enter(Duration::from_secs(1))
            .await
            .unwrap();
    }

    async fn check_snapshot_change(change: &str, expected_error: Option<&str>) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let (_, pid) = start_snapshot(&store, &keys, &supervisor, &proxies).await;
        let ready = proxies.tunnel_ready();
        assert_eq!(ready.len(), 1);

        sqlx::raw_sql(change).execute(&store.pool).await.unwrap();
        supervisor
            .reconcile(
                &store,
                &keys,
                &proxies,
                directory.path(),
                &crate::traffic::TrafficMeter::new(),
            )
            .await;

        let status = supervisor.status();
        if let Some(context) = expected_error {
            assert_eq!(status.state, "error");
            assert!(status.error.starts_with(context));
            assert_eq!(status.entries, 1);
            assert_eq!(proxies.tunnel_ready(), ready);
            let mut inner = supervisor.inner.lock().unwrap();
            assert_eq!(inner.ready, ready);
            let child = inner.child.as_mut().unwrap();
            assert_eq!(child.id(), Some(pid));
            assert!(child.try_wait().unwrap().is_none());
        } else {
            assert_eq!(status.state, "idle");
            assert_eq!(status.entries, 0);
            assert!(status.error.is_empty());
            assert!(proxies.tunnel_ready().is_empty());
            let inner = supervisor.inner.lock().unwrap();
            assert!(inner.ready.is_empty());
            assert!(inner.child.is_none() && inner.stopping.is_none());
        }
        supervisor.shutdown().await;
    }

    async fn check_exit_during_read_error(table: &str, context: &str) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("tunnel.db"))
            .await
            .unwrap();
        let keys = crate::KeyStore::testing();
        let supervisor = shared();
        let proxies = crate::proxy::ProxyRuntime::shared();
        let (entry, pid) = start_snapshot(&store, &keys, &supervisor, &proxies).await;
        let ready = proxies.tunnel_ready();
        let config = sing_box_directory(directory.path()).join("config.json");
        write_config(&config, &json!({})).await.unwrap();
        {
            let mut inner = supervisor.inner.lock().unwrap();
            inner.running_fingerprint = "original".into();
            inner.config_path = Some(config.clone());
        }
        let select = || async {
            let direct = reqwest::Client::new();
            let bound = proxies
                .select(&store, &keys, Some(entry.pool_id), true, 10, direct.clone())
                .await;
            let default = proxies
                .select_default(&store, &keys, true, 10, false, direct)
                .await;
            (bound.entry_id, default.entry_id)
        };
        assert_eq!(select().await, (Some(entry.id), Some(entry.id)));
        sqlx::query(&format!("ALTER TABLE {table} RENAME TO unavailable"))
            .execute(&store.pool)
            .await
            .unwrap();
        let meter = crate::traffic::TrafficMeter::new();
        let reconcile = || supervisor.reconcile(&store, &keys, &proxies, directory.path(), &meter);
        reconcile().await;
        let status = supervisor.status();
        assert_eq!(status.state, "error");
        assert!(status.error.contains(context));
        assert_eq!(status.entries, 1);
        assert_eq!(proxies.tunnel_ready(), ready);
        {
            let mut inner = supervisor.inner.lock().unwrap();
            assert_eq!(inner.ready, ready);
            assert_eq!(inner.running_fingerprint, "original");
            assert_eq!(inner.config_path.as_ref(), Some(&config));
            assert!(config.exists());
            let child = inner.child.as_mut().unwrap();
            assert_eq!(child.id(), Some(pid));
            assert!(child.try_wait().unwrap().is_none());
            // Request termination, leaving the wait to reconcile.
            child.start_kill().unwrap();
        }
        for _ in 0..100 {
            reconcile().await;
            if supervisor.inner.lock().unwrap().child.is_none() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        sqlx::query(&format!("ALTER TABLE unavailable RENAME TO {table}"))
            .execute(&store.pool)
            .await
            .unwrap();
        // No successful reconcile between restoring the table and selecting.
        assert_eq!(select().await, (None, None));
        assert_eq!(supervisor.status().state, "error");
        assert_eq!(supervisor.status().error, status.error);
        assert!(proxies.tunnel_ready().is_empty());
        let inner = supervisor.inner.lock().unwrap();
        assert!(inner.child.is_none() && inner.stopping.is_none());
        assert!(inner.ready.is_empty());
        assert!(inner.running_fingerprint.is_empty());
        assert!(inner.config_path.is_none() && !config.exists());
    }

    #[tokio::test]
    async fn snapshot_settings_error_reaps_exited_child() {
        check_exit_during_read_error("workspace_settings", "read tunnel settings").await;
    }

    #[tokio::test]
    async fn snapshot_pool_error_reaps_exited_child() {
        check_exit_during_read_error("proxy_pools", "read proxy pools").await;
    }

    #[tokio::test]
    async fn snapshot_entries_error_reaps_exited_child() {
        check_exit_during_read_error("proxy_entries", "proxy_entries").await;
    }

    #[tokio::test]
    async fn snapshot_invalid_setting_preserves_child() {
        check_snapshot_change(
            "UPDATE workspace_settings SET value = '{' WHERE key = 'proxy_pool_enabled'",
            Some("read tunnel settings"),
        )
        .await;
    }

    #[tokio::test]
    async fn snapshot_pool_read_failure_preserves_child() {
        // Leave the entries query intact so only the pool list fails.
        check_snapshot_change(
            "ALTER TABLE proxy_pools RENAME TO unavailable_pools",
            Some("read proxy pools"),
        )
        .await;
    }

    #[tokio::test]
    async fn snapshot_disabled_switch_stops_child() {
        check_snapshot_change(
            "UPDATE workspace_settings SET value = 'false' WHERE key = 'proxy_pool_enabled'",
            None,
        )
        .await;
    }

    #[tokio::test]
    async fn snapshot_disabled_switch_stops_child_even_when_pools_unavailable() {
        check_snapshot_change(
            "UPDATE workspace_settings SET value = 'false' WHERE key = 'proxy_pool_enabled';
             ALTER TABLE proxy_pools RENAME TO unavailable_pools",
            None,
        )
        .await;
    }

    #[tokio::test]
    async fn snapshot_empty_pools_stop_child() {
        check_snapshot_change("DELETE FROM proxy_pools", None).await;
    }
}
