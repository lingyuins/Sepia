//! The console's manual proxy subscription refresh as a background job. The
//! console's `POST …/subscriptions/{id}/refresh` starts the job and answers at
//! once; the console follows the download through the job's snapshot and may
//! cancel before the nodes are merged. (The periodic sweep runs the same
//! refresh directly and waits for it.)

use std::collections::{HashMap, hash_map::Entry};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tokio::sync::watch;

pub const CANCELLED: &str = "proxy subscription refresh cancelled";

/// The proxy subscription refresh job as the console follows it.
#[derive(Debug, Clone, Serialize)]
pub struct ProxyRefreshSnapshot {
    pub subscription_id: i64,
    pub pool_id: i64,
    pub started_at: String,
    /// `downloading`, `parsing`, `merging`, `done`, `failed` or `cancelled`.
    pub phase: &'static str,
    /// Feed bytes read so far.
    pub bytes_done: u64,
    /// The response's `Content-Length` when the feed announced one, else 0.
    pub bytes_total: u64,
    /// The subscription as the refresh left it, when the job ended done.
    pub result: Option<crate::proxy::ProxySubscription>,
    /// Why nothing was merged, when the job ended without a result.
    pub error: Option<String>,
}

#[derive(Default)]
struct Progress {
    phase: &'static str,
    bytes_done: u64,
    bytes_total: u64,
}

impl Progress {
    fn cancellable(&self) -> bool {
        matches!(self.phase, "downloading" | "parsing")
    }
}

pub struct ProxyRefreshJob {
    subscription_id: i64,
    pool_id: i64,
    started_at: String,
    progress: Mutex<Progress>,
    /// Set when the operator cancels; a download still pending ends at once.
    cancel: watch::Sender<bool>,
    /// The job's outcome, once it has ended.
    finished: watch::Sender<Option<Result<crate::proxy::ProxySubscription, String>>>,
    #[cfg(test)]
    pub(crate) before_merge: crate::job_test::Pause,
    #[cfg(test)]
    pub(crate) merging: crate::job_test::Pause,
}

struct RefreshWorker(Arc<ProxyRefreshJob>);

impl Drop for RefreshWorker {
    fn drop(&mut self) {
        if self.0.is_running() {
            self.0
                .end(Err("proxy subscription refresh interrupted".into()));
        }
    }
}

impl ProxyRefreshJob {
    fn new(subscription_id: i64, pool_id: i64) -> Arc<Self> {
        Arc::new(Self {
            subscription_id,
            pool_id,
            started_at: chrono::Utc::now().to_rfc3339(),
            progress: Progress {
                phase: "downloading",
                ..Default::default()
            }
            .into(),
            cancel: watch::channel(false).0,
            finished: watch::channel(None).0,
            #[cfg(test)]
            before_merge: Default::default(),
            #[cfg(test)]
            merging: Default::default(),
        })
    }

    pub fn snapshot(&self) -> ProxyRefreshSnapshot {
        let progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let (result, error) = match self.finished.borrow().as_ref() {
            Some(Ok(result)) => (Some(result.clone()), None),
            Some(Err(message)) => (None, Some(message.clone())),
            None => (None, None),
        };
        ProxyRefreshSnapshot {
            subscription_id: self.subscription_id,
            pool_id: self.pool_id,
            started_at: self.started_at.clone(),
            phase: progress.phase,
            bytes_done: progress.bytes_done,
            bytes_total: progress.bytes_total,
            result,
            error,
        }
    }

    /// The feed announced its size (0 when it did not).
    pub fn set_bytes_total(&self, total: u64) {
        self.progress.lock().unwrap().bytes_total = total;
    }

    /// Counts a chunk of the feed body as read.
    pub fn add_bytes(&self, count: u64) {
        self.progress.lock().unwrap().bytes_done += count;
    }

    /// The body is in and the nodes are being parsed.
    pub(crate) fn set_parsing(&self) {
        self.progress.lock().unwrap().phase = "parsing";
    }

