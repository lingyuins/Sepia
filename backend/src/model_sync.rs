use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde::Serialize;
use tokio::sync::watch;

#[derive(Debug, Clone, Serialize)]
pub struct ModelSyncResult {
    pub added_models: usize,
    pub removed_models: usize,
    pub added_candidates: usize,
    pub removed_candidates: usize,
    pub models: Vec<String>,
    /// Distinct keys discovery was attempted with, the failed ones included.
    pub keys_checked: usize,
    /// Keys whose catalog could not be read. The saved catalog is the union of
    /// the keys that answered, so models only a failed key reports are absent.
    pub key_errors: Vec<KeySyncError>,
    /// The status stored for the console: `None` when every key answered.
    pub status: Option<SyncStatus>,
}

/// One discovery key that failed while the other keys still produced a catalog.
#[derive(Debug, Clone, Serialize)]
pub struct KeySyncError {
    /// 1-based position among the provider's enabled first-address keys.
    pub key_index: usize,
    pub message: String,
}

/// Why the last model sync was not clean, in a form the console can translate.
/// `provider_model_sync.last_error` keeps the English sentence for MCP readers
/// and logs; this is read back from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncStatus {
    /// No key answered, so nothing was applied.
    Failed,
    /// Some keys answered; the listed ones (1-based positions) did not.
    Partial {
        answered: usize,
        total: usize,
        failed: Vec<usize>,
    },
    /// The operator cancelled the sync before a catalog was applied.
    Cancelled,
}

