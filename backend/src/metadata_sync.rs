//! The console's model metadata sync as a background job. The console's
//! `POST /models/metadata/sync` starts the job and answers at once; the
//! console follows the per-source progress through the job's snapshot and may
//! cancel while sources are still being fetched. (MCP runs the same sync and
//! waits for its result.)

use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::watch;

pub const CANCELLED: &str = "metadata sync cancelled";

/// One of the metadata sources the sync fetches, in the order the console
/// lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Primary,
    OpenRouter,
    LiteLLM,
}

/// Fetches one metadata source. Metadata bodies are several MB; each fetch
/// is bounded so a stalled source cannot hold the sync open indefinitely. A
/// console job records the source's outcome as it lands.
pub async fn fetch_source(
    client: reqwest::Client,
    url: String,
    job: Option<&MetadataSyncJob>,
    slot: Source,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<serde_json::Value, String> {
    let fetched: Result<serde_json::Value, String> = async {
        let response = client
            .get(&url)
            .timeout(std::time::Duration::from_secs(60))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|e| e.to_string())?;
        let bytes = response.bytes().await.map_err(|e| e.to_string())?;
        traffic.record_system(crate::traffic::Direction::FromUpstream, bytes.len() as u64);
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }
    .await;
    if let Some(job) = job {
        match &fetched {
            Ok(_) => job.source_done(slot),
            Err(message) => job.source_failed(slot, message),
        }
    }
    fetched
}
/// Short label for a source: the built-in name, or the host of an override
/// URL. Custom overrides fall back to their host.
pub fn source_label(url: &str, default: &str, name: &str) -> String {
    if url == default {
        name.to_string()
    } else {
        reqwest::Url::parse(url)
            .ok()
            .and_then(|parsed| parsed.host_str().map(str::to_string))
            .unwrap_or_else(|| url.to_string())
    }
}

/// One configured source as the console follows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SourceProgress {
    pub name: String,
    /// `pending`, `done` or `failed`.
    pub state: &'static str,
    /// Why the fetch failed, in the words the HTTP client reported.
    pub error: Option<String>,
}

/// The metadata sync job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct MetadataSyncSnapshot {
    pub started_at: String,
    /// `fetching`, `writing`, `done`, `failed` or `cancelled`.
    pub phase: &'static str,
    /// Every configured source with its live state; a source disabled by an
    /// empty setting is absent.
    pub sources: Vec<SourceProgress>,
    /// The sync's warnings as far as they are known.
    pub warnings: Vec<String>,
    /// The summary the sync returned, when it ended with a catalog applied.
    pub result: Option<serde_json::Value>,
    /// Why nothing was applied, when the job ended without a result.
    pub error: Option<String>,
}

#[derive(Default)]
struct Progress {
    phase: &'static str,
    /// The configured sources, in the order the console lists them.
    sources: Vec<(Source, SourceProgress)>,
    warnings: Vec<String>,
}

pub struct MetadataSyncJob {
    started_at: String,
    progress: Mutex<Progress>,
    /// Set when the operator cancels; fetches still pending end at once.
    cancel: watch::Sender<bool>,
    /// The job's outcome, once it has ended.
    finished: watch::Sender<Option<Result<serde_json::Value, String>>>,
    #[cfg(test)]
    pub(crate) before_write: crate::job_test::Pause,
    #[cfg(test)]
    pub(crate) writing: crate::job_test::Pause,
    #[cfg(test)]
    pub(crate) committed: crate::job_test::Pause,
}

/// Owned by the worker future, even before its first poll. Only this job's
/// outcome releases its slot, so a later claim cannot be affected.
struct SyncWorker(Arc<MetadataSyncJob>);

impl Drop for SyncWorker {
    fn drop(&mut self) {
        if self.0.is_running() {
            self.0.end(Err("metadata sync interrupted".into()));
        }
    }
}