    /// Once a refresh can write to the store, cancellation must be refused.
    pub(crate) fn try_begin_merge(&self) -> bool {
        let mut progress = self.progress.lock().unwrap();
        if !progress.cancellable() || self.is_cancelled() {
            return false;
        }
        progress.phase = "merging";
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
        if !progress.cancellable() {
            return false;
        }
        // `send_replace` records the flag even when no download is waiting.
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

    fn end(&self, outcome: Result<crate::proxy::ProxySubscription, String>) {
        let mut progress = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        let (phase, outcome) = match outcome {
            Ok(subscription) => ("done", Ok(subscription)),
            Err(_) if progress.cancellable() && self.is_cancelled() => {
                ("cancelled", Err(CANCELLED.to_string()))
            }
            Err(message) => ("failed", Err(message)),
        };
        // A snapshot must see the terminal phase and its outcome together.
        progress.phase = phase;
        self.finished.send_replace(Some(outcome));
    }
}

/// The proxy subscription refresh jobs of this process: the newest job per
/// subscription, running or finished. Progress lives here only — the durable
/// outcome is the stored subscription and its entries.
#[derive(Clone, Default)]
pub struct ProxyRefreshJobs(Arc<Mutex<HashMap<i64, Arc<ProxyRefreshJob>>>>);

impl ProxyRefreshJobs {
    /// The job still running for the subscription, if any.
    pub fn running(&self, subscription_id: i64) -> Option<Arc<ProxyRefreshJob>> {
        self.get(subscription_id).filter(|job| job.is_running())
    }

    /// The newest job of the subscription in this process, running or finished.
    pub fn get(&self, subscription_id: i64) -> Option<Arc<ProxyRefreshJob>> {
        self.0.lock().unwrap().get(&subscription_id).cloned()
    }

    fn claim(&self, job: Arc<ProxyRefreshJob>) -> (Arc<ProxyRefreshJob>, bool) {
        let mut jobs = self.0.lock().unwrap();
        match jobs.entry(job.subscription_id) {
            Entry::Occupied(entry) if entry.get().is_running() => (entry.get().clone(), false),
            entry => {
                entry.insert_entry(job.clone());
                (job, true)
            }
        }
    }