impl SyncStatus {
    /// The sentence stored in `provider_model_sync.last_error`.
    fn stored_text(&self) -> String {
        match self {
            Self::Failed => "model discovery failed".to_string(),
            Self::Cancelled => "model sync cancelled".to_string(),
            Self::Partial {
                answered,
                total,
                failed,
            } => format!(
                "synced from {answered} of {total} keys; {} failed discovery",
                failed
                    .iter()
                    .map(|index| format!("key {index}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Reads a stored sentence back; `None` for an empty or unknown text.
    pub fn parse(stored: &str) -> Option<Self> {
        if stored == "model discovery failed" {
            return Some(Self::Failed);
        }
        if stored == "model sync cancelled" {
            return Some(Self::Cancelled);
        }
        let rest = stored.strip_prefix("synced from ")?;
        let (answered, rest) = rest.split_once(" of ")?;
        let (total, rest) = rest.split_once(" keys; ")?;
        let list = rest.strip_suffix(" failed discovery")?;
        let failed = list
            .split(", ")
            .map(|entry| entry.strip_prefix("key ")?.parse::<usize>().ok())
            .collect::<Option<Vec<_>>>()?;
        Some(Self::Partial {
            answered: answered.parse().ok()?,
            total: total.parse().ok()?,
            failed,
        })
    }
}

/// How many keys are probed at once. A provider with many keys, or with a
/// slow one, finishes in about one discovery timeout instead of one per key;
/// the bound keeps a large key set from opening every upstream connection at
/// the same moment.
const KEY_PROBE_CONCURRENCY: usize = 4;

/// One key of one provider's first address that discovery probes.
struct KeyProbe {
    /// 1-based position among the provider's enabled first-address keys.
    key_index: usize,
    /// Position in the job's progress list.
    position: usize,
    secret: String,
}

/// What the keys of one provider reported, folded in key order.
#[derive(Default)]
struct Discoveries {
    models: Vec<String>,
    keys_checked: usize,
    key_errors: Vec<KeySyncError>,
}

/// The model sync jobs of this process: the newest job of every provider
/// that was synced here, running or finished. Progress lives here only — the
/// durable outcome stays in the provider's model list and sync status.
#[derive(Clone, Default)]
pub struct ModelSyncJobs(Arc<Mutex<HashMap<i64, Arc<SyncJob>>>>);

type JobOutcome = Result<ModelSyncResult, String>;

pub struct SyncJob {
    provider_id: i64,
    started_at: String,
    progress: Mutex<JobProgress>,
    /// Set when the operator cancels; a probe still waiting ends at once.
    cancel: watch::Sender<bool>,
    /// The job's outcome, once it has ended.
    finished: watch::Sender<Option<JobOutcome>>,
}

#[derive(Default)]
struct JobProgress {
    phase: &'static str,
    writing: bool,
    keys: Vec<KeyProgress>,
}

/// What became of one key's discovery so far, for the console.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyProgress {
    /// 1-based position among the provider's enabled first-address keys.
    pub key_index: usize,
    /// `pending`, `running`, `answered`, `failed` or `cancelled`.
    pub state: &'static str,
    /// Models this key reported; 0 until it answered.
    pub models: usize,
    /// Why the key failed, in the words discovery reported.
    pub error: Option<String>,
}

/// One sync job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct SyncJobSnapshot {
    pub provider_id: i64,
    pub started_at: String,
    /// `running`, `cancelled` or `done`.
    pub phase: &'static str,
    pub keys: Vec<KeyProgress>,
    /// The applied outcome, when the job ended with a catalog applied.
    pub result: Option<ModelSyncResult>,
    /// Why nothing was applied, when the job ended without one.
    pub error: Option<String>,
}

impl SyncJob {
    /// The job of one provider's sync, registered before the provider is
    /// read; [`Self::plan`] names its keys once they are known.
    fn new(provider_id: i64) -> Arc<Self> {
        Arc::new(Self {
            provider_id,
            started_at: chrono::Utc::now().to_rfc3339(),
            progress: Mutex::new(JobProgress {
                phase: "running",
                writing: false,
                keys: Vec::new(),
            }),
            cancel: watch::channel(false).0,
            finished: watch::channel(None).0,
        })
    }

    /// Records the keys the job will probe, each not probed yet.
    fn plan(&self, key_indexes: impl IntoIterator<Item = usize>) {
        self.progress.lock().unwrap().keys = key_indexes
            .into_iter()
            .map(|key_index| KeyProgress {
                key_index,
                state: "pending",
                models: 0,
                error: None,
            })
            .collect();
    }

    pub fn snapshot(&self) -> SyncJobSnapshot {
        let progress = self.progress.lock().unwrap();
        let (result, error) = match self.finished.borrow().as_ref() {
            Some(Ok(result)) => (Some(result.clone()), None),
            Some(Err(message)) => (None, Some(message.clone())),
            None => (None, None),
        };
        SyncJobSnapshot {
            provider_id: self.provider_id,
            started_at: self.started_at.clone(),
            phase: progress.phase,
            keys: progress.keys.clone(),
            result,
            error,
        }
    }

    fn is_running(&self) -> bool {
        self.finished.borrow().is_none()
    }

    fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    fn set_key(&self, position: usize, state: &'static str, models: usize, error: Option<String>) {
        let mut progress = self.progress.lock().unwrap();
        if let Some(key) = progress.keys.get_mut(position) {
            key.state = state;
            key.models = models;
            key.error = error;
        }
    }

    /// Marks every key that has not answered yet as cancelled.
    fn mark_unfinished_cancelled(&self) {
        let mut progress = self.progress.lock().unwrap();
        for key in &mut progress.keys {
            if matches!(key.state, "pending" | "running") {
                key.state = "cancelled";
            }
        }
    }

    /// Accept cancellation while the job is still discovering models. Once
    /// catalog application has begun, the caller must observe the final result.
    pub fn try_cancel(&self) -> bool {
        let progress = self.progress.lock().unwrap();
        if progress.phase != "running" || progress.writing || *self.cancel.borrow() {
            return false;
        }
        self.cancel.send_replace(true);
        true
    }

    /// Claims the one transition from discovery to catalog application.
    /// Cancellation and writing are mutually exclusive.
    fn try_begin_write(&self) -> bool {
        let mut progress = self.progress.lock().unwrap();
        if progress.phase != "running" || progress.writing || *self.cancel.borrow() {
            return false;
        }
        progress.writing = true;
        progress.phase = "writing";
        true
    }

    /// Resolves once the job has been cancelled.
    async fn wait_for_cancel(&self) {
        let mut cancelled = self.cancel.subscribe();
        loop {
            if *cancelled.borrow() {
                return;
            }
            if cancelled.changed().await.is_err() {
                return;
            }
        }
    }

    fn end(&self, phase: &'static str, outcome: JobOutcome) {
        self.progress.lock().unwrap().phase = phase;
        // `send_replace` keeps the outcome even when nobody is waiting for it.
        self.finished.send_replace(Some(outcome));
    }

    /// The job's outcome, waiting for it when the job is still running.
    async fn wait(&self) -> JobOutcome {
        let mut finished = self.finished.subscribe();
        loop {
            if let Some(outcome) = finished.borrow().clone() {
                return outcome;
            }
            if finished.changed().await.is_err() {
                return Err("model sync job was dropped".into());
            }
        }
    }
}

// Only the creator holds this guard, from registration through the last
// background await. Dropping a starter or aborting a task must wake joiners.
struct SyncJobOwner(Arc<SyncJob>);

impl Drop for SyncJobOwner {
    fn drop(&mut self) {
        if self.0.is_running() {
            self.0.end("done", Err("model sync job was dropped".into()));
        }
    }
}

impl ModelSyncJobs {
    /// The job still running for `provider_id`.
    pub fn running(&self, provider_id: i64) -> Option<Arc<SyncJob>> {
        self.get(provider_id).filter(|job| job.is_running())
    }

    /// The newest job of `provider_id`, running or finished.
    pub fn get(&self, provider_id: i64) -> Option<Arc<SyncJob>> {
        self.0.lock().unwrap().get(&provider_id).cloned()
    }

    fn claim(&self, provider_id: i64) -> (Arc<SyncJob>, bool) {
        use std::collections::hash_map::Entry;

        let mut jobs = self.0.lock().unwrap();
        match jobs.entry(provider_id) {
            Entry::Occupied(entry) if entry.get().is_running() => (entry.get().clone(), false),
            slot => {
                let job = SyncJob::new(provider_id);
                slot.insert_entry(job.clone());
                (job, true)
            }
        }
    }
}

/// Discover one provider's current catalog from every saved key on its first
/// address, then merge the results and repair matching route candidates. A key
/// that fails discovery (revoked, rate-limited, unreachable) is skipped and
/// reported; the sync fails only when no key answers. The caller waits for the
/// whole job; the console starts the same job through [`start_sync`] and
/// follows its progress instead.
pub async fn sync_provider(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<ModelSyncResult, String> {
    start_sync(state, provider_id).await?.wait().await
}

/// Starts (or joins) the model sync job of one provider and returns at once:
/// the keys are probed in the background, a few at a time, and the catalog is
/// applied once every key has answered. A job already running for the
/// provider is returned instead of a second one. Claim the job atomically
/// before reading the provider so even concurrent starters share one plan.
pub async fn start_sync(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<Arc<SyncJob>, String> {
    let (job, created) = state.model_sync_jobs.claim(provider_id);
    if !created {
        return Ok(job);
    }
    let owner = SyncJobOwner(job.clone());
    #[cfg(test)]
    if let Ok(gate) = tests::PLANNING.try_with(Arc::clone) {
        gate.wait().await;
        gate.wait().await;
    }
    let plan = match plan_job(state, &job, provider_id).await {
        Ok(plan) => plan,
        Err(message) => {
            // Whoever joined this job while it was being planned reads why
            // nothing was probed, as the starter does.
            job.end("done", Err(message.clone()));
            return Err(message);
        }
    };
    let ProviderDiscoveryPlan {
        provider,
        expected_config,
        probes,
    } = plan;
    let task_state = state.clone();
    tokio::spawn(async move {
        run_job(&task_state, owner, provider, probes, expected_config).await;
    });
    Ok(job)
}

/// Reads what the job of `provider_id` probes with, naming the job's keys
/// once they are known.
async fn plan_job(
    state: &crate::server::AppState,
    job: &Arc<SyncJob>,
    provider_id: i64,
) -> Result<ProviderDiscoveryPlan, String> {
    state.store.begin_provider_model_sync(provider_id).await?;
    let plan = match discovery_plan(state, provider_id).await {
        Ok(plan) => plan,
        Err(message) => {
            let _ = state
                .store
                .finish_provider_model_sync(provider_id, Some(&SyncStatus::Failed.stored_text()))
                .await;
            return Err(message);
        }
    };
    job.plan(plan.probes.iter().map(|probe| probe.key_index));
    Ok(plan)
}

/// What one sync needs before it can probe: the provider as it is right now,
/// the configuration its result must still match, and the distinct keys.
struct ProviderDiscoveryPlan {
    provider: crate::store::Provider,
    expected_config: crate::store::ProviderDiscoveryConfig,
    probes: Vec<KeyProbe>,
}

async fn discovery_plan(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<ProviderDiscoveryPlan, String> {
    let snapshot = state
        .store
        .provider_discovery_snapshot(provider_id, &state.keys)
        .await?;
    let provider = snapshot.provider;
    if provider.endpoint.trim().is_empty() && provider.plugin_id.is_none() {
        return Err("provider has no discovery endpoint".into());
    }
    crate::updates::validate_provider_endpoint(&provider.endpoint, provider.plugin_id.as_deref())?;
    // The same secret saved twice is probed once, at its first position.
    let mut seen_keys = HashSet::new();
    let mut probes = Vec::new();
    for (index, (_, secret, _scope)) in snapshot.credentials.iter().enumerate() {
        if !seen_keys.insert(secret.clone()) {
            continue;
        }
        probes.push(KeyProbe {
            key_index: index + 1,
            position: probes.len(),
            secret: secret.clone(),
        });
    }
    if probes.is_empty() {
        return Err("provider has no enabled key on its first address".into());
    }
    Ok(ProviderDiscoveryPlan {
        provider,
        expected_config: snapshot.config,
        probes,
    })
}

/// Probes every key, a few at a time, recording each key's progress as it
/// lands, and folds what the keys reported in key order.
async fn discover_keys(
    state: &crate::server::AppState,
    job: &Arc<SyncJob>,
    provider: &crate::store::Provider,
    probes: Vec<KeyProbe>,
) -> Discoveries {
    let mut stream = futures_util::stream::iter(probes)
        .map(|probe| {
            let (state, job, provider) = (state.clone(), Arc::clone(job), provider.clone());
            async move { probe_key(&state, &job, &provider, probe).await }
        })
        .buffer_unordered(KEY_PROBE_CONCURRENCY);
    let mut outcomes: Vec<(usize, Result<Vec<String>, String>)> = Vec::new();
    while let Some(outcome) = stream.next().await {
        if let Some(outcome) = outcome {
            outcomes.push(outcome);
        }
    }
    outcomes.sort_by_key(|(key_index, _)| *key_index);
    let mut discoveries = Discoveries {
        keys_checked: outcomes.len(),
        ..Discoveries::default()
    };
    for (key_index, outcome) in outcomes {
        match outcome {
            Ok(models) => {
                for model in models {
                    if !discoveries.models.contains(&model) {
                        discoveries.models.push(model);
                    }
                }
            }
            Err(message) => discoveries
                .key_errors
                .push(KeySyncError { key_index, message }),
        }
    }
    discoveries
}

/// Reads one key's catalog and records how it went; `None` when the job was
/// cancelled while this key was still being probed.
async fn probe_key(
    state: &crate::server::AppState,
    job: &SyncJob,
    provider: &crate::store::Provider,
    probe: KeyProbe,
) -> Option<(usize, Result<Vec<String>, String>)> {
    job.set_key(probe.position, "running", 0, None);
    let outcome = tokio::select! {
        _ = job.wait_for_cancel() => return None,
        outcome = discover_with_key(state, provider, &probe.secret) => outcome,
    };
    match &outcome {
        Ok(models) => job.set_key(probe.position, "answered", models.len(), None),
        Err(message) => job.set_key(probe.position, "failed", 0, Some(message.clone())),
    }
    Some((probe.key_index, outcome))
}

async fn discover_with_key(
    state: &crate::server::AppState,
    provider: &crate::store::Provider,
    secret: &str,
) -> Result<Vec<String>, String> {
    let snapshot = state.snapshots.get();
    let selection = state
        .proxies
        .select(
            &state.store,
            &state.keys,
            provider.proxy_pool_id,
            snapshot.proxy_pool_enabled,
            snapshot.connect_timeout_seconds,
            state.http(),
        )
        .await;
    let (result, proxy_health) = if provider.plugin_id.is_some() {
        crate::plugin::provider_models(state, provider, secret, &selection).await
    } else {
        crate::discovery::discover_models(&selection.client, provider, secret, &state.traffic).await
    };
    if let Some(healthy) = proxy_health {
        state
            .proxies
            .record(
                &state.store,
                &selection,
                healthy,
                0,
                "provider model sync discovery failed",
            )
            .await;
    }
    result
}

/// The second half of a sync job: apply what the keys reported once they have
/// all answered, or nothing at all when the job was cancelled first.
async fn run_job(
    state: &crate::server::AppState,
    owner: SyncJobOwner,
    provider: crate::store::Provider,
    probes: Vec<KeyProbe>,
    expected_config: crate::store::ProviderDiscoveryConfig,
) {
    let job = &owner.0;
    if !job.is_cancelled() {
        let discoveries = discover_keys(state, job, &provider, probes).await;
        if !job.is_cancelled() {
            if !job.try_begin_write() {
                if job.is_cancelled() {
                    job.mark_unfinished_cancelled();
                    let cancelled = SyncStatus::Cancelled.stored_text();
                    let _ = state
                        .store
                        .finish_provider_model_sync(job.provider_id, Some(&cancelled))
                        .await;
                    job.end("cancelled", Err(cancelled));
                } else {
                    let message = "model sync could not enter catalog write phase".to_string();
                    let _ = state
                        .store
                        .finish_provider_model_sync(
                            job.provider_id,
                            Some(&SyncStatus::Failed.stored_text()),
                        )
                        .await;
                    job.end("done", Err(message));
                }
                return;
            }
            let outcome = complete_sync(state, job.provider_id, discoveries, expected_config).await;
            job.end("done", outcome);
            return;
        }
    }
    // Cancelled before the catalog was applied: nothing changes, and the
    // keys that had not answered yet say so.
    job.mark_unfinished_cancelled();
    let cancelled = SyncStatus::Cancelled.stored_text();
    let _ = state
        .store
        .finish_provider_model_sync(job.provider_id, Some(&cancelled))
        .await;
    job.end("cancelled", Err(cancelled));
}

/// Applies the keys' catalog, then records the status, refreshes the runtime
/// snapshot and publishes the change — the steps every sync ends with,
/// whichever caller started it.
async fn complete_sync(
    state: &crate::server::AppState,
    provider_id: i64,
    discoveries: Discoveries,
    expected_config: crate::store::ProviderDiscoveryConfig,
) -> Result<ModelSyncResult, String> {
    let result = apply_discoveries(state, provider_id, discoveries, expected_config).await;
    // The stored status is readable by every console role and through MCP, so
    // it names the failing keys but never echoes the upstream message.
    let status = match &result {
        Ok(outcome) if !outcome.key_errors.is_empty() => Some(SyncStatus::Partial {
            answered: outcome.keys_checked - outcome.key_errors.len(),
            total: outcome.keys_checked,
            failed: outcome
                .key_errors
                .iter()
                .map(|error| error.key_index)
                .collect(),
        }),
        Ok(_) => None,
        Err(_) => Some(SyncStatus::Failed),
    };
    let status_write = state
        .store
        .finish_provider_model_sync(
            provider_id,
            status.as_ref().map(SyncStatus::stored_text).as_deref(),
        )
        .await;
    // The status is also mirrored. Announce after writing it, but don't let a
    // failed status write, readback or refresh hide a committed catalog.
    if result.is_ok() {
        state.store.notify_replicas().await;
    }
    status_write?;
    let mut result = result?;
    result.models = state.store.provider(provider_id).await?.models;
    result.status = status;
    if let Err(message) = state.snapshots.refresh(&state.store).await {
        eprintln!("provider model sync saved but snapshot refresh failed: {message}");
        state.events.publish(&["providers", "routes"]);
        return Err("models were saved but the runtime snapshot could not be refreshed".into());
    }
    state.events.publish(&["providers", "routes"]);
    Ok(result)
}

/// Applies what the keys reported, in key order, as the provider's catalog.
async fn apply_discoveries(
    state: &crate::server::AppState,
    provider_id: i64,
    discoveries: Discoveries,
    expected_config: crate::store::ProviderDiscoveryConfig,
) -> Result<ModelSyncResult, String> {
    let Discoveries {
        models,
        keys_checked,
        key_errors,
    } = discoveries;
    // One failing key must not block the catalog the other keys report. Only
    // when no key answers is there nothing to apply, and then the catalog is
    // left untouched.
    if models.is_empty() {
        return Err(key_errors
            .first()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| "provider returned no models".into()));
    }
    let (added_models, removed_models, added_candidates, removed_candidates) = state
        .store
        .apply_discovered_provider_models_checked(provider_id, &models, &expected_config)
        .await?;
    Ok(ModelSyncResult {
        added_models,
        removed_models,
        added_candidates,
        removed_candidates,
        models,
        keys_checked,
        key_errors,
        status: None,
    })
}

#[cfg(test)]
mod tests {
    use super::{ModelSyncJobs, SyncJobOwner, SyncStatus, start_sync};
    use std::sync::Arc;
    use tokio::sync::Barrier;
    use tokio::time::{Duration, timeout};

    tokio::task_local! {
        pub(super) static PLANNING: Arc<Barrier>;
    }

    #[test]
    fn concurrent_claims_share_one_owner_per_provider() {
        let jobs = ModelSyncJobs::default();
        let start = std::sync::Barrier::new(2);
        let claim = || {
            start.wait();
            jobs.claim(7)
        };
        let ((first, first_owned), (second, second_owned)) = std::thread::scope(|scope| {
            let other = scope.spawn(claim);
            (claim(), other.join().unwrap())
        });
        assert_ne!(first_owned, second_owned);
        assert!(Arc::ptr_eq(&first, &second));
        let owner = SyncJobOwner(first.clone());
        let (independent, created) = jobs.claim(8);
        assert!(created);
        assert!(!Arc::ptr_eq(&first, &independent));

        first.end("cancelled", Err(SyncStatus::Cancelled.stored_text()));
        let (replacement, created) = jobs.claim(7);
        assert!(created);
        assert!(!Arc::ptr_eq(&replacement, &first));
        drop(owner);
        assert_eq!(first.snapshot().phase, "cancelled");
        assert!(Arc::ptr_eq(&jobs.running(7).unwrap(), &replacement));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn planning_abort_and_failure_both_finish_the_joined_job() {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&dir.path().join("sync.db"))
            .await
            .unwrap();
        let state = crate::server::AppState::for_testing(store).await;
        let mut previous = None;
        for abort in [true, false] {
            let gate = Arc::new(Barrier::new(2));
            let planner = state.clone();
            let task = tokio::spawn(PLANNING.scope(gate.clone(), async move {
                // A missing provider makes the second plan fail normally.
                start_sync(&planner, 7).await
            }));
            let limit = Duration::from_secs(5);
            timeout(limit, gate.wait()).await.unwrap();
            let registered = state.model_sync_jobs.running(7).unwrap();
            let joined = timeout(limit, start_sync(&state, 7))
                .await
                .unwrap()
                .unwrap();
            assert!(Arc::ptr_eq(&joined, &registered));
            if let Some(previous) = previous.replace(registered) {
                assert!(!Arc::ptr_eq(&previous, &joined));
            }
            let waiter = joined.wait();
            tokio::pin!(waiter);
            assert!(futures_util::poll!(&mut waiter).is_pending());
            if abort {
                task.abort();
                assert!(matches!(task.await, Err(error) if error.is_cancelled()));
                assert!(timeout(limit, waiter).await.unwrap().is_err());
            } else {
                gate.wait().await;
                let message = task.await.unwrap().err().unwrap();
                assert_eq!(timeout(limit, waiter).await.unwrap().unwrap_err(), message);
            }
            assert!(state.model_sync_jobs.running(7).is_none());
            assert_eq!(joined.snapshot().phase, "done");
        }
    }

    #[tokio::test]
    async fn dropped_background_owner_releases_waiters() {
        let jobs = ModelSyncJobs::default();
        let (job, _) = jobs.claim(7);
        let owner = SyncJobOwner(job.clone());
        let task = tokio::spawn(async move {
            let _owner = owner;
            std::future::pending::<()>().await;
        });
        task.abort();
        let _ = task.await;
        assert!(
            timeout(Duration::from_secs(5), job.wait())
                .await
                .unwrap()
                .is_err()
        );
        assert!(jobs.claim(7).1);
    }

    #[test]
    fn sync_status_round_trips_through_the_stored_sentence() {
        for status in [
            SyncStatus::Failed,
            SyncStatus::Cancelled,
            SyncStatus::Partial {
                answered: 2,
                total: 3,
                failed: vec![1],
            },
            SyncStatus::Partial {
                answered: 1,
                total: 4,
                failed: vec![2, 4],
            },
        ] {
            assert_eq!(SyncStatus::parse(&status.stored_text()), Some(status));
        }
        // Rows written before the status existed, and anything unrecognized.
        assert_eq!(
            SyncStatus::parse("model discovery failed"),
            Some(SyncStatus::Failed)
        );
        assert_eq!(SyncStatus::parse(""), None);
        assert_eq!(SyncStatus::parse("upstream timed out"), None);
    }

    #[test]
    fn a_job_reports_each_key_and_its_outcome() {
        // Registered before its keys are known, as a start registers it.
        let job = super::SyncJob::new(7);
        assert!(job.snapshot().keys.is_empty());
        job.plan([1, 2, 3]);
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "running");
        assert_eq!(
            snapshot
                .keys
                .iter()
                .map(|key| key.state)
                .collect::<Vec<_>>(),
            ["pending", "pending", "pending"]
        );
        assert!(snapshot.result.is_none() && snapshot.error.is_none());
        assert!(job.is_running());
        assert!(super::ModelSyncJobs::default().running(7).is_none());
        assert!(job.try_cancel());
        assert!(!job.try_cancel());

        let writing = super::SyncJob::new(9);
        writing.plan([1]);
        assert!(writing.try_begin_write());
        assert_eq!(writing.snapshot().phase, "writing");
        assert!(!writing.try_cancel());

        job.set_key(1, "answered", 4, None);
        job.set_key(
            2,
            "failed",
            0,
            Some("provider returned HTTP 401 Unauthorized".into()),
        );
        let snapshot = job.snapshot();
        assert_eq!(snapshot.keys[1].models, 4);
        assert_eq!(snapshot.keys[2].state, "failed");
        assert_eq!(snapshot.keys[0].state, "pending");

        job.mark_unfinished_cancelled();
        job.end("cancelled", Err(super::SyncStatus::Cancelled.stored_text()));
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "cancelled");
        assert_eq!(snapshot.keys[0].state, "cancelled");
        assert_eq!(snapshot.keys[1].state, "answered");
        assert_eq!(snapshot.keys[2].state, "failed");
        assert_eq!(snapshot.error.as_deref(), Some("model sync cancelled"));
        assert!(!job.is_running());

        // A finished job reports its applied result and ends the same phase.
        let done = super::SyncJob::new(8);
        done.plan([1]);
        done.end(
            "done",
            Ok(super::ModelSyncResult {
                added_models: 1,
                removed_models: 0,
                added_candidates: 0,
                removed_candidates: 0,
                models: vec!["m".into()],
                keys_checked: 1,
                key_errors: Vec::new(),
                status: None,
            }),
        );
        let snapshot = done.snapshot();
        assert_eq!(snapshot.phase, "done");
        assert_eq!(
            snapshot.result.as_ref().map(|result| result.models.len()),
            Some(1)
        );
    }

    #[test]
    fn cancellation_and_catalog_write_have_one_winner() {
        let job = super::SyncJob::new(7);
        job.plan([1]);
        let start = std::sync::Barrier::new(3);
        let (cancelled, writing) = std::thread::scope(|scope| {
            let cancel_job = job.clone();
            let write_job = job.clone();
            let cancel_start = &start;
            let write_start = &start;
            let cancel = scope.spawn(move || {
                cancel_start.wait();
                cancel_job.try_cancel()
            });
            let write = scope.spawn(move || {
                write_start.wait();
                write_job.try_begin_write()
            });
            start.wait();
            (cancel.join().unwrap(), write.join().unwrap())
        });
        assert_ne!(cancelled, writing);
    }
}