impl MetadataSyncJob {
    fn new(sources: Vec<(Source, String)>) -> Arc<Self> {
        Arc::new(Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            progress: Mutex::new(Progress {
                phase: "fetching",
                sources: sources
                    .into_iter()
                    .map(|(source, name)| {
                        (
                            source,
                            SourceProgress {
                                name,
                                state: "pending",
                                error: None,
                            },
                        )
                    })
                    .collect(),
                warnings: Vec::new(),
            }),
            cancel: watch::channel(false).0,
            finished: watch::channel(None).0,
            #[cfg(test)]
            before_write: Default::default(),
            #[cfg(test)]
            writing: Default::default(),
            #[cfg(test)]
            committed: Default::default(),
        })
    }

    /// The configured sources of `state`, in the order the sync lists them.
    fn configured(state: &crate::server::AppState) -> Vec<(Source, String)> {
        let mut sources = vec![(
            Source::Primary,
            source_label(
                &state.metadata_source,
                crate::metadata::DEFAULT_SOURCE,
                "models.dev",
            ),
        )];
        if !state.openrouter_source.is_empty() {
            sources.push((
                Source::OpenRouter,
                source_label(
                    &state.openrouter_source,
                    crate::metadata::DEFAULT_OPENROUTER_SOURCE,
                    "OpenRouter",
                ),
            ));
        }
        if !state.litellm_source.is_empty() {
            sources.push((
                Source::LiteLLM,
                source_label(
                    &state.litellm_source,
                    crate::metadata::DEFAULT_LITELLM_SOURCE,
                    "LiteLLM",
                ),
            ));
        }
        sources
    }

    pub fn snapshot(&self) -> MetadataSyncSnapshot {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let (result, error) = match self.finished.borrow().as_ref() {
            Some(Ok(result)) => (Some(result.clone()), None),
            Some(Err(message)) => (None, Some(message.clone())),
            None => (None, None),
        };
        MetadataSyncSnapshot {
            started_at: self.started_at.clone(),
            phase: progress.phase,
            sources: progress
                .sources
                .iter()
                .map(|(_, source)| source.clone())
                .collect(),
            warnings: progress.warnings.clone(),
            result,
            error,
        }
    }

    /// Records that a source answered.
    pub fn source_done(&self, source: Source) {
        self.set_source(source, "done", None);
    }

    /// Records that a source could not be fetched and why.
    pub fn source_failed(&self, source: Source, message: &str) {
        self.set_source(source, "failed", Some(message.to_string()));
    }

    fn set_source(&self, source: Source, state: &'static str, error: Option<String>) {
        let mut progress = self.progress.lock().unwrap();
        if let Some((_, slot)) = progress
            .sources
            .iter_mut()
            .find(|(listed, _)| *listed == source)
        {
            slot.state = state;
            slot.error = error;
        }
    }

    /// Mirrors the warnings the sync has collected so far.
    pub fn set_warnings(&self, warnings: &[String]) {
        self.progress.lock().unwrap().warnings = warnings.to_vec();
    }

    /// A write and an accepted cancellation are mutually exclusive.
    pub(crate) fn try_begin_write(&self) -> bool {
        let mut progress = self.progress.lock().unwrap();
        if progress.phase != "fetching" || self.is_cancelled() {
            return false;
        }
        progress.phase = "writing";
        true
    }

    pub fn is_cancelled(&self) -> bool {
        *self.cancel.borrow()
    }

    pub fn is_running(&self) -> bool {
        self.finished.borrow().is_none()
    }

    pub(crate) fn try_cancel(&self) -> bool {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        if progress.phase != "fetching" {
            return false;
        }
        // `send_replace` records the flag even when no fetch is waiting on it.
        self.cancel.send_replace(true);
        true
    }

    /// Resolves once the job has been cancelled.
    pub async fn wait_for_cancel(&self) {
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

    fn end(&self, outcome: Result<serde_json::Value, String>) {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let (phase, outcome) = match outcome {
            Ok(summary) => ("done", Ok(summary)),
            Err(_) if progress.phase == "fetching" && self.is_cancelled() => {
                ("cancelled", Err(CANCELLED.to_string()))
            }
            Err(message) => ("failed", Err(message)),
        };
        // Publish both fields under the snapshot lock, including on a fetch failure
        // racing the last cancellation request.
        progress.phase = phase;
        self.finished.send_replace(Some(outcome));
    }
}