    /// Forgets the subscription's job once the subscription is deleted. A
    /// job still running ends on its own and merges nothing; it only stops
    /// being listed, so a later subscription that reuses the id never shows
    /// the deleted one's outcome.
    pub fn remove(&self, subscription_id: i64) {
        self.0.lock().unwrap().remove(&subscription_id);
    }
}

/// Refresh one due subscription after the scheduler has checked maintenance
/// and site role. Only committed changes need a version bump and a console hint.
pub async fn refresh_scheduled_subscription(
    state: &crate::server::AppState,
    subscription_id: i64,
    client: &reqwest::Client,
) -> Result<bool, String> {
    refresh_scheduled_with_bump(state, subscription_id, client, || {
        state.store.bump_config_version()
    })
    .await
}

async fn refresh_scheduled_with_bump<T, E>(
    state: &crate::server::AppState,
    subscription_id: i64,
    client: &reqwest::Client,
    bump: impl AsyncFnOnce() -> Result<T, E>,
) -> Result<bool, String> {
    let changed = state
        .store
        .refresh_proxy_subscription_inner(
            subscription_id,
            client,
            &state.keys,
            None,
            &state.traffic,
        )
        .await?;
    if changed {
        // The merge is already committed. Never replay it or suppress the
        // local hint because the separate version update failed.
        if bump().await.is_err() {
            eprintln!("scheduled proxy refresh committed but version update failed");
        }
        state.events.publish(&["providers", "routes"]);
    }
    Ok(changed)
}

/// Starts (or joins) the manual refresh of the subscription and returns at
/// once: the feed is fetched and its nodes merged in the background. The job
/// publishes `providers` and `routes` when the merge succeeded — nothing is
/// published when it starts, fails or is cancelled.
pub fn start_refresh(
    state: &crate::server::AppState,
    pool_id: i64,
    subscription_id: i64,
    client: reqwest::Client,
) -> Arc<ProxyRefreshJob> {
    if let Some(job) = state.proxy_refresh_jobs.running(subscription_id) {
        return job;
    }
    start_prepared(
        state,
        ProxyRefreshJob::new(subscription_id, pool_id),
        client,
    )
}

fn start_prepared(
    state: &crate::server::AppState,
    candidate: Arc<ProxyRefreshJob>,
    client: reqwest::Client,
) -> Arc<ProxyRefreshJob> {
    let subscription_id = candidate.subscription_id;
    let (job, created) = state.proxy_refresh_jobs.claim(candidate);
    if !created {
        return job;
    }
    let worker = RefreshWorker(job.clone());
    let task_state = state.clone();
    let activity = state.maintenance().track();
    tokio::spawn(async move {
        let _activity = activity;
        let outcome = task_state
            .store
            .refresh_proxy_subscription(
                subscription_id,
                &client,
                &task_state.keys,
                Some(&worker.0),
                &task_state.traffic,
            )
            .await;
        let merged = outcome.is_ok();
        worker.0.end(outcome);
        if merged {
            task_state.events.publish(&["providers", "routes"]);
        }
    });
    job
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{CANCELLED, ProxyRefreshJob, ProxyRefreshJobs};

    #[tokio::test]
    async fn failed_version_update_still_publishes_once_after_commit() {
        use axum::{Router, routing::get};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::sync::broadcast::error::TryRecvError;

        let downloads = Arc::new(AtomicUsize::new(0));
        let calls = downloads.clone();
        let router = Router::new().route(
            "/",
            get(move || async move {
                calls.fetch_add(1, Ordering::Relaxed);
                "http://127.0.0.1:8001"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("notify.db"))
            .await
            .unwrap();
        let state = crate::server::AppState::for_testing(store.clone()).await;
        let pool = store.create_proxy_pool("Notify", 3, 60).await.unwrap();
        let sub = store
            .create_proxy_subscription(pool.id, &url, "raw", 3600, true)
            .await
            .unwrap();
        let mut receiver = state.events.subscribe();
        let mut attempts = 0;
        let bump = async || {
            assert_eq!(store.proxy_entries(pool.id).await.unwrap().len(), 1);
            assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
            attempts += 1;
            Err::<(), _>(())
        };
        let changed = super::refresh_scheduled_with_bump(&state, sub.id, &client, bump)
            .await
            .unwrap();
        assert!(changed);
        assert_eq!(attempts, 1);
        assert_eq!(downloads.load(Ordering::Relaxed), 1);
        assert_eq!(receiver.try_recv().unwrap(), ["providers", "routes"]);
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
        server.abort();
    }

    fn fresh_job() -> Arc<ProxyRefreshJob> {
        ProxyRefreshJob::new(7, 3)
    }

    #[tokio::test]
    async fn cancellation_and_merge_have_one_winner() {
        let job = fresh_job();
        job.set_parsing();
        let contenders = job.clone();
        let [cancelled, merging] = crate::job_test::race(move |i, barrier| {
            barrier.wait();
            if i == 0 {
                contenders.try_cancel()
            } else {
                contenders.try_begin_merge()
            }
        })
        .await;
        assert_ne!(cancelled, merging);
        assert_eq!(job.is_cancelled(), cancelled);
        assert_eq!(job.snapshot().phase == "merging", merging);
    }

    #[tokio::test]
    async fn manual_refresh_one_fetch() {
        use crate::job_test::{bounded, finished, race, source};

        let dir = tempfile::tempdir().unwrap();
        let state = crate::job_test::state(dir.path()).await;
        let store = &state.store;
        let pool = store.create_proxy_pool("manual", 3, 60).await.unwrap().id;
        let (feed, mut downloads) = source().await;
        let (other_feed, mut independent) = source().await;
        let id = store
            .create_proxy_subscription(pool, &feed, "raw", 600, true)
            .await
            .unwrap()
            .id;
        let other = store
            .create_proxy_subscription(pool, &other_feed, "raw", 600, true)
            .await
            .unwrap()
            .id;
        let mut events = state.events.subscribe();
        let jobs = &state.proxy_refresh_jobs;
        for cancel in [true, false] {
            let callers = state.clone();
            let [a, b] = race(move |_, barrier| {
                let candidate = ProxyRefreshJob::new(id, pool);
                let client = callers.http();
                barrier.wait();
                super::start_prepared(&callers, candidate, client)
            })
            .await;
            assert!(Arc::ptr_eq(&a, &b));
            assert!(Arc::ptr_eq(&a, &jobs.get(id).unwrap()));
            let reply = bounded(downloads.recv()).await.unwrap();
            let parallel = super::start_refresh(&state, pool, other, state.http());
            let _pending = bounded(independent.recv()).await.unwrap();
            assert!(jobs.running(other).unwrap().try_cancel());
            finished(&parallel.finished).await;
            assert_eq!(parallel.snapshot().phase, "cancelled");
            assert!(!a.is_cancelled());
            if cancel {
                assert!(jobs.running(id).unwrap().try_cancel());
                finished(&a.finished).await;
                assert_eq!(a.snapshot().phase, "cancelled");
                assert!(store.proxy_entries(pool).await.unwrap().is_empty());
                assert!(
                    store
                        .proxy_subscription(pool, id)
                        .await
                        .unwrap()
                        .last_refreshed_at
                        .is_none()
                );
            } else {
                reply.send("http://192.0.2.1:8080").unwrap();
                finished(&a.finished).await;
                assert_eq!(a.snapshot().phase, "done");
                assert_eq!(a.snapshot().result.unwrap().last_imported, 1);
                assert_eq!(store.proxy_entries(pool).await.unwrap().len(), 1);
                assert_eq!(
                    bounded(events.recv()).await.unwrap(),
                    ["providers", "routes"]
                );
            }
            assert!(downloads.is_empty());
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn a_job_reports_the_download_bytes_and_the_phases() {
        let job = fresh_job();
        let snapshot = job.snapshot();
        assert_eq!((snapshot.subscription_id, snapshot.pool_id), (7, 3));
        assert_eq!(snapshot.phase, "downloading");
        assert!((snapshot.bytes_done, snapshot.bytes_total) == (0, 0));
        assert!(snapshot.result.is_none() && snapshot.error.is_none());
        assert!(job.is_running());
        assert!(ProxyRefreshJobs::default().running(7).is_none());
        assert!(ProxyRefreshJobs::default().get(7).is_none());

        job.set_bytes_total(900);
        job.add_bytes(300);
        job.add_bytes(600);
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "downloading");
        assert_eq!((snapshot.bytes_done, snapshot.bytes_total), (900, 900));

        job.set_parsing();
        assert_eq!(job.snapshot().phase, "parsing");
        assert!(job.try_begin_merge());
        assert_eq!(job.snapshot().phase, "merging");
        assert!(!job.try_cancel());
        assert!(!job.is_cancelled());
        assert!(job.is_running());
    }

    #[test]
    fn a_cancelled_or_failed_job_keeps_its_reason_and_no_result() {
        let jobs = ProxyRefreshJobs::default();
        let (job, created) = jobs.claim(fresh_job());
        assert!(created);
        assert!(jobs.running(7).is_some());
        assert!(!job.is_cancelled());
        assert!(job.try_cancel());
        assert!(job.is_cancelled());
        // An accepted cancellation wins even if the last read also failed.
        job.end(Err("subscription lookup failed".into()));
        assert!(!job.try_cancel());
        let snapshot = job.snapshot();
        assert_eq!(snapshot.phase, "cancelled");
        assert_eq!(snapshot.error.as_deref(), Some(CANCELLED));
        assert!(snapshot.result.is_none());
        assert!(!job.is_running());
        // The newest finished job stays readable but is no longer running.
        assert!(jobs.running(7).is_none());
        assert!(jobs.get(7).is_some());
        assert!(jobs.running(8).is_none());

        // A later job replaces the finished one.
        let (next, created) = jobs.claim(fresh_job());
        assert!(created);
        assert!(jobs.running(7).is_some());
        next.end(Err("subscription fetch failed: connection failed".into()));
        assert!(!next.try_cancel());
        assert_eq!(jobs.get(7).unwrap().snapshot().phase, "failed");
        assert_eq!(
            jobs.get(7).unwrap().snapshot().error.as_deref(),
            Some("subscription fetch failed: connection failed")
        );
        assert!(jobs.get(7).unwrap().snapshot().result.is_none());

        // A deleted subscription takes its job with it, finished or running.
        jobs.remove(7);
        jobs.remove(8);
        assert!(jobs.get(7).is_none() && jobs.running(7).is_none());
        let (running, created) = jobs.claim(fresh_job());
        assert!(created);
        let worker = super::RefreshWorker(running.clone());
        jobs.remove(7);
        assert!(jobs.get(7).is_none());
        assert!(running.is_running());
        let (replacement, created) = jobs.claim(fresh_job());
        assert!(created && !Arc::ptr_eq(&running, &replacement));
        drop(worker);
        assert_eq!(running.snapshot().phase, "failed");
        assert!(running.snapshot().error.is_some());
        assert!(Arc::ptr_eq(&replacement, &jobs.running(7).unwrap()));
    }
}
