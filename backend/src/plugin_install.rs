//! The console's plugin installation as a background job. `POST
//! /plugins/install` reads and unpacks the package — a malformed package is
//! still refused at once — and answers `202` with the job; validating the
//! module, the `plugin.migrate` hook of a replacement, storing the
//! record and reloading the runtime run off the request.
//!
//! There is no cancellation: a WASM migration cannot be interrupted safely,
//! and a half-stored plugin is worse than a finished one. A failed migration
//! stores nothing — the record is inserted only after the migration
//! succeeded, so the previously installed version stays active.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::{plugin::Package, server::AppState, store::PluginRecord};

/// The installed package the console showed alongside the candidate.
pub enum InstalledReview {
    Unreviewed,
    Absent,
    Present { sha256: String, enabled: bool },
}

impl InstalledReview {
    fn matches(&self, existing: Option<&PluginRecord>) -> bool {
        match self {
            Self::Unreviewed => existing.is_none_or(|record| record.status != "uninstalling"),
            Self::Absent => existing.is_none(),
            Self::Present { sha256, enabled } => existing.is_some_and(|record| {
                record.sha256 == *sha256
                    && record.enabled == *enabled
                    && record.status != "uninstalling"
            }),
        }
    }
}

/// Why a plugin mutation was refused before it started.
#[derive(Debug)]
pub enum InstallRefusal {
    /// Another mutation of this plugin is running in this process.
    Busy,
    /// The installed package or its enabled state changed after review.
    ReviewChanged,
    /// An invalid plugin ID or a package that would downgrade the plugin.
    Rejected(String),
    /// The installed plugin could not be read.
    Unavailable(String),
}

/// The plugin installation job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct PluginInstallSnapshot {
    pub started_at: String,
    pub plugin_id: String,
    pub version: String,
    /// The version the package replaces; `null` for a fresh install.
    pub from_version: Option<String>,
    /// `validating`, `migrating`, `storing`, `reloading`, `done` or `failed`.
    pub phase: &'static str,
    /// Whether the package and migration have committed, independent of reload.
    pub stored: bool,
    /// Why the job failed (including failures after commit).
    pub error: Option<String>,
}

#[derive(Default)]
struct Progress {
    phase: &'static str,
    stored: bool,
    outcome: Option<Result<(), String>>,
}

pub struct PluginInstallJob {
    plugin_id: String,
    version: String,
    from_version: Option<String>,
    started_at: String,
    progress: Mutex<Progress>,
}

impl PluginInstallJob {
    pub fn snapshot(&self) -> PluginInstallSnapshot {
        let progress = self.progress.lock().unwrap();
        PluginInstallSnapshot {
            started_at: self.started_at.clone(),
            plugin_id: self.plugin_id.clone(),
            version: self.version.clone(),
            from_version: self.from_version.clone(),
            phase: progress.phase,
            stored: progress.stored,
            error: progress
                .outcome
                .as_ref()
                .and_then(|outcome| outcome.clone().err()),
        }
    }

    fn set_phase(&self, phase: &'static str) {
        self.progress.lock().unwrap().phase = phase;
    }

    fn committed(&self) {
        let mut progress = self.progress.lock().unwrap();
        progress.stored = true;
        progress.phase = "reloading";
    }

    fn end(&self, phase: &'static str, outcome: Result<(), String>) {
        let mut progress = self.progress.lock().unwrap();
        progress.phase = phase;
        progress.outcome = Some(outcome);
    }
}

/// The plugin installations of this process: the one started last overall,
/// the one started last per plugin, and the plugins with one running now.
/// Progress lives here only — the stored record is the outcome.
#[derive(Clone, Default)]
pub struct PluginInstallJobs {
    latest: Arc<Mutex<Option<Arc<PluginInstallJob>>>>,
    by_plugin: Arc<Mutex<HashMap<String, Arc<PluginInstallJob>>>>,
    running: Arc<Mutex<HashSet<String>>>,
}

impl PluginInstallJobs {
    fn set(&self, job: Arc<PluginInstallJob>) {
        *self.latest.lock().unwrap() = Some(job.clone());
        self.by_plugin
            .lock()
            .unwrap()
            .insert(job.plugin_id.clone(), job);
    }

    /// The installation started last in this process, if any.
    pub fn get(&self) -> Option<Arc<PluginInstallJob>> {
        self.latest.lock().unwrap().clone()
    }