/// The metadata sync jobs of this process: the newest job, running or
/// finished. Progress lives here only — the durable outcome is the stored
/// catalog.
#[derive(Clone, Default)]
pub struct MetadataSyncJobs(Arc<Mutex<Option<Arc<MetadataSyncJob>>>>);

impl MetadataSyncJobs {
    /// The job still running, if any.
    pub fn running(&self) -> Option<Arc<MetadataSyncJob>> {
        self.get().filter(|job| job.is_running())
    }

    /// The newest job of this process, running or finished.
    pub fn get(&self) -> Option<Arc<MetadataSyncJob>> {
        self.0.lock().unwrap().clone()
    }

    fn claim(&self, job: Arc<MetadataSyncJob>) -> (Arc<MetadataSyncJob>, bool) {
        let mut slot = self.0.lock().unwrap();
        if let Some(running) = slot.as_ref().filter(|known| known.is_running()) {
            return (running.clone(), false);
        }
        *slot = Some(job.clone());
        (job, true)
    }
}

/// Starts (or joins) the gateway's metadata sync job and returns at once:
/// the sources are fetched in the background and the catalog is applied once
/// every source has answered. The job publishes `providers` and `routes`
/// when it applied a catalog — nothing is published when it starts.
pub fn start_sync(state: &crate::server::AppState) -> Arc<MetadataSyncJob> {
    if let Some(job) = state.metadata_sync_jobs.running() {
        return job;
    }
    start_configured(
        state,
        MetadataSyncJob::new(MetadataSyncJob::configured(state)),
    )
}

fn start_configured(
    state: &crate::server::AppState,
    candidate: Arc<MetadataSyncJob>,
) -> Arc<MetadataSyncJob> {
    let (job, created) = state.metadata_sync_jobs.claim(candidate);
    if !created {
        return job;
    }
    let worker = SyncWorker(job.clone());
    let task_state = state.clone();
    tokio::spawn(async move {
        let outcome = crate::admin::sync_model_metadata_value(&task_state, Some(&worker.0))
            .await
            .map_err(|(_, message)| message);
        let applied = outcome.is_ok();
        worker.0.end(outcome);
        if applied {
            task_state.events.publish(&["providers", "routes"]);
        }
    });
    job
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use super::{CANCELLED, MetadataSyncJob, MetadataSyncJobs, Source};

    fn job() -> Arc<MetadataSyncJob> {
        MetadataSyncJob::new(vec![
            (Source::Primary, "models.dev".into()),
            (Source::OpenRouter, "OpenRouter".into()),
        ])
    }

    #[tokio::test]
    async fn unpolled_sync_releases_its_slot() {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::job_test::state(dir.path()).await;
        // Enter a runtime without driving it, then drop its queued future.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let first = {
            let _entered = runtime.enter();
            super::start_sync(&state)
        };
        runtime.shutdown_background();
        assert_eq!(first.snapshot().phase, "failed");
        assert!(first.snapshot().error.is_some());
        assert!(state.metadata_sync_jobs.running().is_none());
        assert!(state.metadata_sync_jobs.claim(job()).1);
    }

    #[tokio::test]
    async fn metadata_one_owner() {
        use crate::job_test::{bounded, finished, race, source};

        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::job_test::state(dir.path()).await;
        let (url, mut requests) = source().await;
        state.metadata_source = url;
        let callers = state.clone();
        let [a, b] = race(move |_, barrier| {
            let candidate = MetadataSyncJob::new(MetadataSyncJob::configured(&callers));
            barrier.wait();
            super::start_configured(&callers, candidate)
        })
        .await;
        assert!(Arc::ptr_eq(&a, &b));
        assert!(Arc::ptr_eq(&a, &state.metadata_sync_jobs.get().unwrap()));
        let _pending = bounded(requests.recv()).await.unwrap();
        assert!(Arc::ptr_eq(&a, &super::start_sync(&state)));
        assert!(state.metadata_sync_jobs.running().unwrap().try_cancel());
        finished(&a.finished).await;
        assert_eq!(a.snapshot().phase, "cancelled");
        assert!(requests.is_empty());
        assert!(state.store.model_metadata().await.unwrap().is_empty());

        let next = super::start_sync(&state);
        assert!(!Arc::ptr_eq(&a, &next));
        assert!(next.try_cancel());
        finished(&next.finished).await;
    }

    #[tokio::test]
    async fn cancellation_and_write_have_one_winner() {
        let pending = job();
        let contenders = pending.clone();
        let [cancelled, writing] = crate::job_test::race(move |i, barrier| {
            barrier.wait();
            if i == 0 {
                contenders.try_cancel()
            } else {
                contenders.try_begin_write()
            }
        })
        .await;
        assert_ne!(cancelled, writing);
        assert_eq!(pending.is_cancelled(), cancelled);
        assert_eq!(pending.snapshot().phase == "writing", writing);
    }

    #[test]
    fn fetch_failure_and_cancel_are_ordered_by_completion() {
        let failed = job();
        failed.end(Err(CANCELLED.into()));
        assert!(!failed.try_cancel());
        assert_eq!(failed.snapshot().phase, "failed");

        let cancelled = job();
        assert!(cancelled.try_cancel());
        assert!(!cancelled.try_begin_write());
        cancelled.end(Err("last source failed".into()));
        assert_eq!(cancelled.snapshot().phase, "cancelled");
        assert_eq!(cancelled.snapshot().error.as_deref(), Some(CANCELLED));
    }

    #[test]
    fn a_job_reports_each_source_and_its_outcome() {
        let job = job();
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "fetching");
        assert_eq!(snapshot.started_at, job.snapshot().started_at);
        assert!(
            snapshot
                .sources
                .iter()
                .map(|source| (source.name.as_str(), source.state, source.error.as_deref()))
                .eq([
                    ("models.dev", "pending", None),
                    ("OpenRouter", "pending", None)
                ])
        );
        assert!(snapshot.warnings.is_empty());
        assert!(snapshot.result.is_none() && snapshot.error.is_none());
        assert!(job.is_running());
        assert!(MetadataSyncJobs::default().running().is_none());
        assert!(MetadataSyncJobs::default().get().is_none());

        job.source_done(Source::OpenRouter);
        job.source_failed(Source::Primary, "error sending request");
        job.set_warnings(&["primary source skipped: error sending request".into()]);
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "fetching");
        assert_eq!(snapshot.sources[0].state, "failed");
        assert_eq!(
            snapshot.sources[0].error.as_deref(),
            Some("error sending request")
        );
        assert_eq!(snapshot.sources[1].state, "done");
        assert!(snapshot.sources[1].error.is_none());
        assert_eq!(snapshot.warnings.len(), 1);

        assert!(job.try_begin_write());
        assert_eq!(job.snapshot().phase, "writing");

        let summary = json!({"count": 3, "prices_filled": 1});
        job.end(Ok(summary.clone()));
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "done");
        assert_eq!(snapshot.result, Some(summary));
        assert!(snapshot.error.is_none());
        assert!(!job.is_running());
    }

    #[test]
    fn a_cancelled_job_keeps_its_reason() {
        let job = job();
        assert!(!job.is_cancelled());
        assert!(job.try_cancel());
        assert!(job.is_cancelled());

        // The sync answers a cancelled fetch with the sentinel and the job
        // reports that reason instead of a result.
        job.source_done(Source::OpenRouter);
        job.end(Err(CANCELLED.to_string()));
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "cancelled");
        assert_eq!(snapshot.error.as_deref(), Some(CANCELLED));
        assert!(snapshot.result.is_none());
        assert_eq!(snapshot.sources[1].state, "done");
        assert!(!job.is_running());

        // The newest finished job stays readable but is no longer running.
        let jobs = MetadataSyncJobs::default();
        assert!(jobs.claim(job).1);
        assert!(jobs.running().is_none());
        assert!(jobs.get().is_some());
    }
}