    /// The installation started last for this plugin in this process, if any.
    pub fn get_for(&self, plugin_id: &str) -> Option<Arc<PluginInstallJob>> {
        self.by_plugin.lock().unwrap().get(plugin_id).cloned()
    }

    /// All admin mutations of a plugin share this non-blocking slot. No
    /// synchronous lock is held across an await or while running guest code.
    pub(crate) fn claim(&self, plugin_id: &str) -> Result<PluginMutation, InstallRefusal> {
        // MySQL can ignore trailing spaces in the primary key; the slot does not.
        // Reject non-manifest IDs rather than redirecting them to another record.
        crate::plugin::validate_id(plugin_id).map_err(InstallRefusal::Rejected)?;
        if !self.running.lock().unwrap().insert(plugin_id.to_owned()) {
            return Err(InstallRefusal::Busy);
        }
        Ok(PluginMutation {
            running: self.running.clone(),
            id: plugin_id.to_owned(),
        })
    }
}

/// Cancellation before the handoff, rejected reviews and failed reloads
/// must all release the slot without losing the last install snapshot.
pub(crate) struct PluginMutation {
    running: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for PluginMutation {
    fn drop(&mut self) {
        self.running.lock().unwrap().remove(&self.id);
    }
}

/// The record an install stores: an upgrade keeps the installed plugin's
/// config and enabled state; a fresh install starts disabled. The one
/// refusal is a downgrade. The second flag reports a widened trust boundary
/// (new permissions or http origins), which the caller turns into a
/// disable-after-store so re-enabling is the review (#433).
fn install_record(
    existing: Option<PluginRecord>,
    parsed: &Package,
) -> Result<(PluginRecord, bool, bool), String> {
    let mut ui_bundle = serde_json::Map::new();
    for (path, bytes) in &parsed.ui {
        use base64::Engine;
        ui_bundle.insert(
            path.clone(),
            serde_json::json!(base64::engine::general_purpose::STANDARD.encode(bytes)),
        );
    }
    let now = chrono::Utc::now().to_rfc3339();
    let Some(mut record) = existing else {
        return Ok((
            PluginRecord {
                id: parsed.manifest.id.clone(),
                name: parsed.manifest.name.clone(),
                version: parsed.manifest.version.clone(),
                enabled: false,
                status: "disabled".into(),
                manifest: parsed.manifest.clone(),
                config: serde_json::json!({}),
                wasm: parsed.wasm.clone(),
                ui_bundle: serde_json::Value::Object(ui_bundle),
                sha256: parsed.sha256.clone(),
                installed_at: now.clone(),
                updated_at: now,
            },
            false,
            false,
        ));
    };
    let old = semver::Version::parse(&record.version).ok();
    let new = semver::Version::parse(&parsed.manifest.version).ok();
    if let (Some(old), Some(new)) = (old, new)
        && new < old
    {
        return Err("downgrade not allowed".into());
    }
    // A new package may never widen the trust boundary silently: any
    // permission or http origin the installed manifest did not declare
    // forces the upgrade back to disabled until an administrator re-enables
    // it (#433). Removals and reordering keep the installed enabled state.
    let widened = parsed
        .manifest
        .permissions
        .iter()
        .any(|permission| !record.manifest.permissions.contains(permission))
        || parsed
            .manifest
            .http_origins
            .iter()
            .any(|origin| !record.manifest.http_origins.contains(origin));
    record.name = parsed.manifest.name.clone();
    record.version = parsed.manifest.version.clone();
    record.manifest = parsed.manifest.clone();
    record.wasm = parsed.wasm.clone();
    record.ui_bundle = serde_json::Value::Object(ui_bundle);
    record.sha256 = parsed.sha256.clone();
    record.updated_at = now;
    record.status = if record.enabled {
        "enabled"
    } else {
        "disabled"
    }
    .into();
    Ok((record, true, widened))
}

/// Starts the installation of the unpacked package and returns at once. The
/// job publishes `plugins` when it stored the plugin: the install request
/// already answered `202` before anything existed, so this later publish is
/// the one other consoles need.
///
/// One installation of a plugin runs at a time. The installed record is read
/// once the slot is claimed. Check the review against the very same record
/// that determines whether the replacement will run a migration.
pub async fn start_install(
    state: &AppState,
    parsed: Package,
    review: InstalledReview,
) -> Result<Arc<PluginInstallJob>, InstallRefusal> {
    let plugin_id = parsed.manifest.id.clone();
    let claim = state.plugin_install_jobs.claim(&plugin_id)?;
    let existing = state
        .store
        .plugin(&plugin_id)
        .await
        .map_err(InstallRefusal::Unavailable)?;
    if !review.matches(existing.as_ref()) {
        return Err(InstallRefusal::ReviewChanged);
    }
    let previous_version = existing.as_ref().map(|record| record.version.clone());
    let previous_sha256 = existing.as_ref().map(|record| record.sha256.clone());
    let (record, replace, widened) =
        install_record(existing, &parsed).map_err(InstallRefusal::Rejected)?;
    let job = Arc::new(PluginInstallJob {
        plugin_id,
        version: parsed.manifest.version.clone(),
        from_version: previous_version,
        started_at: chrono::Utc::now().to_rfc3339(),
        progress: Progress {
            phase: "validating",
            ..Default::default()
        }
        .into(),
    });
    state.plugin_install_jobs.set(job.clone());
    let (task_state, task_job) = (state.clone(), job.clone());
    let activity = state.maintenance().track();
    tokio::spawn(async move {
        let _activity = activity;
        let outcome = run(
            &task_state,
            &task_job,
            &parsed.wasm,
            &record,
            replace,
            widened,
            &review,
            previous_sha256.as_deref(),
        )
        .await;
        task_job.end(if outcome.is_ok() { "done" } else { "failed" }, outcome);
        drop(claim);
    });
    Ok(job)
}

#[expect(clippy::too_many_arguments)]
async fn run(
    state: &AppState,
    job: &PluginInstallJob,
    wasm: &[u8],
    record: &PluginRecord,
    replace: bool,
    widened: bool,
    review: &InstalledReview,
    previous_sha256: Option<&str>,
) -> Result<(), String> {
    job.set_phase("validating");
    state
        .plugins
        .validate_module(&record.manifest, wasm)
        .await?;
    let store = state.store.for_plugin_migration();
    // Migration always runs against the replacement, but preserves the
    // installed enabled state when the new record is stored.
    if let Some(sha256) = previous_sha256 {
        let runtime = state.plugins.read().await;
        let selection = crate::plugin::host_http_client(state).await;
        if !store.plugin_matches_install(record, sha256).await? {
            return Err(
                "plugin changed during installation before migration, review it again".into(),
            );
        }
        let mut migration_record = record.clone();
        migration_record.enabled = true;
        migration_record.status = "enabled".into();
        job.set_phase("migrating");
        runtime
            .invoke_module(
                &store,
                &state.keys,
                &selection.client,
                &migration_record,
                wasm,
                "plugin.migrate",
                serde_json::json!({"from_version": job.from_version.as_deref().unwrap_or_default()}),
                None,
            )
            .await
            .map_err(|message| format!("plugin migration failed: {message}"))?;
    }
    job.set_phase("storing");
    let changes = state.plugins.change_guard().await;
    let latest = state.store.plugin(&record.id).await?;
    if !review.matches(latest.as_ref()) {
        return Err("plugin changed during installation before storing, review it again".into());
    }
    store
        .insert_plugin_checked(record, replace, previous_sha256)
        .await?;
    if widened {
        // The stored upgrade declared permissions or origins the installed
        // version never had. The record was stored with the installed enabled
        // state (the optimistic-lock fingerprint), so disable it separately:
        // re-enabling is the administrator's explicit re-approval (#433).
        state
            .store
            .set_plugin_enabled(&record.id, false, "disabled")
            .await?;
    }
    job.committed();
    let reload = state
        .plugins
        .reload_under_guard(&state.store, &changes)
        .await;
    drop(changes);
    let outcome = match reload {
        Ok(retired) => {
            crate::plugin::SharedRuntime::close_retired_sessions(retired).await;
            Ok(())
        }
        Err(_) => Err("plugin saved but runtime reload failed".into()),
    };
    // A failed local reload does not undo the durable change. Announce the
    // commit before exposing the terminal snapshot or releasing the slot.
    state.store.notify_replicas().await;
    state.events.publish(&["plugins"]);
    outcome
}
