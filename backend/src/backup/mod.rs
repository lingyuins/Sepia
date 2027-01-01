//! Encrypted, authenticated gateway backup archives and SQLite snapshot helpers.
mod remote;
pub(crate) mod snapshot;
#[cfg(test)]
mod snapshot_tests;

use snapshot::{OwnedSnapshot, SnapshotSource};

pub use remote::{
    RemoteInput, RemoteRejected, RemoteSaveError, RemoteStatus, create_remote, delete_remote,
    remote_status, set_remote_enabled, sftp_host_key_fingerprint, update_remote,
};

use aes_gcm::{
    Aes256Gcm, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use argon2::{Algorithm, Argon2, Params, Version};
use chrono::Datelike;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::{
    Connection,
    sqlite::{SqliteConnectOptions, SqliteConnection},
};
use std::sync::{
    Arc, Mutex, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, Write},
    path::{Path, PathBuf},
};
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

/// Archive format 2: the header also carries the gateway's backup settings.
const MAGIC: &[u8; 8] = b"SEPIABK2";
/// Format 1 archives, written before backup settings travelled inside them.
const LEGACY_MAGIC: &[u8; 8] = b"SEPIABK1";
/// Identifies the chunk framing in every chunk's AAD. Format 2 kept it, so a
/// format 1 reader rejects a format 2 archive at the header, never mid-stream.
const CHUNK_MAGIC: &[u8; 8] = b"SEPIABK1";
/// Upper bound for the encrypted settings block.
const SETTINGS_LIMIT: usize = 64 * 1024;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;
const KEY_LEN: usize = 32;
const TAG_LEN: usize = 16;
const CHUNK_LEN: usize = 1024 * 1024;

/// The gateway's backup settings as they travel inside an archive. Each entry
/// is the verbatim content of the data-directory file it restores to.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ArchiveSettings {
    /// `backup-recovery-key.json`: salt and the phrase-derived wrap key,
    /// sealed under the archive's master key.
    pub recovery: Option<Vec<u8>>,
    /// `backup-config.json`: schedule, retention and size cap.
    pub config: Option<Vec<u8>>,
    /// `backup-remote.json`: remote copy destinations, their secrets sealed
    /// under the master key.
    pub remote: Option<Vec<u8>>,
}
#[derive(Clone, PartialEq, Eq)]
pub struct ArchiveMetadata {
    pub bytes: u64,
    pub sha256: String,
    master_key: [u8; KEY_LEN],
    /// `None` for a format 1 archive.
    pub settings: Option<ArchiveSettings>,
}
impl ArchiveMetadata {
    /// The master key the archive carries, for installing it on restore.
    pub fn master_key(&self) -> [u8; KEY_LEN] {
        self.master_key
    }
}
// Never prints the key: metadata can reach logs.
impl std::fmt::Debug for ArchiveMetadata {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArchiveMetadata")
            .field("bytes", &self.bytes)
            .field("sha256", &self.sha256)
            .field("master_key", &"<redacted>")
            .field(
                "settings",
                &self.settings.as_ref().map(|settings| {
                    (
                        settings.recovery.as_ref().map(Vec::len),
                        settings.config.as_ref().map(Vec::len),
                        settings.remote.as_ref().map(Vec::len),
                    )
                }),
            )
            .finish()
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone)]
pub struct BackupConfig {
    pub enabled: bool,
    pub daily_time: String,
    pub include_bodies: bool,
    pub keep_daily: usize,
    pub keep_weekly: usize,
    pub keep_monthly: usize,
    pub max_bytes: u64,
}
impl Default for BackupConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            daily_time: "02:00".into(),
            include_bodies: true,
            keep_daily: 7,
            keep_weekly: 4,
            keep_monthly: 12,
            max_bytes: 10 * 1024 * 1024 * 1024,
        }
    }
}
#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
pub struct BackupRecord {
    pub id: String,
    pub created_at: String,
    pub bytes: u64,
    pub sha256: String,
    pub include_bodies: bool,
    pub verified: bool,
    /// `uploaded` when every enabled destination took the copy, `partial`
    /// when only some did, `failed` when none did or the outcome was never
    /// recorded.
    pub remote: String,
    /// One entry per enabled destination at backup time, in file order.
    #[serde(default)]
    pub remotes: Vec<RemoteResult>,
    pub error: String,
}
impl Default for BackupRecord {
    fn default() -> Self {
        Self {
            id: String::new(),
            created_at: String::new(),
            bytes: 0,
            sha256: String::new(),
            include_bodies: false,
            verified: false,
            remote: "not_configured".into(),
            remotes: Vec::new(),
            error: String::new(),
        }
    }
}
/// The remote uploads and the archive checks running in this process, at
/// most one of each per backup record.
///
/// The record on disk stays the source of truth for each destination's
/// outcome and for whether the archive verified; this only adds what this
/// process is doing right now, which is never persisted.
#[derive(Clone, Default)]
pub struct BackupJobs(Arc<Mutex<JobRegistry>>);

#[derive(Default)]
struct JobRegistry {
    uploads: Vec<BackupJob>,
    checks: Vec<Arc<CheckJob>>,
    /// The manual backups this process ran, oldest first: the one running,
    /// if any, and the newest few that ended.
    creations: Vec<Arc<CreateJob>>,
    /// The remote-copy stages of backups still running in this process; see
    /// [`BackupJobs::copy_stage`].
    copy_stages: usize,
    /// Remote-copy outcomes their record could not be given, by record id:
    /// the record as it ended in memory and why it stayed unwritten. The
    /// listing shows these in place of the stale record for as long as the
    /// process lives; after a restart the record's `pending` entries are
    /// settled as interrupted, whatever the copies did.
    unsaved: BTreeMap<String, UnsavedUpload>,
}

/// A backup's remote-copy outcome that could not be written to its record.
struct UnsavedUpload {
    record: BackupRecord,
    reason: String,
}

/// A running remote-copy stage, counted until it is dropped. It ends with
/// the maintenance guards its task owns, so a refusal those guards cause
/// can name the copies instead of an unnamed transition.
struct CopyStage(Arc<Mutex<JobRegistry>>);

impl Drop for CopyStage {
    fn drop(&mut self) {
        self.0.lock().unwrap().copy_stages -= 1;
    }
}

/// How many ended manual backups stay listed; a running one always does.
const KEPT_CREATIONS: usize = 8;

struct BackupJob {
    record: String,
    destination: String,
    sent: Arc<AtomicU64>,
}

/// The newest check (`verify` or `restore-check`) of one record run by this
/// process, running or finished.
pub struct CheckJob {
    record: String,
    kind: CheckKind,
    started_at: String,
    state: Mutex<CheckState>,
    /// Set by the operator; the decrypt reads it between chunks.
    cancel: Arc<AtomicBool>,
    #[cfg(test)]
    before_decrypt: crate::job_test::Pause,
    #[cfg(test)]
    decrypting: crate::job_test::Pause,
}

struct CheckWorker(Arc<CheckJob>);

impl Drop for CheckWorker {
    fn drop(&mut self) {
        if self.0.is_running() {
            self.0
                .end(CheckPhase::Failed, Err("backup check interrupted".into()));
        }
    }
}

/// Which of the two archive checks a job runs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    Verify,
    RestoreCheck,
}

impl CheckKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Verify => "verify",
            Self::RestoreCheck => "restore-check",
        }
    }
}

/// Where a check has got: fetching a remote-only archive, decrypting it,
/// running the integrity and key checks, or ended.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CheckPhase {
    #[default]
    Downloading,
    Decrypting,
    Checking,
    Done,
    Failed,
    Cancelled,
}

impl CheckPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Decrypting => "decrypting",
            Self::Checking => "checking",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Default)]
struct CheckState {
    phase: CheckPhase,
    /// Archive bytes decrypted so far, and the archive's size; both `0`
    /// outside the decrypt.
    bytes_done: u64,
    bytes_total: u64,
    outcome: Option<Result<serde_json::Value, String>>,
}

/// The sentence a cancelled check ends with, in the place a failure's reason
/// would be.
const CANCELLED: &str = "backup check cancelled";

impl BackupJobs {
    /// Marks `destination` as the one being uploaded for `record` and returns
    /// the counter its attempt fills; any destination tracked before is
    /// dropped, so only the current copy's bytes are reported.
    fn begin(&self, record: &str, destination: &str) -> Arc<AtomicU64> {
        let sent = Arc::new(AtomicU64::new(0));
        let mut jobs = self.0.lock().unwrap();
        jobs.uploads.retain(|job| job.record != record);
        jobs.uploads.push(BackupJob {
            record: record.to_string(),
            destination: destination.to_string(),
            sent: sent.clone(),
        });
        sent
    }

    /// Forgets `record`'s job once its last destination has answered.
    fn finish(&self, record: &str) {
        self.0
            .lock()
            .unwrap()
            .uploads
            .retain(|job| job.record != record);
    }

    /// Whether `record`'s uploads are still running in this process.
    pub fn is_running(&self, record: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .uploads
            .iter()
            .any(|job| job.record == record)
    }

    /// Bytes of the archive read for `destination`'s current attempt; `0`
    /// when that destination is not uploading right now.
    pub fn sent_bytes(&self, record: &str, destination: &str) -> u64 {
        self.0
            .lock()
            .unwrap()
            .uploads
            .iter()
            .find(|job| job.record == record && job.destination == destination)
            .map(|job| job.sent.load(Ordering::Relaxed))
            .unwrap_or(0)
    }

    /// The check of `record` still running in this process.
    pub fn running_check(&self, record: &str) -> Option<Arc<CheckJob>> {
        self.check(record).filter(|job| job.is_running())
    }

    /// The newest check of `record` in this process, running or finished.
    pub fn check(&self, record: &str) -> Option<Arc<CheckJob>> {
        self.0
            .lock()
            .unwrap()
            .checks
            .iter()
            .find(|job| job.record == record)
            .cloned()
    }

    /// Verify and restore preflight share a single slot per record.
    fn claim_check(&self, job: Arc<CheckJob>) -> (Arc<CheckJob>, bool) {
        let mut jobs = self.0.lock().unwrap();
        if let Some(slot) = jobs
            .checks
            .iter_mut()
            .find(|known| known.record == job.record)
        {
            if slot.is_running() {
                return (slot.clone(), false);
            }
            *slot = job.clone();
        } else {
            jobs.checks.push(job.clone());
        }
        (job, true)
    }

    #[cfg(test)]
    fn track_check(&self, job: Arc<CheckJob>) -> Arc<CheckJob> {
        let (job, created) = self.claim_check(job);
        assert!(created);
        job
    }

    /// The manual backups this process ran, oldest first.
    pub fn creations(&self) -> Vec<Arc<CreateJob>> {
        self.0.lock().unwrap().creations.clone()
    }

    /// Tracks `job` as the newest manual backup this process started and
    /// forgets the oldest one beyond [`KEPT_CREATIONS`].
    fn track_create(&self, job: Arc<CreateJob>) -> Arc<CreateJob> {
        let mut jobs = self.0.lock().unwrap();
        jobs.creations.push(job.clone());
        if jobs.creations.len() > KEPT_CREATIONS {
            jobs.creations.remove(0);
        }
        job
    }

    /// Counts a backup's remote-copy stage as running until the returned
    /// stage is dropped.
    fn copy_stage(&self) -> CopyStage {
        self.0.lock().unwrap().copy_stages += 1;
        CopyStage(self.0.clone())
    }

    /// Whether a backup's remote copies are still running in this process.
    pub fn copies_running(&self) -> bool {
        self.0.lock().unwrap().copy_stages > 0
    }

    /// Keeps `record`'s remote-copy outcome, which could not be written to
    /// the record on disk because of `reason`, for the listing to show.
    fn keep_unsaved(&self, record: BackupRecord, reason: String) {
        self.0
            .lock()
            .unwrap()
            .unsaved
            .insert(record.id.clone(), UnsavedUpload { record, reason });
    }

    /// The remote-copy outcomes this process could not write to their
    /// records, in record id order.
    fn unsaved(&self) -> Vec<(BackupRecord, String)> {
        self.0
            .lock()
            .unwrap()
            .unsaved
            .values()
            .map(|kept| (kept.record.clone(), kept.reason.clone()))
            .collect()
    }
}

/// Why a request that could not take the maintenance operation was refused:
/// `message`, the caller's own sentence, unless a backup's remote copies
/// hold the operation — then the sentence naming them, so the operator
/// knows the refusal lifts when the copies finish.
pub fn operation_busy(state: &crate::server::AppState, message: &str) -> String {
    if state.backup_jobs.copies_running() {
        "a backup's remote copies are still in progress; try again once they finish".to_string()
    } else {
        message.to_string()
    }
}

/// A manual backup this process is running or last ran. Its local stage —
/// recovery read, database snapshot, encrypted archive and the record —
/// works off the request; the console follows the job through the status
/// listing, then the remote copies of the record it names. The durable
/// outcome is the record, so nothing of the job is persisted.
pub struct CreateJob {
    started_at: String,
    state: Mutex<CreateState>,
}

/// Where the local stage has got: taking the database snapshot, writing the
/// encrypted archive, or ended.
#[derive(Clone, Copy, Default)]
enum CreatePhase {
    #[default]
    Snapshotting,
    Archiving,
    Done,
    Failed,
}

impl CreatePhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Snapshotting => "snapshotting",
            Self::Archiving => "archiving",
            Self::Done => "done",
            Self::Failed => "failed",
        }
    }
}

#[derive(Default)]
struct CreateState {
    phase: CreatePhase,
    /// The record the backup wrote, once its archive and record exist.
    record_id: Option<String>,
    /// Why no archive exists, once the local stage failed.
    error: Option<String>,
}

impl CreateJob {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            started_at: chrono::Utc::now().to_rfc3339(),
            state: Mutex::new(CreateState::default()),
        })
    }

    fn set_phase(&self, phase: CreatePhase) {
        self.state.lock().unwrap().phase = phase;
    }

    /// Ends the job with the id of the record the backup wrote, or with the
    /// reason no archive exists.
    fn end(&self, phase: CreatePhase, outcome: Result<String, String>) {
        let mut state = self.state.lock().unwrap();
        state.phase = phase;
        match outcome {
            Ok(record_id) => state.record_id = Some(record_id),
            Err(message) => state.error = Some(message),
        }
    }

    /// The job as the status listing and the create endpoint carry it.
    pub fn snapshot(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap();
        serde_json::json!({
            "started_at": self.started_at,
            "phase": state.phase.as_str(),
            "record_id": state.record_id,
            "error": state.error,
        })
    }
}

impl CheckJob {
    /// A check whose archive is already at hand (`archive_bytes`) starts in
    /// the decrypt with the archive's size known; one that must first be
    /// fetched starts in the download.
    fn new(record: &str, kind: CheckKind, archive_bytes: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            record: record.to_string(),
            kind,
            started_at: chrono::Utc::now().to_rfc3339(),
            state: Mutex::new(CheckState {
                phase: if archive_bytes.is_some() {
                    CheckPhase::Decrypting
                } else {
                    CheckPhase::Downloading
                },
                bytes_total: archive_bytes.unwrap_or(0),
                ..CheckState::default()
            }),
            cancel: Arc::new(AtomicBool::new(false)),
            #[cfg(test)]
            before_decrypt: Default::default(),
            #[cfg(test)]
            decrypting: Default::default(),
        })
    }

    fn set_phase(&self, phase: CheckPhase) {
        self.state.lock().unwrap().phase = phase;
    }

    /// Records the decrypt's total and the archive position reached so far.
    fn decrypt_progress(&self, bytes_done: u64, bytes_total: u64) {
        let mut state = self.state.lock().unwrap();
        state.phase = CheckPhase::Decrypting;
        state.bytes_done = bytes_done;
        state.bytes_total = bytes_total;
    }

    fn end(&self, phase: CheckPhase, outcome: Result<serde_json::Value, String>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.phase = phase;
        state.outcome = Some(outcome);
    }

    fn is_running(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .outcome
            .is_none()
    }

    /// Stops the check at the next boundary: before an archive is fetched,
    /// between two decrypted chunks, or before the result is recorded.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Whether the operator asked for the check to stop.
    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// Ends a check the operator cancelled, leaving the record untouched.
    fn end_cancelled(&self) {
        self.end(CheckPhase::Cancelled, Err(CANCELLED.to_string()));
    }

    /// The job as the status listing and the check endpoints carry it.
    pub fn snapshot(&self) -> serde_json::Value {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (result, error) = match &state.outcome {
            Some(Ok(value)) => (value.clone(), serde_json::Value::Null),
            Some(Err(message)) => (
                serde_json::Value::Null,
                serde_json::Value::from(message.as_str()),
            ),
            None => (serde_json::Value::Null, serde_json::Value::Null),
        };
        let decrypting = state.phase == CheckPhase::Decrypting;
        serde_json::json!({
            "started_at": self.started_at,
            "kind": self.kind.as_str(),
            "phase": state.phase.as_str(),
            "bytes_done": if decrypting { state.bytes_done } else { 0 },
            "bytes_total": if decrypting { state.bytes_total } else { 0 },
            "result": result,
            "error": error,
        })
    }
}

/// The records of `directory` as the status endpoint lists them, each
/// remote entry carrying the live `sent_bytes` of its upload and the record
/// the newest check this process ran for it.
pub(crate) fn status_backups(directory: &Path, jobs: &BackupJobs) -> Vec<serde_json::Value> {
    overlay_progress(&list(directory), jobs)
}

/// Puts each record's live upload progress onto its remote entries and its
/// newest check beside it. The persisted `RemoteResult` and record are
/// unchanged; the console reads both off the listing only. An outcome the
/// process could not write to its record stands in for the stale one, with
/// `unsaved` saying why, so the console shows what the copies did.
fn overlay_progress(records: &[BackupRecord], jobs: &BackupJobs) -> Vec<serde_json::Value> {
    let unsaved = jobs.unsaved();
    records
        .iter()
        .map(|record| {
            let kept = unsaved.iter().find(|(kept, _)| kept.id == record.id);
            listing_entry(
                kept.map(|(kept, _)| kept).unwrap_or(record),
                jobs,
                kept.map(|(_, reason)| reason),
            )
        })
        .chain(
            unsaved
                .iter()
                .filter(|(kept, _)| !records.iter().any(|record| record.id == kept.id))
                .map(|(kept, reason)| listing_entry(kept, jobs, Some(reason))),
        )
        .collect()
}

/// One record of the listing: its live upload progress on its remote
/// entries, its newest check beside it and, when the record on disk is
/// stale, why its outcome could not be written.
fn listing_entry(
    record: &BackupRecord,
    jobs: &BackupJobs,
    unsaved: Option<&String>,
) -> serde_json::Value {
    let mut value = serde_json::to_value(record).expect("a backup record serializes");
    for entry in value["remotes"].as_array_mut().into_iter().flatten() {
        let id = entry["id"].as_str().unwrap_or_default();
        let sent = jobs.sent_bytes(&record.id, id);
        entry["sent_bytes"] = serde_json::Value::from(sent);
    }
    value["check"] = jobs
        .check(&record.id)
        .map(|job| job.snapshot())
        .unwrap_or(serde_json::Value::Null);
    value["unsaved"] = serde_json::Value::from(unsaved.map(String::as_str).unwrap_or_default());
    value
}

/// Resolves the uploads a previous process left running: a record still
/// `pending` can never finish, since nothing resumes a copy after a restart.
/// Each destination still pending is recorded as failed and the record gets
/// its final summary; every other record is left alone.
pub fn fail_interrupted_uploads(directory: &Path) {
    for mut record in list(directory) {
        if record.remote != "pending" {
            continue;
        }
        for entry in record.remotes.iter_mut() {
            if entry.remote == "pending" {
                entry.remote = "failed".into();
                entry.code = INTERRUPTED.into();
                entry.error = "upload interrupted by a restart".into();
            }
        }
        let failed: Vec<String> = record
            .remotes
            .iter()
            .filter(|entry| entry.remote != "uploaded")
            .map(|entry| format!("{}: {}", entry.name, entry.error))
            .collect();
        record.remote = match (record.remotes.len(), failed.len()) {
            (_, 0) => "uploaded",
            (total, failed) if failed == total => "failed",
            (_, _) => "partial",
        }
        .into();
        record.error = if failed.is_empty() {
            String::new()
        } else {
            format!("remote upload failed: {}", failed.join("; "))
        };
        if let Err(message) = save_upload_state(directory, &mut record) {
            eprintln!(
                "backup {}: the interrupted copies could not be recorded: {message}",
                record.id
            );
        }
    }
}

/// The failure code of a copy a restart cut off.
const INTERRUPTED: &str = "interrupted";

/// What became of one backup's copy on one remote destination.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RemoteResult {
    pub id: String,
    pub name: String,
    /// `pending`, `uploaded` or `failed`.
    pub remote: String,
    pub attempts: u8,
    /// The failure code the console translates; empty unless `failed`.
    pub code: String,
    pub error: String,
}
#[derive(Debug, serde::Serialize, Default, serde::Deserialize)]
#[serde(default)]
pub struct ScheduleStatus {
    pub last_success_date: String,
    pub last_attempt_date: String,
    pub attempts: u8,
    pub last_error: String,
}

struct Cleanup(Option<PathBuf>);
impl Cleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for Cleanup {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}
fn staging_path(path: &Path) -> Result<(PathBuf, Cleanup), String> {
    let parent = path.parent().ok_or("backup parent unavailable")?;
    fs::create_dir_all(parent).map_err(|_| "backup directory unavailable")?;
    let name = path
        .file_name()
        .ok_or("backup filename invalid")?
        .to_string_lossy();
    for _ in 0..16 {
        let mut random = [0; 16];
        rand::rng().fill_bytes(&mut random);
        let candidate = parent.join(format!(".{name}.{}.tmp", hex::encode(random)));
        if !candidate.exists() {
            return Ok((candidate.clone(), Cleanup(Some(candidate))));
        }
    }
    Err("backup staging filename unavailable".into())
}

/// Runs archive work off the async workers. Encryption, decryption, hashing
/// and the recovery-phrase derivation are synchronous and read or write the
/// whole archive; on a worker thread they would stall inference and streams
/// for as long as a multi-gigabyte archive takes.
pub(super) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => Err(format!("archive task did not finish: {error}")),
    }
}

/// What a decrypt reports its byte progress to: a check job, which may also
/// stop it between chunks, or the import job, which only follows the bytes.
pub trait DecryptWatch: Send + Sync {
    /// The archive position reached so far, against the archive's size.
    fn decrypt_progress(&self, bytes_done: u64, bytes_total: u64);
    /// Whether the decrypt must stop before its next chunk.
    fn decrypt_cancelled(&self) -> bool {
        false
    }
}

impl DecryptWatch for CheckJob {
    fn decrypt_progress(&self, bytes_done: u64, bytes_total: u64) {
        CheckJob::decrypt_progress(self, bytes_done, bytes_total)
    }

    fn decrypt_cancelled(&self) -> bool {
        self.is_cancelled()
    }
}

/// The blocking writer can outlive the async check. Both hold this watcher,
/// whose fields drop in order: remove the output before releasing the slot.
struct CheckOutput {
    _cleanup: Cleanup,
    worker: Option<Arc<CheckWorker>>,
}

impl DecryptWatch for CheckOutput {
    fn decrypt_progress(&self, bytes_done: u64, bytes_total: u64) {
        if let Some(worker) = &self.worker {
            worker.0.decrypt_progress(bytes_done, bytes_total);
            #[cfg(test)]
            tokio::runtime::Handle::current()
                .block_on(crate::job_test::bounded(worker.0.decrypting.wait()));
        }
    }

    fn decrypt_cancelled(&self) -> bool {
        self.worker
            .as_ref()
            .is_some_and(|worker| worker.0.is_cancelled())
    }
}

async fn decrypt_check(
    archive: &Path,
    temp: &Path,
    phrase: &str,
    worker: Option<&Arc<CheckWorker>>,
) -> Result<(ArchiveMetadata, Arc<CheckOutput>), String> {
    let output = Arc::new(CheckOutput {
        _cleanup: Cleanup(Some(temp.to_owned())),
        worker: worker.cloned(),
    });
    #[cfg(test)]
    if let Some(worker) = worker {
        worker.0.before_decrypt.wait().await;
    }
    let metadata = decrypt_on_worker(archive, temp, phrase, Some(output.clone())).await?;
    Ok((metadata, output))
}

/// Decrypts an archive on a blocking thread; see [`blocking`]. A watcher
/// (`watch`) follows the decrypt's progress; a check job can stop it
/// between chunks.
pub(crate) async fn decrypt_on_worker(
    archive: &Path,
    destination: &Path,
    recovery_password: &str,
    watch: Option<Arc<dyn DecryptWatch>>,
) -> Result<ArchiveMetadata, String> {
    let (archive, destination) = (archive.to_path_buf(), destination.to_path_buf());
    let phrase = recovery_password.to_string();
    blocking(move || decrypt_archive_watched(&archive, &destination, &phrase, watch.as_deref()))
        .await
}

/// SHA-256 of a whole file, for the signed payload hash of an upload.
pub(super) fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = File::open(path).map_err(|_| "backup file unavailable")?;
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|_| "backup checksum failed")?;
        if n == 0 {
            return Ok(hex::encode(hash.finalize()));
        }
        hash.update(&buffer[..n]);
    }
}

pub(super) fn private_create(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)
        .map_err(|_| "private backup file could not be created".into())
}
fn kdf(password: &str, salt: &[u8; SALT_LEN]) -> Result<Zeroizing<[u8; KEY_LEN]>, String> {
    if password.trim().is_empty() || password.len() > 4096 {
        return Err("recovery password is invalid".into());
    }
    let params =
        Params::new(19 * 1024, 2, 1, Some(KEY_LEN)).map_err(|_| "backup KDF parameters invalid")?;
    let mut key = Zeroizing::new([0; KEY_LEN]);
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut *key)
        .map_err(|_| "backup key derivation failed")?;
    Ok(key)
}
fn cipher(key: &[u8; KEY_LEN]) -> Aes256Gcm {
    Aes256Gcm::new_from_slice(key).expect("AES-256 key")
}
fn random_nonce() -> [u8; NONCE_LEN] {
    let mut nonce = [0; NONCE_LEN];
    rand::rng().fill_bytes(&mut nonce);
    nonce
}

/// Encrypts a snapshot without the gateway's backup settings; used where no
/// data directory is involved.
pub fn encrypt_archive(
    source: &Path,
    destination: &Path,
    password: &str,
    master_key: &[u8; KEY_LEN],
) -> Result<ArchiveMetadata, String> {
    let mut salt = [0; SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    let wrap_key = kdf(password, &salt)?;
    encrypt_with_key(
        source,
        destination,
        &wrap_key,
        &salt,
        master_key,
        &ArchiveSettings::default(),
    )
}
fn encrypt_with_key(
    source: &Path,
    destination: &Path,
    wrap_key: &[u8; KEY_LEN],
    salt: &[u8; SALT_LEN],
    master_key: &[u8; KEY_LEN],
    settings: &ArchiveSettings,
) -> Result<ArchiveMetadata, String> {
    if destination.exists() {
        return Err("backup destination already exists".into());
    }
    let (staging, mut cleanup) = staging_path(destination)?;
    let mut input = File::open(source).map_err(|_| "snapshot unavailable")?;
    let mut output = private_create(&staging)?;
    let mut data_key = Zeroizing::new([0; KEY_LEN]);
    rand::rng().fill_bytes(&mut *data_key);
    let data_nonce = random_nonce();
    let wrapped = cipher(wrap_key)
        .encrypt(
            Nonce::from_slice(&data_nonce),
            Payload {
                msg: &*data_key,
                aad: b"sepia-backup-data-v1",
            },
        )
        .map_err(|_| "backup data key wrap failed")?;
    let master_nonce = random_nonce();
    let wrapped_master = cipher(&data_key)
        .encrypt(
            Nonce::from_slice(&master_nonce),
            Payload {
                msg: master_key,
                aad: b"sepia-backup-master-v1",
            },
        )
        .map_err(|_| "backup master key wrap failed")?;
    use base64::Engine;
    let settings_json = serde_json::to_vec(&serde_json::json!({
        "recovery": settings.recovery.as_ref().map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
        "config": settings.config.as_ref().map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
        "remote": settings.remote.as_ref().map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes)),
    }))
    .map_err(|_| "backup settings encoding failed")?;
    if settings_json.len() > SETTINGS_LIMIT {
        return Err("backup settings too large".into());
    }
    let settings_nonce = random_nonce();
    let sealed = cipher(&data_key)
        .encrypt(
            Nonce::from_slice(&settings_nonce),
            Payload {
                msg: &settings_json,
                aad: b"sepia-backup-settings-v1",
            },
        )
        .map_err(|_| "backup settings wrap failed")?;
    output
        .write_all(MAGIC)
        .and_then(|_| output.write_all(salt))
        .and_then(|_| output.write_all(&data_nonce))
        .and_then(|_| output.write_all(&wrapped))
        .and_then(|_| output.write_all(&master_nonce))
        .and_then(|_| output.write_all(&wrapped_master))
        .and_then(|_| output.write_all(&settings_nonce))
        .and_then(|_| output.write_all(&(sealed.len() as u32).to_be_bytes()))
        .and_then(|_| output.write_all(&sealed))
        .map_err(|_| "backup header write failed")?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut seq = 0u32;
    let mut buffer = vec![0; CHUNK_LEN];
    loop {
        let n = input
            .read(&mut buffer)
            .map_err(|_| "snapshot read failed")?;
        if n == 0 {
            break;
        }
        if seq == u32::MAX {
            return Err("too many backup chunks".into());
        }
        let iv = random_nonce();
        let mut aad = [0; 12];
        aad[..8].copy_from_slice(CHUNK_MAGIC);
        aad[8..].copy_from_slice(&seq.to_be_bytes());
        let encrypted = cipher(&data_key)
            .encrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: &buffer[..n],
                    aad: &aad,
                },
            )
            .map_err(|_| "backup chunk encryption failed")?;
        output
            .write_all(&(n as u32).to_be_bytes())
            .and_then(|_| output.write_all(&seq.to_be_bytes()))
            .and_then(|_| output.write_all(&iv))
            .and_then(|_| output.write_all(&encrypted))
            .map_err(|_| "backup chunk write failed")?;
        digest.update(&buffer[..n]);
        size += n as u64;
        seq += 1
    }
    let hash = digest.clone().finalize();
    let mut aad = Vec::new();
    aad.extend_from_slice(CHUNK_MAGIC);
    aad.extend_from_slice(&seq.to_be_bytes());
    aad.extend_from_slice(&size.to_be_bytes());
    aad.extend_from_slice(&hash);
    let iv = random_nonce();
    let tag = cipher(&data_key)
        .encrypt(
            Nonce::from_slice(&iv),
            Payload {
                msg: &[],
                aad: &aad,
            },
        )
        .map_err(|_| "backup footer failed")?;
    output
        .write_all(&0u32.to_be_bytes())
        .and_then(|_| output.write_all(&seq.to_be_bytes()))
        .and_then(|_| output.write_all(&iv))
        .and_then(|_| output.write_all(&tag))
        .and_then(|_| output.sync_all())
        .map_err(|_| "backup final write failed")?;
    drop(output);
    let verify = staging.with_extension("verify.db");
    let metadata = decrypt_inner(&staging, &verify, wrap_key, None)?;
    let _ = fs::remove_file(verify);
    if metadata.bytes != size
        || metadata.sha256 != hex::encode(hash)
        || metadata.master_key != *master_key
    {
        return Err("backup verification failed".into());
    }
    fs::rename(&staging, destination).map_err(|_| "backup publish failed")?;
    cleanup.disarm();
    Ok(metadata)
}
pub fn decrypt_archive(
    archive: &Path,
    destination: &Path,
    password: &str,
) -> Result<ArchiveMetadata, String> {
    decrypt_archive_watched(archive, destination, password, None)
}

/// Decrypts an archive, reporting its progress to a watcher and stopping
/// with [`CANCELLED`] when the watcher is a cancelled check; see
/// [`decrypt_archive`] for a decrypt nobody follows.
fn decrypt_archive_watched(
    archive: &Path,
    destination: &Path,
    password: &str,
    watch: Option<&dyn DecryptWatch>,
) -> Result<ArchiveMetadata, String> {
    let mut file = File::open(archive).map_err(|_| "backup archive unavailable")?;
    let mut magic = [0; 8];
    let mut salt = [0; SALT_LEN];
    file.read_exact(&mut magic)
        .and_then(|_| file.read_exact(&mut salt))
        .map_err(|_| "backup header truncated")?;
    if &magic != MAGIC && &magic != LEGACY_MAGIC {
        return Err("backup format unsupported".into());
    }
    let key = kdf(password, &salt)?;
    decrypt_inner(archive, destination, &key, watch)
}

/// Length of one chunk's framing ahead of its ciphertext: the chunk length,
/// the sequence number and the nonce.
const CHUNK_HEADER_LEN: u64 = 20;

fn decrypt_inner(
    archive: &Path,
    destination: &Path,
    wrap_key: &[u8; KEY_LEN],
    watch: Option<&dyn DecryptWatch>,
) -> Result<ArchiveMetadata, String> {
    // Checked before anything is created, so a cancelled check leaves no
    // staging file behind.
    if watch.is_some_and(DecryptWatch::decrypt_cancelled) {
        return Err(CANCELLED.into());
    }
    if destination.exists() {
        return Err("restore destination already exists".into());
    }
    let (staging, mut cleanup) = staging_path(destination)?;
    let mut input = File::open(archive).map_err(|_| "backup unavailable")?;
    let mut magic = [0; 8];
    input
        .read_exact(&mut magic)
        .map_err(|_| "backup truncated")?;
    if &magic != MAGIC && &magic != LEGACY_MAGIC {
        return Err("backup format unsupported".into());
    }
    let mut salt = [0; SALT_LEN];
    let mut data_nonce = [0; NONCE_LEN];
    let mut wrapped = [0; KEY_LEN + TAG_LEN];
    let mut master_nonce = [0; NONCE_LEN];
    let mut wrapped_master = [0; KEY_LEN + TAG_LEN];
    input
        .read_exact(&mut salt)
        .and_then(|_| input.read_exact(&mut data_nonce))
        .and_then(|_| input.read_exact(&mut wrapped))
        .and_then(|_| input.read_exact(&mut master_nonce))
        .and_then(|_| input.read_exact(&mut wrapped_master))
        .map_err(|_| "backup header truncated")?;
    let mut settings_nonce = [0; NONCE_LEN];
    let mut settings_len = [0; 4];
    if &magic == MAGIC {
        input
            .read_exact(&mut settings_nonce)
            .and_then(|_| input.read_exact(&mut settings_len))
            .map_err(|_| "backup header truncated")?;
    }
    let settings_length = u32::from_be_bytes(settings_len) as usize;
    if settings_length > SETTINGS_LIMIT + TAG_LEN {
        return Err("backup settings block invalid".into());
    }
    // The archive position the chunk loop has read up to, reported to the
    // watcher against the archive's size.
    let (total, mut consumed) = match watch {
        Some(watch) => {
            let total = fs::metadata(archive)
                .map_err(|_| "backup unavailable")?
                .len();
            let consumed = input.stream_position().unwrap_or(0);
            watch.decrypt_progress(consumed, total);
            (Some(total), consumed)
        }
        None => (None, 0),
    };
    let data_bytes = cipher(wrap_key)
        .decrypt(
            Nonce::from_slice(&data_nonce),
            Payload {
                msg: &wrapped,
                aad: b"sepia-backup-data-v1",
            },
        )
        .map_err(|_| "wrong recovery password or backup authentication failed")?;
    let data_key: [u8; KEY_LEN] = data_bytes.try_into().map_err(|_| "backup key invalid")?;
    let master_bytes = cipher(&data_key)
        .decrypt(
            Nonce::from_slice(&master_nonce),
            Payload {
                msg: &wrapped_master,
                aad: b"sepia-backup-master-v1",
            },
        )
        .map_err(|_| "backup master key authentication failed")?;
    let master_key: [u8; KEY_LEN] = master_bytes
        .try_into()
        .map_err(|_| "backup master key invalid")?;
    let mut settings = None;
    if &magic == MAGIC {
        let mut sealed = vec![0; settings_length];
        input
            .read_exact(&mut sealed)
            .map_err(|_| "backup header truncated")?;
        let plain = cipher(&data_key)
            .decrypt(
                Nonce::from_slice(&settings_nonce),
                Payload {
                    msg: &sealed,
                    aad: b"sepia-backup-settings-v1",
                },
            )
            .map_err(|_| "backup settings authentication failed")?;
        settings = Some(parse_settings(&plain)?);
    }
    let mut output = private_create(&staging)?;
    let mut digest = Sha256::new();
    let mut size = 0u64;
    let mut expected = 0u32;
    loop {
        if let Some(watch) = watch {
            if watch.decrypt_cancelled() {
                return Err(CANCELLED.into());
            }
            watch.decrypt_progress(consumed, total.unwrap_or(0));
        }
        let mut nbuf = [0; 4];
        let mut sbuf = [0; 4];
        let mut iv = [0; NONCE_LEN];
        input
            .read_exact(&mut nbuf)
            .and_then(|_| input.read_exact(&mut sbuf))
            .and_then(|_| input.read_exact(&mut iv))
            .map_err(|_| "backup truncated")?;
        let n = u32::from_be_bytes(nbuf) as usize;
        let seq = u32::from_be_bytes(sbuf);
        if seq != expected {
            return Err("backup chunk sequence invalid".into());
        }
        if n == 0 {
            let mut tag = [0; TAG_LEN];
            input
                .read_exact(&mut tag)
                .map_err(|_| "backup footer truncated")?;
            let mut aad = Vec::new();
            aad.extend_from_slice(CHUNK_MAGIC);
            aad.extend_from_slice(&seq.to_be_bytes());
            aad.extend_from_slice(&size.to_be_bytes());
            aad.extend_from_slice(&digest.clone().finalize());
            let plain = cipher(&data_key)
                .decrypt(
                    Nonce::from_slice(&iv),
                    Payload {
                        msg: &tag,
                        aad: &aad,
                    },
                )
                .map_err(|_| "backup footer authentication failed")?;
            if !plain.is_empty() {
                return Err("backup footer invalid".into());
            }
            let mut extra = [0; 1];
            if input.read(&mut extra).map_err(|_| "backup read failed")? != 0 {
                return Err("backup trailing data".into());
            }
            break;
        }
        if n > CHUNK_LEN || seq == u32::MAX {
            return Err("backup chunk size invalid".into());
        }
        let mut encrypted = vec![0; n + TAG_LEN];
        input
            .read_exact(&mut encrypted)
            .map_err(|_| "backup chunk truncated")?;
        let mut aad = [0; 12];
        aad[..8].copy_from_slice(CHUNK_MAGIC);
        aad[8..].copy_from_slice(&seq.to_be_bytes());
        let plain = cipher(&data_key)
            .decrypt(
                Nonce::from_slice(&iv),
                Payload {
                    msg: &encrypted,
                    aad: &aad,
                },
            )
            .map_err(|_| "backup chunk authentication failed")?;
        if plain.len() != n {
            return Err("backup chunk length invalid".into());
        }
        output
            .write_all(&plain)
            .map_err(|_| "restore staging write failed")?;
        digest.update(&plain);
        size += n as u64;
        consumed += CHUNK_HEADER_LEN + n as u64 + TAG_LEN as u64;
        expected += 1
    }
    output
        .sync_all()
        .map_err(|_| "restore staging flush failed")?;
    drop(output);
    if destination.exists() {
        return Err("restore destination already exists".into());
    }
    fs::rename(&staging, destination).map_err(|_| "restore publish failed")?;
    cleanup.disarm();
    Ok(ArchiveMetadata {
        bytes: size,
        sha256: hex::encode(digest.finalize()),
        master_key,
        settings,
    })
}

/// Decodes the settings block of a format 2 archive. Only the three known
/// files are accepted, each bounded, so a crafted archive cannot plant an
/// arbitrary file in the data directory.
fn parse_settings(plain: &[u8]) -> Result<ArchiveSettings, String> {
    use base64::Engine;
    let value: serde_json::Value =
        serde_json::from_slice(plain).map_err(|_| "backup settings invalid")?;
    let decode = |key: &str| -> Result<Option<Vec<u8>>, String> {
        match value.get(key) {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(encoded)) => {
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(encoded)
                    .map_err(|_| "backup settings invalid")?;
                if bytes.len() > SETTINGS_LIMIT {
                    return Err("backup settings invalid".into());
                }
                Ok(Some(bytes))
            }
            Some(_) => Err("backup settings invalid".into()),
        }
    };
    Ok(ArchiveSettings {
        recovery: decode("recovery")?,
        config: decode("config")?,
        remote: decode("remote")?,
    })
}

/// Puts the backup's own backup settings in place after its data was restored.
/// An archive without a setting leaves the gateway's current one untouched.
pub fn apply_restore_settings(directory: &Path, settings: &ArchiveSettings) -> Result<(), String> {
    for (path, contents) in [
        (recovery_path(directory), settings.recovery.as_ref()),
        (config_path(directory), settings.config.as_ref()),
        (remote_path(directory), settings.remote.as_ref()),
    ] {
        if let Some(contents) = contents {
            crate::db_settings::write_private_file(&path, contents)?;
        }
    }
    Ok(())
}

/// The backup's master key, staged while a restore runs.
///
/// It is written before the database commit and removed once startup has
/// decided with the database marker whether it is the key in use: installed
/// because the restore committed, or discarded because it never did. Reading
/// it never removes it — a start that cannot reach the database must find
/// it again on the next one.
fn staged_key_path(directory: &Path) -> PathBuf {
    directory.join("restore-staged-master-key")
}
pub fn stage_master_key(directory: &Path, master: [u8; KEY_LEN]) -> Result<(), String> {
    use base64::Engine;
    crate::db_settings::write_private_file(
        &staged_key_path(directory),
        base64::engine::general_purpose::STANDARD
            .encode(master)
            .as_bytes(),
    )
}
pub fn read_staged_master_key(directory: &Path) -> Result<Option<[u8; KEY_LEN]>, String> {
    use base64::Engine;
    let path = staged_key_path(directory);
    let encoded = match fs::read_to_string(&path) {
        Ok(encoded) => encoded,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("staged master key is unreadable".into()),
    };
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|_| "staged master key is invalid".to_string())?;
    decoded
        .try_into()
        .map(Some)
        .map_err(|_| "staged master key has the wrong length".to_string())
}
pub fn clear_staged_master_key(directory: &Path) -> Result<(), String> {
    match fs::remove_file(staged_key_path(directory)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("staged master key could not be removed".into()),
    }
}

/// Work files an interrupted process left in the backup directory: decrypted
/// snapshots and verification copies, an unfinished archive, an abandoned
/// upload. None of them is ever resumed after a restart, and the decrypted
/// ones hold the whole database, so a start removes them.
pub fn remove_interrupted_work(directory: &Path) {
    crate::db_settings::remove_stale_atomic_writes(directory);
    let Ok(entries) = fs::read_dir(directory.join("backups")) else {
        return;
    };
    for entry in entries.flatten() {
        let temporary = entry.file_name().to_str().is_some_and(|name| {
            name.starts_with('.')
                && [
                    ".tmp",
                    ".part",
                    ".restore.db",
                    ".restore-check.db",
                    ".verify.db",
                    ".import-check.db",
                ]
                .iter()
                .any(|suffix| name.ends_with(suffix))
                || is_legacy_verification_copy(name)
        });
        if temporary {
            let _ = fs::remove_file(entry.path());
        }
    }
    let _serial = lock_records();
    recover_unrecorded_archives(directory);
}

// Older archive creation used the staging name with .tmp replaced by .verify.
fn is_legacy_verification_copy(name: &str) -> bool {
    let Some((id, random)) = name
        .strip_prefix('.')
        .and_then(|name| name.strip_suffix(".verify"))
        .and_then(|name| name.split_once(".sepia."))
    else {
        return false;
    };
    validate_id(id).is_ok() && random.len() == 32 && random.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Registers an archive uploaded from another gateway as a local backup.
///
/// The file is decrypted once with the supplied phrase before publication
/// under a fresh id, so an unreadable or foreign archive is rejected before it
/// appears in the list. `watch` follows the validating decrypt's bytes.
pub async fn import_archive(
    directory: &Path,
    upload: &Path,
    recovery_password: &str,
    watch: Option<Arc<dyn DecryptWatch>>,
) -> Result<BackupRecord, String> {
    let mut file = File::open(upload).map_err(|_| "uploaded backup unavailable")?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)
        .map_err(|_| "uploaded backup is too small to be a backup")?;
    if &magic != MAGIC && &magic != LEGACY_MAGIC {
        return Err("the file is not a Sepia backup".into());
    }
    let dir = directory.join("backups");
    crate::private_file::ensure_directory(&dir)
        .map_err(|e| format!("backup directory unavailable: {e}"))?;
    let id = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        hex::encode(rand::random::<[u8; 6]>())
    );
    drop(file);
    let check = dir.join(format!(".{id}.import-check.db"));
    let guard = Cleanup(Some(check.clone()));
    decrypt_on_worker(upload, &check, recovery_password, watch).await?;
    drop(guard);
    let record = BackupRecord {
        id: id.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        bytes: fs::metadata(upload)
            .map_err(|_| "backup archive unavailable")?
            .len(),
        sha256: String::new(),
        include_bodies: true,
        verified: true,
        remote: "not_configured".into(),
        remotes: Vec::new(),
        error: String::new(),
    };
    publish_archive(directory, upload, &record)?;
    Ok(record)
}

fn recovery_path(directory: &Path) -> PathBuf {
    directory.join("backup-recovery-key.json")
}
pub fn recovery_configured(directory: &Path) -> bool {
    recovery_path(directory).is_file()
}
pub(super) fn remote_path(directory: &Path) -> PathBuf {
    directory.join("backup-remote.json")
}
pub fn configure_recovery(
    directory: &Path,
    keys: &crate::KeyStore,
    password: &str,
) -> Result<(), String> {
    let mut salt = [0; SALT_LEN];
    rand::rng().fill_bytes(&mut salt);
    let key = kdf(password, &salt)?;
    let wrapped = keys.encrypt(&hex::encode(*key))?;
    let value = serde_json::json!({"version":1,"salt":hex::encode(salt),"nonce":wrapped.0,"ciphertext":wrapped.1});
    crate::db_settings::write_private_file(
        &recovery_path(directory),
        &serde_json::to_vec(&value).map_err(|_| "backup config encoding failed")?,
    )
}
fn saved_recovery(
    directory: &Path,
    keys: &crate::KeyStore,
) -> Result<[u8; SALT_LEN + KEY_LEN], String> {
    let bytes = fs::read(recovery_path(directory))
        .map_err(|_| "backup recovery password is not configured")?;
    if bytes.len() > 4096 {
        return Err("backup recovery config invalid".into());
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "backup recovery config invalid")?;
    if value["version"].as_u64() != Some(1) {
        return Err("backup recovery version unsupported".into());
    }
    let salt_vec = hex::decode(
        value["salt"]
            .as_str()
            .ok_or("backup recovery config invalid")?,
    )
    .map_err(|_| "backup recovery config invalid")?;
    let salt: [u8; SALT_LEN] = salt_vec
        .try_into()
        .map_err(|_| "backup recovery config invalid")?;
    let clear = keys.decrypt(
        value["nonce"]
            .as_str()
            .ok_or("backup recovery config invalid")?,
        value["ciphertext"]
            .as_str()
            .ok_or("backup recovery config invalid")?,
    )?;
    let key_vec = hex::decode(&*clear).map_err(|_| "backup recovery config invalid")?;
    let key: [u8; KEY_LEN] = key_vec
        .try_into()
        .map_err(|_| "backup recovery config invalid")?;
    let mut result = [0; SALT_LEN + KEY_LEN];
    result[..SALT_LEN].copy_from_slice(&salt);
    result[SALT_LEN..].copy_from_slice(&key);
    Ok(result)
}

/// Format 1 omits all settings; format 2 may omit individual files. Before
/// switching keys, check only the credentials that will stay on this gateway.
/// The schedule itself has no sealed fields.
pub(crate) fn check_retained_settings(
    state: &crate::server::AppState,
    master_key: [u8; KEY_LEN],
    settings: Option<&ArchiveSettings>,
) -> Result<(), String> {
    if master_key == state.keys.backup_master_key() {
        return Ok(());
    }
    fn usable_if_present(path: PathBuf, check: impl FnOnce() -> bool) -> bool {
        match fs::symlink_metadata(path) {
            Ok(metadata) => metadata.is_file() && check(),
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
        }
    }
    let directory = &state.data_directory;
    let keys = crate::KeyStore::from_backup_master(master_key);
    let recovery = settings.is_some_and(|s| s.recovery.is_some())
        || usable_if_present(recovery_path(directory), || {
            saved_recovery(directory, &keys).is_ok()
        });
    // The listing reader hides broken files. Use the strict reader instead,
    // including disabled destinations; opening one here performs no transfer.
    let remotes = settings.is_some_and(|s| s.remote.is_some())
        || usable_if_present(remote_path(directory), || {
            remote::read_remotes(directory).is_ok_and(|stored| {
                stored
                    .iter()
                    .all(|entry| remote::Destination::open(entry, &keys).is_ok())
            })
        });
    let missing = match (recovery, remotes) {
        (true, true) => return Ok(()),
        (false, true) => "recovery phrase",
        (true, false) => "remote destination",
        (false, false) => "recovery phrase and remote destination",
    };
    Err(format!(
        "this backup omits {missing} settings and its master key cannot use the local ones; \
         restore on a fresh gateway and reconfigure the {missing} settings there"
    ))
}

fn schedule_path(directory: &Path) -> PathBuf {
    directory.join("backup-schedule.json")
}
pub fn schedule_status(directory: &Path) -> ScheduleStatus {
    fs::read(schedule_path(directory))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}
fn save_schedule_status(directory: &Path, status: &ScheduleStatus) -> Result<(), String> {
    crate::db_settings::write_private_file(
        &schedule_path(directory),
        &serde_json::to_vec(status).map_err(|_| "backup status encoding failed")?,
    )
}
pub fn scheduler_tick_due(directory: &Path, now: chrono::NaiveDateTime) -> bool {
    scheduled_day_if_due(directory, now).is_some()
}
pub fn scheduled_day_if_due(
    directory: &Path,
    now: chrono::NaiveDateTime,
) -> Option<chrono::NaiveDate> {
    let cfg = config(directory);
    if !cfg.enabled || !recovery_configured(directory) {
        return None;
    }
    let time = chrono::NaiveTime::parse_from_str(&cfg.daily_time, "%H:%M").ok()?;
    if now.time() < time {
        return None;
    }
    let today = now.format("%Y-%m-%d").to_string();
    let status = schedule_status(directory);
    (status.last_success_date != today && status.last_attempt_date != today).then_some(now.date())
}
fn config_path(directory: &Path) -> PathBuf {
    directory.join("backup-config.json")
}
pub fn config(directory: &Path) -> BackupConfig {
    fs::read(config_path(directory))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
pub fn save_config(directory: &Path, value: &BackupConfig) -> Result<(), String> {
    if value.daily_time.len() != 5
        || value.daily_time.as_bytes().get(2) != Some(&b':')
        || value.daily_time[..2].parse::<u8>().unwrap_or(99) > 23
        || value.daily_time[3..].parse::<u8>().unwrap_or(99) > 59
        || !value
            .daily_time
            .bytes()
            .enumerate()
            .all(|(i, b)| i == 2 || b.is_ascii_digit())
    {
        return Err("daily time must be HH:MM".into());
    }
    if value.keep_daily > 366
        || value.keep_weekly > 104
        || value.keep_monthly > 120
        || value.max_bytes < 1024 * 1024
    {
        return Err("backup retention limit invalid".into());
    }
    crate::db_settings::write_private_file(
        &config_path(directory),
        &serde_json::to_vec(value).map_err(|_| "backup config encoding failed")?,
    )
}
fn record_path(directory: &Path, id: &str) -> Result<PathBuf, String> {
    validate_id(id)?;
    Ok(directory.join("backups").join(format!("{id}.json")))
}
pub fn validate_id(id: &str) -> Result<(), String> {
    if id.len() != 29
        || id.as_bytes()[8] != b'T'
        || id.as_bytes()[15] != b'Z'
        || id.as_bytes()[16] != b'-'
        || !id.bytes().enumerate().all(|(i, b)| {
            if i == 8 {
                b == b'T'
            } else if i == 15 {
                b == b'Z'
            } else if i == 16 {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    {
        return Err("backup id invalid".into());
    }
    Ok(())
}
fn write_record(directory: &Path, record: &BackupRecord) -> Result<(), String> {
    write_record_to(&record_path(directory, &record.id)?, record)
}
fn write_record_to(path: &Path, record: &BackupRecord) -> Result<(), String> {
    crate::db_settings::write_private_file(
        path,
        &serde_json::to_vec(record).map_err(|_| "backup record encoding failed")?,
    )
}

/// Prepare both files privately. Only the two renames need to exclude
/// deletion and orphan recovery, never encryption or validation.
fn publish_archive(directory: &Path, staged: &Path, record: &BackupRecord) -> Result<(), String> {
    let json = record_path(directory, &record.id)?;
    let archive = json.with_extension("sepia");
    let (pending, _cleanup) = staging_path(&json)?;
    write_record_to(&pending, record)?;
    let _serial = lock_records();
    if archive.exists() || json.is_file() {
        return Err("backup destination already exists".into());
    }
    fs::rename(staged, &archive).map_err(|_| "backup publish failed")?;
    if let Err(error) = fs::rename(pending, json) {
        fs::remove_file(archive).map_err(|rollback| {
            format!(
                "backup {} record publish failed: {error}; rollback failed: {rollback}",
                record.id
            )
        })?;
        return Err(format!("backup record publish failed: {error}"));
    }
    Ok(())
}

const RECOVERED_RECORD: &str = "backup record was missing; verify this archive before use";

/// A crash between renames can leave the only copy of an archive. Make it
/// visible for verification or deletion without claiming it was verified.
/// Called under lock_records, so an in-flight publication cannot look orphaned.
fn recover_unrecorded_archives(directory: &Path) {
    let Ok(entries) = fs::read_dir(directory.join("backups")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".sepia")) else {
            continue;
        };
        if validate_id(id).is_err()
            || !matches!(entry.path().with_extension("json").symlink_metadata(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let record = BackupRecord {
            id: id.to_owned(),
            created_at: chrono::DateTime::<chrono::Utc>::from(
                metadata.modified().unwrap_or(std::time::UNIX_EPOCH),
            )
            .to_rfc3339(),
            bytes: metadata.len(),
            error: RECOVERED_RECORD.into(),
            ..Default::default()
        };
        if let Err(error) = write_record(directory, &record) {
            eprintln!("backup {id} record recovery failed: {error}");
        }
    }
}

fn read_record(directory: &Path, id: &str) -> Result<BackupRecord, String> {
    let bytes = fs::read(record_path(directory, id)?).map_err(|_| "backup not found")?;
    let record: BackupRecord =
        serde_json::from_slice(&bytes).map_err(|_| "backup record invalid")?;
    if record.id != id {
        return Err("backup record invalid".into());
    }
    Ok(record)
}

/// Serialize record publication with deletion, including the reads that
/// decide what to keep. Never hold this guard across a job or an await.
fn lock_records() -> std::sync::MutexGuard<'static, ()> {
    static RECORDS: Mutex<()> = Mutex::new(());
    RECORDS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn update_record(
    directory: &Path,
    id: &str,
    edit: impl FnOnce(&mut BackupRecord),
) -> Result<BackupRecord, String> {
    let _serial = lock_records();
    let mut latest = read_record(directory, id)?;
    edit(&mut latest);
    write_record(directory, &latest)?;
    Ok(latest)
}

fn save_upload_state(directory: &Path, record: &mut BackupRecord) -> Result<(), String> {
    *record = update_record(directory, &record.id, |latest| {
        latest.remote.clone_from(&record.remote);
        latest.remotes.clone_from(&record.remotes);
        latest.error.clone_from(&record.error);
    })?;
    Ok(())
}

pub fn list(directory: &Path) -> Vec<BackupRecord> {
    let Ok(entries) = fs::read_dir(directory.join("backups")) else {
        return Vec::new();
    };
    let mut out = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if p.extension()?.to_str()? != "json" {
                return None;
            }
            serde_json::from_slice(&fs::read(p).ok()?).ok()
        })
        .collect::<Vec<BackupRecord>>();
    out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    out
}

/// Copies the live SQLite database into `destination`. With
/// `include_bodies` this is `VACUUM INTO`, a whole-file copy. Without it the
/// captured request bodies are never read or written (issue #28): copying
/// them first and dropping them afterwards needed as much temporary space
/// as the whole database. Instead the snapshot gets the shipped schema and
/// every table but `request_bodies`, copied set-at-a-time inside one read
/// transaction on the source.
pub async fn sqlite_snapshot(
    source: &Path,
    destination: &Path,
    include_bodies: bool,
) -> Result<(), String> {
    snapshot::export(
        SnapshotSource::Sqlite(source.to_owned()),
        destination,
        include_bodies,
    )
    .await
}

async fn fill_sqlite(
    source: &Path,
    destination: &OwnedSnapshot,
    include_bodies: bool,
) -> Result<(), String> {
    let uri = destination.uri()?;
    destination.check_empty()?;
    if !include_bodies {
        // Migrate only the filtered copy. VACUUM needs the original zero length.
        let target = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(destination.path())
                    .create_if_missing(false),
            )
            .await
            .map_err(|_| "snapshot database could not be opened")?;
        let migration = async {
            #[cfg(test)]
            destination.checkpoint("migration")?;
            crate::MIGRATIONS
                .run(&target)
                .await
                .map_err(|_| "snapshot schema initialization failed".to_string())
        }
        .await;
        target.close().await;
        migration?;
    }
    let opts = SqliteConnectOptions::new()
        .filename(source)
        .create_if_missing(false)
        .foreign_keys(include_bodies);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(|_| "SQLite source unavailable")?;
    let result = async {
        if include_bodies {
            destination.check_empty()?;
            sqlx::query("VACUUM INTO ?")
                .bind(&uri)
                .execute(&mut conn)
                .await
                .map_err(|_| "consistent SQLite snapshot failed")?;
        } else {
            destination.check_complete()?;
            sqlx::query("ATTACH DATABASE ? AS snapshot")
                .bind(&uri)
                .execute(&mut conn)
                .await
                .map_err(|_| "snapshot attach failed")?;
            let result = copy_without_bodies(&mut conn, destination).await;
            let detached = sqlx::query("DETACH DATABASE snapshot")
                .execute(&mut conn)
                .await;
            result?;
            detached.map_err(|_| "snapshot detach failed")?;
            #[cfg(test)]
            destination.checkpoint("detach")?;
        }
        Ok::<_, String>(())
    }
    .await;
    let close = conn.close().await;
    result?;
    close.map_err(|_| "SQLite source could not be closed".to_string())
}

async fn copy_without_bodies(
    conn: &mut SqliteConnection,
    _destination: &OwnedSnapshot,
) -> Result<(), String> {
    #[cfg(test)]
    _destination.checkpoint("attach")?;
    sqlx::query("BEGIN")
        .execute(&mut *conn)
        .await
        .map_err(|_| "snapshot read failed")?;
    let copy = async {
        #[cfg(test)]
        _destination.checkpoint("copy")?;
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid",
        )
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| e.to_string())?;
        for table in tables.iter().filter(|table| table.as_str() != "request_bodies") {
            let quoted = format!("\"{}\"", table.replace('"', "\"\""));
            for statement in [
                format!("DELETE FROM snapshot.{quoted}"),
                format!("INSERT INTO snapshot.{quoted} SELECT * FROM main.{quoted}"),
            ] {
                sqlx::query(&statement)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        #[cfg(test)]
        _destination.checkpoint("commit")?;
        sqlx::query("COMMIT").execute(&mut *conn).await.map_err(|e| e.to_string())?;
        Ok::<_, String>(())
    }.await;
    if copy.is_err() {
        let _ = sqlx::query("ROLLBACK").execute(&mut *conn).await;
        return Err("consistent SQLite snapshot failed".into());
    }
    Ok(())
}

/// An operator-triggered backup that waits for its local stage. It never
/// touches the schedule bookkeeping, so backing up by hand cannot suppress
/// that day's scheduled run. It returns once the archive exists; remote
/// copies keep running on their own (see [`BackupJobs`]). The console's
/// request does not wait: it starts the backup with [`start_create`].
pub async fn create_backup(
    state: &crate::server::AppState,
    include_bodies: bool,
) -> Result<BackupRecord, String> {
    let guards = acquire_backup_guards(state)?;
    Ok(run_backup(state, include_bodies, guards, None).await?.0)
}

/// Starts a manual backup and returns at once; the local stage runs as a
/// [`CreateJob`] the console follows through the status listing. The
/// maintenance guards are taken here, so a backup, restore or database
/// transition already running is refused now and not in the background, and
/// they stay with this backup until its last copy has landed.
pub fn start_create(
    state: &crate::server::AppState,
    include_bodies: bool,
) -> Result<Arc<CreateJob>, String> {
    let guards = acquire_backup_guards(state)?;
    let job = state.backup_jobs.track_create(CreateJob::new());
    let (task_state, task_job) = (state.clone(), job.clone());
    tokio::spawn(async move {
        // The copies of a finished archive keep running on their own, as
        // they do for a backup the schedule runs.
        match run_backup(&task_state, include_bodies, guards, Some(&task_job)).await {
            Ok((record, _)) => task_job.end(CreatePhase::Done, Ok(record.id)),
            Err(message) => task_job.end(CreatePhase::Failed, Err(message)),
        }
    });
    Ok(job)
}

/// The two maintenance guards a backup holds: from before its recovery read
/// until its last remote copy has landed, or until its local stage failed.
/// No database switch, update or second backup overlaps a running backup.
struct BackupGuards {
    activity: crate::maintenance::Activity,
    operation: crate::maintenance::OperationGuard,
}

fn acquire_backup_guards(state: &crate::server::AppState) -> Result<BackupGuards, String> {
    let activity = state
        .maintenance()
        .try_activity()
        .ok_or("database maintenance in progress")?;
    let operation = state
        .maintenance()
        .try_operation()
        .map_err(|_| operation_busy(state, "backup or database transition active"))?;
    Ok(BackupGuards {
        activity,
        operation,
    })
}

/// Only admitted runs consume the day's attempt. A busy tick can retry,
/// while a failure after admission is retried only tomorrow.
/// It waits for the whole job, the remote copies included: the success date
/// means the day's backup finished, whatever its copies made of it.
pub async fn create_scheduled_backup(
    state: &crate::server::AppState,
) -> Result<BackupRecord, String> {
    create_scheduled_backup_for_day(state, chrono::Local::now().date_naive()).await
}

fn mark_scheduled_success(status: &mut ScheduleStatus, day: String) {
    status.last_success_date = day;
    status.last_error.clear();
}

/// Keep the local date selected by the scheduler across both backup stages.
pub async fn create_scheduled_backup_for_day(
    state: &crate::server::AppState,
    day: chrono::NaiveDate,
) -> Result<BackupRecord, String> {
    let guards = acquire_backup_guards(state)?;
    let day = day.format("%Y-%m-%d").to_string();
    let mut status = schedule_status(&state.data_directory);
    status.last_attempt_date = day.clone();
    status.attempts = status.attempts.saturating_add(1);
    save_schedule_status(&state.data_directory, &status)?;
    let result = match run_backup(
        state,
        config(&state.data_directory).include_bodies,
        guards,
        None,
    )
    .await
    {
        Ok((record, uploads)) => {
            let record = match uploads {
                Some(uploads) => match uploads.await {
                    Ok(record) => record,
                    Err(error) => {
                        eprintln!("backup upload task did not finish: {error}");
                        record
                    }
                },
                None => record,
            };
            mark_scheduled_success(&mut status, day);
            Ok(record)
        }
        Err(message) => {
            status.last_error = message.chars().take(500).collect();
            Err(message)
        }
    };
    if save_schedule_status(&state.data_directory, &status).is_err() {
        eprintln!("scheduled backup result could not be saved");
    }
    result
}

/// Dropping a manual or scheduled waiter must not cancel a running database
/// operation, skip the local record, or release the maintenance guards early.
async fn run_backup(
    state: &crate::server::AppState,
    include_bodies: bool,
    guards: BackupGuards,
    progress: Option<&Arc<CreateJob>>,
) -> Result<(BackupRecord, Option<JoinHandle<BackupRecord>>), String> {
    let state = state.clone();
    let progress = progress.cloned();
    snapshot::finish_owned(async move {
        run_local_backup(&state, include_bodies, guards, progress.as_deref()).await
    })
    .await
}

/// Both guards travel with the blocking reader. Only a completed archive
/// can return a cleanup warning instead of failing before record creation.
async fn archive_snapshot<T: Send + 'static>(
    snapshot: OwnedSnapshot,
    guards: BackupGuards,
    write: impl FnOnce(&Path) -> Result<T, String> + Send + 'static,
) -> Result<(T, BackupGuards, Option<String>), String> {
    blocking(move || {
        let result = snapshot
            .check_complete()
            .and_then(|()| write(snapshot.path()));
        let cleanup = snapshot.remove();
        match (result, cleanup) {
            (Ok(value), cleanup) => Ok((value, guards, cleanup.err())),
            (Err(error), Ok(())) => Err(error),
            (Err(error), Err(cleanup)) => Err(format!("{error}, {cleanup}")),
        }
    })
    .await
}

fn record_local_archive(
    directory: &Path,
    staged: &Path,
    record: &mut BackupRecord,
    warning: Option<String>,
) -> Result<(), String> {
    if let Some(warning) = &warning {
        record.error = format!("archive {} published, {warning}", record.id);
    }
    publish_archive(directory, staged, record)?;
    if warning.is_some() {
        eprintln!("{}", record.error);
        return Err(record.error.clone());
    }
    Ok(())
}

/// Runs one backup in two stages with the guards its caller took (see
/// [`acquire_backup_guards`]). The first — recovery read, snapshot,
/// encryption and the record — is what the caller waits for, and a manual
/// backup's `progress` job is told as it passes from the snapshot to the
/// archive. The second — the copies to every enabled destination and
/// retention — is returned as a task the caller may keep waiting for or
/// leave running: `None` when there is nothing to upload. A local-only
/// backup (no enabled destination) applies retention before returning.
async fn run_local_backup(
    state: &crate::server::AppState,
    include_bodies: bool,
    guards: BackupGuards,
    progress: Option<&CreateJob>,
) -> Result<(BackupRecord, Option<JoinHandle<BackupRecord>>), String> {
    let recovery = {
        let (directory, keys) = (state.data_directory.clone(), state.keys.clone());
        blocking(move || saved_recovery(&directory, &keys)).await?
    };
    let dir = state.data_directory.join("backups");
    crate::private_file::ensure_directory(&dir)
        .map_err(|e| format!("backup directory unavailable: {e}"))?;
    let id = format!(
        "{}-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ"),
        hex::encode(rand::random::<[u8; 6]>())
    );
    let archive = dir.join(format!(".{id}.sepia.tmp"));
    let source = if state.store.pool.kind() == crate::database::DatabaseKind::Sqlite {
        let db_config = crate::db_settings::effective_config(&state.data_directory)?.0;
        let url = crate::db_settings::resolve_url(&db_config, &state.data_directory)?;
        SnapshotSource::Sqlite(crate::db_settings::sqlite_path(&url)?)
    } else {
        SnapshotSource::Store(state.store.clone())
    };
    let snapshot = OwnedSnapshot::reserve(&dir.join(format!(".{id}.snapshot.tmp")))?;
    let snapshot = snapshot.build(source, include_bodies).await?;
    if let Some(progress) = progress {
        progress.set_phase(CreatePhase::Archiving);
    }
    let salt: [u8; SALT_LEN] = recovery[..SALT_LEN].try_into().unwrap();
    let key: [u8; KEY_LEN] = recovery[SALT_LEN..].try_into().unwrap();
    let settings = ArchiveSettings {
        recovery: fs::read(recovery_path(&state.data_directory)).ok(),
        config: fs::read(config_path(&state.data_directory)).ok(),
        remote: fs::read(remote_path(&state.data_directory)).ok(),
    };
    let (metadata, guards, warning) = {
        let archive = archive.clone();
        let master_key = state.keys.backup_master_key();
        archive_snapshot(snapshot, guards, move |path| {
            encrypt_with_key(path, &archive, &key, &salt, &master_key, &settings)
        })
        .await?
    };
    let mut staged = Cleanup(Some(archive.clone()));
    let mut record = BackupRecord {
        id: id.clone(),
        created_at: chrono::Utc::now().to_rfc3339(),
        // The stored archive is what gets downloaded, capped and replicated.
        bytes: fs::metadata(&archive)
            .map_err(|_| "backup archive unavailable")?
            .len(),
        sha256: metadata.sha256,
        include_bodies,
        verified: true,
        remote: "not_configured".into(),
        remotes: Vec::new(),
        error: String::new(),
    };
    let directory = &state.data_directory;
    record_local_archive(directory, &archive, &mut record, warning)?;
    staged.disarm();
    let Ok(destinations) = plan_remote_copies(directory, &mut record) else {
        record.remote = "failed".into();
        record.error = "backup status could not be saved".into();
        return Ok((record, None));
    };
    if destinations.is_empty() {
        run_retention(directory);
        return Ok((record, None));
    }
    // The copies leave the request: the operator gets the archive now and
    // follows the uploads through the status endpoint. The guards move into
    // the task, so a backup still never overlaps a database switch or an
    // update until its last copy has landed.
    let BackupGuards {
        activity,
        operation,
    } = guards;
    let uploads = tokio::spawn(upload_remote_copies(
        state.data_directory.clone(),
        state.keys.clone(),
        state.backup_jobs.clone(),
        destinations,
        record.clone(),
        activity,
        operation,
        state.traffic.clone(),
    ));
    Ok((record, Some(uploads)))
}

/// Prepares the record of a fresh archive for its remote copies: one
/// `pending` entry per enabled destination, saved before any upload starts.
/// An empty list leaves the local record unchanged.
fn plan_remote_copies(
    directory: &Path,
    record: &mut BackupRecord,
) -> Result<Vec<remote::RemoteStored>, String> {
    let destinations: Vec<remote::RemoteStored> = remote::load_remotes(directory)
        .into_iter()
        .filter(|stored| stored.enabled)
        .collect();
    if destinations.is_empty() {
        return Ok(destinations);
    }
    record.remotes = destinations
        .iter()
        .map(|stored| RemoteResult {
            id: stored.id.clone(),
            name: stored.name.clone(),
            remote: "pending".into(),
            attempts: 0,
            code: String::new(),
            error: String::new(),
        })
        .collect();
    record.remote = "pending".into();
    save_upload_state(directory, record)?;
    Ok(destinations)
}

/// The second half of a backup, run off its request: every copy, then
/// retention. It owns the maintenance guards the local stage acquired, so
/// they are released once the last destination has answered; the stage is
/// counted for as long, so the refusals those guards cause name the copies.
#[allow(clippy::too_many_arguments)] // Remote-copy context plus the outbound traffic meter.
async fn upload_remote_copies(
    directory: PathBuf,
    keys: crate::KeyStore,
    jobs: BackupJobs,
    destinations: Vec<remote::RemoteStored>,
    mut record: BackupRecord,
    _activity: crate::maintenance::Activity,
    _operation: crate::maintenance::OperationGuard,
    traffic: crate::traffic::TrafficMeter,
) -> BackupRecord {
    let _copies = jobs.copy_stage();
    if let Err(reason) = record_remote_result(
        &directory,
        &keys,
        &jobs,
        &destinations,
        &mut record,
        &traffic,
    )
    .await
    {
        // The record on disk keeps its `pending` entries: the listing shows
        // the outcome the copies had, with the reason it stayed unwritten.
        eprintln!(
            "backup {}: the remote copy results could not be saved: {reason}",
            record.id
        );
        jobs.keep_unsaved(record.clone(), reason);
    }
    run_retention(&directory);
    jobs.finish(&record.id);
    record
}
/// Starts (or joins) the check of one record and returns at once: the archive
/// is decrypted and inspected in the background and the console follows the
/// job through the status listing. A check already running for the record is
/// returned instead of a second one, whatever its kind or phrase.
pub fn start_check(
    state: &crate::server::AppState,
    id: &str,
    kind: CheckKind,
    recovery_password: &str,
) -> Result<Arc<CheckJob>, String> {
    validate_id(id)?;
    if let Some(job) = state.backup_jobs.running_check(id) {
        return Ok(job);
    }
    let job = prepare_check(&state.data_directory, id, kind)?;
    Ok(start_prepared_check(state, job, recovery_password))
}

fn prepare_check(directory: &Path, id: &str, kind: CheckKind) -> Result<Arc<CheckJob>, String> {
    list(directory)
        .into_iter()
        .find(|record| record.id == id)
        .ok_or("backup not found")?;
    let archive = directory.join("backups").join(format!("{id}.sepia"));
    let archive_bytes = fs::metadata(&archive).ok().map(|meta| meta.len());
    Ok(CheckJob::new(id, kind, archive_bytes))
}

fn start_prepared_check(
    state: &crate::server::AppState,
    job: Arc<CheckJob>,
    recovery_password: &str,
) -> Arc<CheckJob> {
    let (job, created) = state.backup_jobs.claim_check(job);
    if created {
        spawn_check(state, &job, recovery_password);
    }
    job
}

fn spawn_check(
    state: &crate::server::AppState,
    job: &Arc<CheckJob>,
    recovery_password: &str,
) -> JoinHandle<()> {
    let worker = Arc::new(CheckWorker(job.clone()));
    let task_state = state.clone();
    let phrase = recovery_password.to_string();
    tokio::spawn(async move {
        let task_job = &worker.0;
        let id = &task_job.record;
        let outcome = match task_job.kind {
            CheckKind::Verify => {
                verify_archive_checked(&task_state.data_directory, id, &phrase, Some(&worker))
                    .await
                    .map(|record| serde_json::to_value(record).expect("a backup record serializes"))
            }
            CheckKind::RestoreCheck => {
                restore_preflight_checked(&task_state, id, &phrase, Some(&worker)).await
            }
        };
        match outcome {
            Ok(value) => task_job.end(CheckPhase::Done, Ok(value)),
            Err(message) if message == CANCELLED => task_job.end_cancelled(),
            Err(message) => task_job.end(CheckPhase::Failed, Err(message)),
        }
    })
}

pub async fn restore_preflight(
    state: &crate::server::AppState,
    id: &str,
    recovery_password: &str,
) -> Result<serde_json::Value, String> {
    restore_preflight_checked(state, id, recovery_password, None).await
}

/// Decrypts the archive of `id` and runs the checks a restore runs; see
/// [`restore_preflight`]. A check job (`job`) is told how far the check has
/// got and stops it when the operator cancels.
async fn restore_preflight_checked(
    state: &crate::server::AppState,
    id: &str,
    recovery_password: &str,
    worker: Option<&Arc<CheckWorker>>,
) -> Result<serde_json::Value, String> {
    let job = worker.map(|worker| &worker.0);
    let directory = &state.data_directory;
    let record = read_record(directory, id)?;
    let archive = download_remote(directory, &state.keys, id, &record, &state.traffic).await?;
    let original = archive_stamp(&archive)?;
    if let Some(job) = job {
        // A fetch cannot be cut short; a cancel is honoured once it has left
        // a local copy of the archive.
        if job.is_cancelled() {
            return Err(CANCELLED.into());
        }
        job.set_phase(CheckPhase::Decrypting);
    }
    let temp = directory
        .join("backups")
        .join(format!(".{id}.restore-check.db"));
    let (metadata, guard) = decrypt_check(&archive, &temp, recovery_password, worker).await?;
    if let Some(job) = job {
        job.set_phase(CheckPhase::Checking);
    }
    let opts = SqliteConnectOptions::new()
        .filename(&temp)
        .read_only(true)
        .create_if_missing(false);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(|_| "backup snapshot is not SQLite")?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "SQLite integrity check failed")?;
    if integrity != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    let marker = sqlx::query("SELECT nonce,ciphertext FROM keystore_metadata WHERE id=1")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "backup keystore marker missing")?;
    let nonce: String =
        sqlx::Row::try_get(&marker, "nonce").map_err(|_| "backup marker invalid")?;
    let ciphertext: String =
        sqlx::Row::try_get(&marker, "ciphertext").map_err(|_| "backup marker invalid")?;
    let recovered = crate::KeyStore::from_backup_master(metadata.master_key);
    let marker_value = recovered
        .decrypt(&nonce, &ciphertext)
        .map_err(|_| "backup master key does not match DB")?;
    if &*marker_value != "sepia-key-check-v1" {
        return Err("backup master key does not match DB".into());
    }
    conn.close()
        .await
        .map_err(|_| "backup verify close failed")?;
    // The checks a restore runs, so the answer is never "restorable" for an
    // archive the restore endpoint would refuse.
    crate::restore::check_archive_for_restore(state, &temp, &metadata).await?;
    drop(guard);
    if let Some(job) = job
        && job.is_cancelled()
    {
        return Err(CANCELLED.into());
    }
    finish_check(directory, &record, original, CheckKind::RestoreCheck)?;
    Ok(
        serde_json::json!({"id":id,"bytes":metadata.bytes,"sha256":metadata.sha256,"verified":true,"key_compatible":true,"restore_supported":true}),
    )
}
/// Upper bound for a fetched archive whose recorded size is unknown, so a
/// misbehaving remote cannot fill the data volume.
const MAX_REMOTE_ARCHIVE_BYTES: u64 = 64 << 30;

/// Brings the archive of `record` back from the first destination that holds
/// a copy, trying the enabled destinations in file order. A destination the
/// record says did not take the copy is skipped; a record written before
/// per-destination outcomes is tried against every destination.
async fn download_remote(
    directory: &Path,
    keys: &crate::KeyStore,
    id: &str,
    record: &BackupRecord,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<PathBuf, String> {
    let path = directory.join("backups").join(format!("{id}.sepia"));
    if path.exists() {
        return Ok(path);
    }
    let limit = if record.bytes > 0 {
        record.bytes
    } else {
        MAX_REMOTE_ARCHIVE_BYTES
    };
    let mut last_error: Option<String> = None;
    for stored in remote::load_remotes(directory)
        .into_iter()
        .filter(|stored| stored.enabled)
    {
        let took_the_copy = record
            .remotes
            .iter()
            .any(|entry| entry.id == stored.id && entry.remote == "uploaded");
        if !record.remotes.is_empty() && !took_the_copy {
            continue;
        }
        let (staging, mut cleanup) = staging_path(&path)?;
        let fetched = async {
            remote::Destination::open(&stored, keys)?
                .fetch(id, limit, &staging, traffic)
                .await
        }
        .await;
        match fetched {
            Ok(()) => {
                // A clean EOF can still leave a short copy. Keep cleanup
                // armed until a complete archive has been published.
                if record.bytes > 0 {
                    let Ok(metadata) = fs::metadata(&staging) else {
                        last_error = Some("backup staging file size unavailable".into());
                        continue;
                    };
                    if metadata.len() != record.bytes {
                        last_error = Some(format!(
                            "remote backup size mismatch: expected {} bytes, got {}",
                            record.bytes,
                            metadata.len()
                        ));
                        continue;
                    }
                }
                // Retention may have removed the record during the fetch.
                let _serial = lock_records();
                current_generation(directory, record)?;
                if path.is_file() {
                    return Ok(path);
                }
                fs::rename(&staging, &path).map_err(|_| "remote download publish failed")?;
                cleanup.disarm();
                return Ok(path);
            }
            // A destination without the copy is not an error: the next one
            // may hold it.
            Err(failure) if failure.code == remote::RemoteFailureCode::NotFound => {}
            Err(failure) => last_error = Some(failure.detail),
        }
    }
    Err(match last_error {
        Some(detail) => format!("remote backup could not be fetched: {detail}"),
        None => "remote backup not found".to_string(),
    })
}

/// Uploads the archive to every destination `plan_remote_copies` prepared the
/// record for, in file order, and records each outcome as it lands, so the
/// console shows a copy that is still running and one that failed while the
/// others continued. A destination's outcome that cannot be written at once
/// is carried by the final summary; when that cannot be written either, the
/// record on disk stays behind and the reason is returned.
async fn record_remote_result(
    directory: &Path,
    keys: &crate::KeyStore,
    jobs: &BackupJobs,
    destinations: &[remote::RemoteStored],
    record: &mut BackupRecord,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<(), String> {
    let archive = directory
        .join("backups")
        .join(format!("{}.sepia", record.id));
    for (index, stored) in destinations.iter().enumerate() {
        let sent = jobs.begin(&record.id, &stored.id);
        record.remotes[index] = remote::replicate(
            stored,
            keys,
            &record.id,
            &archive,
            record.bytes,
            &sent,
            traffic,
        )
        .await;
        if let Err(message) = save_upload_state(directory, record) {
            eprintln!(
                "backup {}: the outcome of the copy to {} could not be saved: {message}",
                record.id, stored.name
            );
        }
    }
    let failed: Vec<String> = record
        .remotes
        .iter()
        .filter(|entry| entry.remote != "uploaded")
        .map(|entry| format!("{}: {}", entry.name, entry.error))
        .collect();
    record.remote = match (record.remotes.len(), failed.len()) {
        (_, 0) => "uploaded",
        (total, failed) if failed == total => "failed",
        (_, _) => "partial",
    }
    .into();
    record.error = if failed.is_empty() {
        String::new()
    } else {
        format!("remote upload failed: {}", failed.join("; "))
    };
    save_upload_state(directory, record)
}

pub async fn verify_archive(
    directory: &Path,
    id: &str,
    password: &str,
) -> Result<BackupRecord, String> {
    verify_archive_checked(directory, id, password, None).await
}

/// Decrypts the archive of `id` and checks it; see [`verify_archive`]. A
/// check job (`job`) is told how far the check has got and stops it when the
/// operator cancels, before the record is touched.
async fn verify_archive_checked(
    directory: &Path,
    id: &str,
    password: &str,
    worker: Option<&Arc<CheckWorker>>,
) -> Result<BackupRecord, String> {
    let job = worker.map(|worker| &worker.0);
    let record = read_record(directory, id)?;
    let archive = directory.join("backups").join(format!("{id}.sepia"));
    let original = archive_stamp(&archive)?;
    let temp = directory.join("backups").join(format!(".{id}.verify.db"));
    let (metadata, guard) = decrypt_check(&archive, &temp, password, worker).await?;
    if let Some(job) = job {
        job.set_phase(CheckPhase::Checking);
    }
    let opts = SqliteConnectOptions::new()
        .filename(&temp)
        .read_only(true)
        .create_if_missing(false);
    let mut conn = SqliteConnection::connect_with(&opts)
        .await
        .map_err(|_| "backup snapshot is not SQLite")?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "SQLite integrity check failed")?;
    if integrity != "ok" {
        return Err("SQLite integrity check failed".into());
    }
    let marker = sqlx::query("SELECT nonce,ciphertext FROM keystore_metadata WHERE id=1")
        .fetch_one(&mut conn)
        .await
        .map_err(|_| "backup keystore marker missing")?;
    let nonce: String =
        sqlx::Row::try_get(&marker, "nonce").map_err(|_| "backup marker invalid")?;
    let ciphertext: String =
        sqlx::Row::try_get(&marker, "ciphertext").map_err(|_| "backup marker invalid")?;
    let recovered = crate::KeyStore::from_backup_master(metadata.master_key);
    let marker_value = recovered
        .decrypt(&nonce, &ciphertext)
        .map_err(|_| "backup master key does not match DB")?;
    if &*marker_value != "sepia-key-check-v1" {
        return Err("backup master key does not match DB".into());
    }
    conn.close()
        .await
        .map_err(|_| "backup verify close failed")?;
    drop(guard);
    if let Some(job) = job
        && job.is_cancelled()
    {
        return Err(CANCELLED.into());
    }
    finish_check(directory, &record, original, CheckKind::Verify)
}

/// Remote status can change during a check. Only compare the immutable
/// fields and use the latest record for any write under lock_records.
fn current_generation(directory: &Path, initial: &BackupRecord) -> Result<BackupRecord, String> {
    let latest = read_record(directory, &initial.id)?;
    if latest.created_at != initial.created_at
        || latest.bytes != initial.bytes
        || latest.sha256 != initial.sha256
        || latest.include_bodies != initial.include_bodies
    {
        return Err("backup record changed during check".into());
    }
    Ok(latest)
}

#[derive(PartialEq, Eq)]
struct ArchiveStamp {
    bytes: u64,
    modified: std::time::SystemTime,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(not(unix))]
    created: Option<std::time::SystemTime>,
}

fn archive_stamp(path: &Path) -> Result<ArchiveStamp, String> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let metadata = path
        .symlink_metadata()
        .map_err(|_| "backup archive unavailable")?;
    if !metadata.is_file() {
        return Err("backup archive unavailable".into());
    }
    Ok(ArchiveStamp {
        bytes: metadata.len(),
        modified: metadata
            .modified()
            .map_err(|_| "backup archive time unavailable")?,
        #[cfg(unix)]
        identity: (metadata.dev(), metadata.ino()),
        #[cfg(not(unix))]
        created: metadata.created().ok(),
    })
}

fn finish_check(
    directory: &Path,
    initial: &BackupRecord,
    original: ArchiveStamp,
    kind: CheckKind,
) -> Result<BackupRecord, String> {
    let _serial = lock_records();
    let mut latest = current_generation(directory, initial)?;
    let archive = record_path(directory, &initial.id)?.with_extension("sepia");
    if archive_stamp(&archive)? != original {
        return Err("backup archive changed during check".into());
    }
    if kind == CheckKind::Verify {
        latest.verified = true;
        if latest.error == RECOVERED_RECORD {
            latest.error.clear();
        }
        write_record(directory, &latest)?;
    }
    Ok(latest)
}

/// Manual deletion and retention share a lock per backup directory from
/// listing through removal. Drop the registry guard before waiting on the
/// directory lock. Neither caller holds a job mutex while taking it.
fn removal_lock(directory: &Path) -> Arc<Mutex<()>> {
    static LOCKS: Mutex<BTreeMap<PathBuf, Weak<Mutex<()>>>> = Mutex::new(BTreeMap::new());
    let backups = directory.join("backups");
    let key = backups.canonicalize().unwrap_or(backups);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
        return lock;
    }
    locks.retain(|_, lock| lock.strong_count() > 0);
    let lock = Arc::new(Mutex::new(()));
    locks.insert(key, Arc::downgrade(&lock));
    lock
}

pub fn delete(directory: &Path, id: &str) -> Result<(), String> {
    validate_id(id)?;
    let lock = removal_lock(directory);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _serial = lock_records();
    let records = list(directory);
    let rec = records
        .iter()
        .find(|r| r.id == id)
        .ok_or("backup not found")?;
    if rec.verified && records.iter().filter(|r| r.verified).count() <= 2 {
        return Err("last two verified backups are protected".into());
    }
    remove_backup(directory, id)
}

/// Both callers hold the record lock. Keep the record discoverable until
/// the archive is gone, including on a retry after record removal failed.
fn remove_backup(directory: &Path, id: &str) -> Result<(), String> {
    let record = record_path(directory, id)?;
    if let Err(error) = fs::remove_file(record.with_extension("sepia"))
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(format!("backup {id} archive delete failed: {error}"));
    }
    fs::remove_file(record).map_err(|error| format!("backup {id} record delete failed: {error}"))
}

fn run_retention(directory: &Path) {
    if let Err(error) = apply_retention(directory, &config(directory)) {
        eprintln!("backup retention failed: {error}");
    }
}

pub fn apply_retention(directory: &Path, cfg: &BackupConfig) -> Result<(), String> {
    let lock = removal_lock(directory);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _serial = lock_records();
    let records = list(directory);
    // An unverified recovery must not displace a protected verified backup.
    let protected = records
        .iter()
        .take(2)
        .chain(records.iter().filter(|r| r.verified).take(2))
        .map(|r| r.id.clone())
        .collect::<std::collections::HashSet<_>>();
    let mut keep = protected.clone();
    let now = chrono::Utc::now().date_naive();
    let mut weeks = Vec::new();
    let mut months = Vec::new();
    for r in &records {
        if let Ok(t) = chrono::DateTime::parse_from_rfc3339(&r.created_at) {
            let d = t.date_naive();
            let age = (now - d).num_days();
            if age >= 0 && age < cfg.keep_daily as i64 {
                keep.insert(r.id.clone());
            }
            let w = (d.iso_week().year(), d.iso_week().week());
            let m = (d.year(), d.month());
            if !weeks.contains(&w) {
                weeks.push(w)
            }
            if !months.contains(&m) {
                months.push(m)
            }
            if weeks.iter().position(|x| *x == w).unwrap_or(usize::MAX) < cfg.keep_weekly
                || months.iter().position(|x| *x == m).unwrap_or(usize::MAX) < cfg.keep_monthly
            {
                keep.insert(r.id.clone());
            }
        }
    }
    let mut total = records
        .iter()
        .filter(|r| keep.contains(&r.id))
        .map(|r| r.bytes)
        .sum::<u64>();
    for r in records.iter().rev() {
        if total > cfg.max_bytes && keep.contains(&r.id) && !protected.contains(&r.id) {
            total = total.saturating_sub(r.bytes);
            keep.remove(&r.id);
        }
    }
    let mut failures = Vec::new();
    for r in records {
        if !keep.contains(&r.id)
            && let Err(error) = remove_backup(directory, &r.id)
        {
            failures.push(error);
        }
    }
    // Give newly recovered records a chance to be inspected before pruning.
    recover_unrecorded_archives(directory);
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn scheduled_state(path: &Path) -> crate::server::AppState {
        let store = crate::Store::connect(&path.join("sepia.db")).await.unwrap();
        let mut state = crate::server::AppState::for_testing(store).await;
        state.data_directory = path.to_owned();
        save_config(
            path,
            &BackupConfig {
                enabled: true,
                daily_time: "00:00".into(),
                ..Default::default()
            },
        )
        .unwrap();
        state
    }

    #[tokio::test]
    async fn busy_tick_preserves_attempt() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let state = scheduled_state(path).await;
        configure_recovery(path, &state.keys, &uuid::Uuid::new_v4().to_string()).unwrap();
        let now = chrono::Local::now().naive_local();
        let operation = state.maintenance().try_operation().unwrap();
        assert!(create_scheduled_backup(&state).await.is_err());
        assert!(!schedule_path(path).exists());
        assert!(scheduler_tick_due(path, now));
        drop(operation);

        let freeze = state
            .maintenance()
            .enter(std::time::Duration::from_secs(1))
            .await
            .unwrap();
        let previous = ScheduleStatus {
            attempts: 4,
            last_attempt_date: "2001-01-02".into(),
            last_success_date: "2001-01-01".into(),
            last_error: "snapshot failed".into(),
        };
        save_schedule_status(path, &previous).unwrap();
        let before = fs::read(schedule_path(path)).unwrap();
        assert!(create_scheduled_backup(&state).await.is_err());
        assert_eq!(fs::read(schedule_path(path)).unwrap(), before);
        assert!(scheduler_tick_due(path, now));
        drop(freeze);

        create_scheduled_backup(&state).await.unwrap();
        let status = schedule_status(path);
        assert_eq!(status.attempts, 5);
        assert!(status.last_error.is_empty());
        assert!(!scheduler_tick_due(
            path,
            chrono::Local::now().naive_local()
        ));
    }

    #[tokio::test]
    async fn only_started_failures_consume_attempts() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let state = scheduled_state(path).await;
        fs::write(recovery_path(path), []).unwrap();
        fs::create_dir(schedule_path(path)).unwrap();
        assert!(create_scheduled_backup(&state).await.is_err());
        drop(acquire_backup_guards(&state).unwrap());
        fs::remove_dir(schedule_path(path)).unwrap();
        assert!(scheduler_tick_due(path, chrono::Local::now().naive_local()));

        let Err(error) = create_scheduled_backup(&state).await else {
            panic!("invalid recovery configuration was accepted");
        };
        assert_eq!(error, "backup recovery config invalid");
        let status = schedule_status(path);
        assert_eq!(status.last_error, error);
        assert_eq!(status.attempts, 1);
        let day = chrono::NaiveDate::parse_from_str(&status.last_attempt_date, "%Y-%m-%d").unwrap();
        assert!(!scheduler_tick_due(
            path,
            day.and_hms_opt(23, 59, 59).unwrap()
        ));
    }

    #[test]
    fn calendar_day_survives_restart() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let mut status = ScheduleStatus {
            last_attempt_date: "2001-12-31".into(),
            last_error: "previous failure".into(),
            ..Default::default()
        };
        save_schedule_status(path, &status).unwrap();
        status = schedule_status(path);
        let day = status.last_attempt_date.clone();
        mark_scheduled_success(&mut status, day);
        save_schedule_status(path, &status).unwrap();
        let saved = schedule_status(path);
        assert_eq!(saved.last_attempt_date, "2001-12-31");
        assert_eq!(saved.last_success_date, saved.last_attempt_date);
        assert!(saved.last_error.is_empty());
    }

    fn check_record_cleanup(run: impl Fn(&Path, &str, fn(&Path, &str))) {
        fn prune(path: &Path, _: &str) {
            let config = BackupConfig {
                keep_daily: 1,
                keep_weekly: 1,
                keep_monthly: 1,
                ..Default::default()
            };
            apply_retention(path, &config).unwrap();
        }
        for cleanup in [prune as fn(&Path, &str), |path, id| {
            delete(path, id).unwrap()
        }] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path();
            let backups = path.join("backups");
            fs::create_dir(&backups).unwrap();
            let mut ids = Vec::new();
            for year in [2022, 2021, 2020] {
                let record = BackupRecord {
                    id: format!("{year}0101T000000Z-0123456789ab"),
                    created_at: format!("{year}-01-01T00:00:00Z"),
                    verified: true,
                    remote: "uploaded".into(),
                    ..Default::default()
                };
                fs::write(backups.join(format!("{}.sepia", record.id)), b"archive").unwrap();
                write_record(path, &record).unwrap();
                ids.push(record.id);
            }
            let oldest = ids.pop().unwrap();
            run(path, &oldest, cleanup);

            let listed: Vec<_> = list(path).into_iter().map(|r| r.id).collect();
            assert_eq!(listed, ids);
            assert_eq!(fs::read_dir(&backups).unwrap().count(), 2 * ids.len());
            for id in ids {
                for ext in ["json", "sepia"] {
                    assert!(backups.join(format!("{id}.{ext}")).is_file());
                }
            }
        }
    }

    #[test]
    fn failed_record_publication_rolls_back_created_and_imported_archives() {
        for source in [".new.sepia.tmp", ".import-upload.part"] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path();
            let record = BackupRecord {
                id: "20260101T000000Z-0123456789ab".into(),
                ..Default::default()
            };
            let json = record_path(path, &record.id).unwrap();
            let archive = json.with_extension("sepia");
            let staged = path.join("backups").join(source);
            // Block only the final JSON rename, after the archive has landed.
            fs::create_dir_all(&json).unwrap();
            fs::write(&staged, b"archive").unwrap();
            let error = publish_archive(path, &staged, &record).unwrap_err();
            assert!(error.contains("record publish failed"), "{error}");
            assert!(!staged.exists());
            assert!(!archive.exists());
            assert_eq!(fs::read_dir(path.join("backups")).unwrap().count(), 1);

            fs::remove_dir(&json).unwrap();
            fs::write(&staged, b"retry").unwrap();
            publish_archive(path, &staged, &record).unwrap();
            assert_eq!(fs::read(archive).unwrap(), b"retry");
            assert!(read_record(path, &record.id).is_ok());
        }
    }

    #[test]
    fn restart_and_retention_recover_only_unrecorded_archives_as_unverified() {
        for restart in [true, false] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path();
            let backups = path.join("backups");
            fs::create_dir(&backups).unwrap();
            let id = "20260101T000000Z-0123456789ab";
            let archive = backups.join(format!("{id}.sepia"));
            fs::write(&archive, b"archive").unwrap();
            fs::write(backups.join("other.sepia"), b"other").unwrap();
            let existing = backups.join("20260102T000000Z-0123456789ab.json");
            fs::write(&existing, b"unreadable").unwrap();
            fs::write(existing.with_extension("sepia"), b"existing").unwrap();

            if restart {
                remove_interrupted_work(path);
            } else {
                apply_retention(path, &BackupConfig::default()).unwrap();
            }
            let recovered = read_record(path, id).unwrap();
            assert!(!recovered.verified);
            assert!(!recovered.error.is_empty());
            assert_eq!(recovered.bytes, 7);
            assert_eq!(fs::read(archive).unwrap(), b"archive");
            assert_eq!(fs::read(existing).unwrap(), b"unreadable");
            assert!(!backups.join("other.json").exists());
            delete(path, id).unwrap();
            assert!(list(path).is_empty());
        }
    }

    #[test]
    fn recovering_an_archive_does_not_displace_the_last_two_verified_backups() {
        check_record_cleanup(|path, id, cleanup| {
            cleanup(path, id);
            let archive = record_path(path, id).unwrap().with_extension("sepia");
            fs::write(archive, b"orphan").unwrap();
            remove_interrupted_work(path);
            let cfg = BackupConfig {
                max_bytes: 0,
                ..Default::default()
            };
            apply_retention(path, &cfg).unwrap();
            assert_eq!(list(path).iter().filter(|r| r.verified).count(), 2);
            delete(path, id).unwrap();
        });
    }

    #[test]
    fn failed_archive_removal_preserves_the_record_until_retry() {
        check_record_cleanup(|path, id, cleanup| {
            let archive = record_path(path, id).unwrap().with_extension("sepia");
            fs::remove_file(&archive).unwrap();
            // A directory makes remove_file fail even when running as root.
            fs::create_dir(&archive).unwrap();
            let cfg = BackupConfig {
                keep_daily: 0,
                keep_weekly: 0,
                keep_monthly: 0,
                ..Default::default()
            };
            assert!(apply_retention(path, &cfg).unwrap_err().contains(id));
            assert!(read_record(path, id).is_ok());
            assert!(delete(path, id).unwrap_err().contains(id));
            assert!(read_record(path, id).is_ok());
            fs::remove_dir(&archive).unwrap();
            fs::write(&archive, b"archive").unwrap();
            cleanup(path, id);
        });
    }

    #[test]
    fn record_removal_failure_is_reported_and_retryable() {
        check_record_cleanup(|path, id, cleanup| {
            let record = read_record(path, id).unwrap();
            let file = record_path(path, id).unwrap();
            fs::remove_file(&file).unwrap();
            fs::create_dir(&file).unwrap();
            let error = remove_backup(path, id).unwrap_err();
            assert!(error.contains("record delete failed"));
            assert!(!file.with_extension("sepia").exists());
            fs::remove_dir(&file).unwrap();
            write_record(path, &record).unwrap();
            cleanup(path, id);
        });
    }

    #[test]
    fn a_check_finishing_after_delete_or_retention_does_not_recreate_the_record() {
        check_record_cleanup(|path, id, cleanup| {
            let initial = read_record(path, id).unwrap();
            let json = record_path(path, id).unwrap();
            let original = archive_stamp(&json.with_extension("sepia")).unwrap();
            cleanup(path, id);
            assert!(finish_check(path, &initial, original, CheckKind::Verify).is_err());
            assert!(!json.exists());
        });
    }

    #[test]
    fn check_completion_rejects_missing_or_replaced_archives_and_records() {
        for kind in [CheckKind::Verify, CheckKind::RestoreCheck] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path();
            let initial = BackupRecord {
                id: "20260101T000000Z-0123456789ab".into(),
                ..Default::default()
            };
            write_record(path, &initial).unwrap();
            let archive = record_path(path, &initial.id)
                .unwrap()
                .with_extension("sepia");
            fs::write(&archive, b"archive").unwrap();
            let missing = archive_stamp(&archive).unwrap();
            let replaced = archive_stamp(&archive).unwrap();
            fs::remove_file(&archive).unwrap();
            assert!(finish_check(path, &initial, missing, kind).is_err());
            fs::write(&archive, b"replacement").unwrap();
            assert!(finish_check(path, &initial, replaced, kind).is_err());

            let stamp = archive_stamp(&archive).unwrap();
            let mut newer = initial.clone();
            newer.created_at = "2026-01-02T00:00:00Z".into();
            write_record(path, &newer).unwrap();
            assert!(finish_check(path, &initial, stamp, kind).is_err());
            assert!(!read_record(path, &initial.id).unwrap().verified);
        }
    }

    #[test]
    fn cleanup_before_update_does_not_recreate_the_record() {
        check_record_cleanup(|path, id, cleanup| {
            let mut stale = read_record(path, id).unwrap();
            cleanup(path, id);
            assert_eq!(
                save_upload_state(path, &mut stale).unwrap_err(),
                "backup not found"
            );
        });
    }

    #[test]
    fn cleanup_during_update_waits_for_publication() {
        use std::{sync::mpsc, thread, time::Duration};

        check_record_cleanup(|path, id, cleanup| {
            thread::scope(|scope| {
                let (started, ready) = mpsc::channel();
                let (finished, done) = mpsc::channel();
                update_record(path, id, |record| {
                    record.verified = true;
                    scope.spawn(move || {
                        started.send(()).unwrap();
                        cleanup(path, id);
                        let _ = finished.send(());
                    });
                    ready.recv().unwrap();
                    // Give an unlocked cleaner time to remove both files before publication.
                    let _ = done.recv_timeout(Duration::from_millis(200));
                })
                .unwrap();
            });
        });
    }

    #[test]
    fn reading_the_staged_key_keeps_it_until_it_is_cleared() {
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(read_staged_master_key(directory.path()).unwrap(), None);
        stage_master_key(directory.path(), [5; KEY_LEN]).unwrap();
        for _ in 0..2 {
            assert_eq!(
                read_staged_master_key(directory.path()).unwrap(),
                Some([5; KEY_LEN]),
                "reading must not consume the key a later start still needs"
            );
        }
        clear_staged_master_key(directory.path()).unwrap();
        assert_eq!(read_staged_master_key(directory.path()).unwrap(), None);
    }

    #[test]
    fn restart_removes_only_stale_known_atomic_writes_even_without_backups() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let stale = |name: &str| {
            let file = File::create(root.join(name)).unwrap();
            file.set_modified(old).unwrap();
        };
        let targets = [
            "backup-config.json",
            "backup-remote.json",
            "backup-recovery-key.json",
            "backup-schedule.json",
            "bootstrap-token",
            "restore-staged-master-key",
            "restore-transition.json",
            "database-config.json",
            "database-transition.json",
            "development-master-key",
            "master-key",
        ];
        for target in targets {
            stale(target);
            stale(&format!(".{target}.0123456789abcdef.tmp"));
        }
        let unrelated = [
            ".other.json.0123456789abcdef.tmp",
            ".bootstrap-token.extra.0123456789abcdef.tmp",
            ".backup-config.json.0123456789abcdeg.tmp",
            ".backup-config.json.0123456789abcde.tmp",
            ".backup-config.json.extra.0123456789abcdef.tmp",
            "backup-config.json.0123456789abcdef.tmp",
        ];
        for name in unrelated {
            stale(name);
        }
        let fresh = root.join(".backup-config.json.aaaaaaaaaaaaaaaa.tmp");
        fs::write(&fresh, b"in progress").unwrap();
        let fresh_bootstrap = root.join(".bootstrap-token.aaaaaaaaaaaaaaaa.tmp");
        fs::write(&fresh_bootstrap, b"in progress").unwrap();
        let folder = root.join(".backup-remote.json.aaaaaaaaaaaaaaaa.tmp");
        fs::create_dir(&folder).unwrap();

        remove_interrupted_work(root);
        remove_interrupted_work(root);
        for target in targets {
            assert!(
                !root
                    .join(format!(".{target}.0123456789abcdef.tmp"))
                    .exists()
            );
            assert!(root.join(target).is_file());
        }
        for name in unrelated {
            assert!(root.join(name).is_file());
        }
        assert_eq!(fs::read(fresh).unwrap(), b"in progress");
        assert_eq!(fs::read(fresh_bootstrap).unwrap(), b"in progress");
        assert!(folder.is_dir());
    }

    #[test]
    fn interrupted_work_is_removed_and_records_are_kept() {
        let directory = tempfile::tempdir().unwrap();
        let backups = directory.path().join("backups");
        fs::create_dir_all(&backups).unwrap();
        let id = "20260101T000000Z-0123456789ab";
        let (staging, _cleanup) = staging_path(&backups.join(format!("{id}.sepia"))).unwrap();
        for path in [
            staging.with_extension("verify"),
            staging.with_extension("verify.db"),
            staging,
        ] {
            fs::write(path, b"work").unwrap();
        }
        for name in [
            ".20260101T000000Z-0123456789ab.restore.db",
            ".20260101T000000Z-0123456789ab.restore-check.db",
            ".20260101T000000Z-0123456789ab.verify.db",
            ".20260101T000000Z-0123456789ab.import-check.db",
            ".20260101T000000Z-0123456789ab.snapshot.tmp",
            ".upload-0123456789abcdef0123456789abcdef.part",
        ] {
            fs::write(backups.join(name), b"work").unwrap();
        }
        let kept = [
            format!("{id}.json"),
            format!("{id}.sepia"),
            ".notes.verify".to_string(),
            ".invalid.sepia.0123456789abcdef0123456789abcdef.verify".to_string(),
            format!(".{id}.sepia.0123456789abcdef.verify"),
            format!(".{id}.sepia.0123456789abcdef0123456789abcdeg.verify"),
        ];
        for name in &kept {
            fs::write(backups.join(name), b"kept").unwrap();
        }

        for _ in 0..2 {
            remove_interrupted_work(directory.path());
            assert_eq!(fs::read_dir(&backups).unwrap().count(), kept.len());
            for name in &kept {
                assert_eq!(fs::read(backups.join(name)).unwrap(), b"kept");
            }
        }
        fs::remove_dir_all(directory.path()).unwrap();
        remove_interrupted_work(directory.path());
    }

    fn remote_entry(id: &str, remote: &str) -> RemoteResult {
        RemoteResult {
            id: id.into(),
            name: id.to_uppercase(),
            remote: remote.into(),
            attempts: 1,
            code: String::new(),
            error: String::new(),
        }
    }

    #[test]
    fn the_status_listing_reports_the_bytes_of_a_running_upload_only() {
        let jobs = BackupJobs::default();
        let running = BackupRecord {
            id: "20260101T000000Z-0123456789ab".into(),
            bytes: 4096,
            remote: "pending".into(),
            remotes: vec![
                remote_entry("nas", "uploaded"),
                remote_entry("cloud", "pending"),
            ],
            ..BackupRecord::default()
        };
        let settled = BackupRecord {
            id: "20260102T000000Z-0123456789ab".into(),
            remote: "uploaded".into(),
            remotes: vec![remote_entry("cloud", "uploaded")],
            ..BackupRecord::default()
        };
        let listed = overlay_progress(&[settled.clone(), running.clone()], &jobs);
        assert_eq!(
            listed[1]["remotes"][1]["sent_bytes"], 0,
            "no job reports nothing"
        );
        assert_eq!(listed[1]["remotes"][1]["remote"], "pending");
        assert!(!jobs.is_running(&running.id));

        let sent = jobs.begin(&running.id, "cloud");
        sent.store(1000, Ordering::Relaxed);
        let listed = overlay_progress(&[settled.clone(), running.clone()], &jobs);
        assert_eq!(
            listed[0]["remotes"][0]["sent_bytes"], 0,
            "another record is not uploading"
        );
        assert_eq!(
            listed[1]["remotes"][0]["sent_bytes"], 0,
            "an earlier destination is not the one uploading"
        );
        assert_eq!(listed[1]["remotes"][1]["sent_bytes"], 1000);
        assert!(jobs.is_running(&running.id));
        assert!(!jobs.is_running(&settled.id));

        // A retry restarts the count on the same counter.
        sent.store(0, Ordering::Relaxed);
        assert_eq!(jobs.sent_bytes(&running.id, "cloud"), 0);

        jobs.finish(&running.id);
        assert!(!jobs.is_running(&running.id));
        assert_eq!(jobs.sent_bytes(&running.id, "cloud"), 0);
    }

    #[test]
    fn uploads_interrupted_by_a_restart_are_settled_as_failed_on_start() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("backups")).unwrap();
        let id = "20260101T000000Z-0123456789ab";
        let pending = BackupRecord {
            id: id.into(),
            created_at: "2026-01-01T00:00:00+00:00".into(),
            remote: "pending".into(),
            remotes: vec![
                remote_entry("nas", "uploaded"),
                remote_entry("cloud", "pending"),
            ],
            ..BackupRecord::default()
        };
        write_record(directory.path(), &pending).unwrap();
        write_record(
            directory.path(),
            &BackupRecord {
                id: "20260102T000000Z-0123456789ab".into(),
                created_at: "2026-01-02T00:00:00+00:00".into(),
                remote: "uploaded".into(),
                remotes: vec![remote_entry("cloud", "uploaded")],
                ..BackupRecord::default()
            },
        )
        .unwrap();

        fail_interrupted_uploads(directory.path());

        let records = list(directory.path());
        let settled = records.iter().find(|record| record.id != id).unwrap();
        assert_eq!(settled.remote, "uploaded");
        assert_eq!(settled.error, "");
        let record = records.iter().find(|record| record.id == id).unwrap();
        assert_eq!(record.remotes[0].remote, "uploaded");
        assert_eq!(record.remotes[1].remote, "failed");
        assert_eq!(record.remotes[1].code, "interrupted");
        assert_eq!(record.remotes[1].error, "upload interrupted by a restart");
        assert_eq!(record.remote, "partial");
        assert_eq!(
            record.error,
            "remote upload failed: CLOUD: upload interrupted by a restart"
        );

        // A record whose copies were all still running has none to report
        // but the interrupted ones.
        let mut all_pending = record.clone();
        all_pending.remote = "pending".into();
        all_pending.remotes = vec![
            remote_entry("nas", "pending"),
            remote_entry("cloud", "pending"),
        ];
        all_pending.error.clear();
        write_record(directory.path(), &all_pending).unwrap();
        fail_interrupted_uploads(directory.path());
        let record = list(directory.path())
            .into_iter()
            .find(|record| record.id == id)
            .unwrap();
        assert_eq!(record.remote, "failed");
        assert_eq!(
            record.error,
            "remote upload failed: NAS: upload interrupted by a restart; CLOUD: upload interrupted by a restart"
        );
    }

    #[test]
    fn archive_roundtrip_and_rejects_wrong_password_truncation_and_tampering() {
        let d = tempfile::tempdir().unwrap();
        let source = d.path().join("source");
        let archive = d.path().join("backup");
        let output = d.path().join("out");
        let data = vec![42; CHUNK_LEN + 17];
        fs::write(&source, &data).unwrap();
        let master = [9; KEY_LEN];
        let made = encrypt_archive(&source, &archive, "recovery phrase", &master).unwrap();
        let got = decrypt_archive(&archive, &output, "recovery phrase").unwrap();
        assert_eq!(made, got);
        assert_eq!(fs::read(output).unwrap(), data);
        let wrong = d.path().join("wrong");
        assert!(decrypt_archive(&archive, &wrong, "wrong phrase").is_err());
        assert!(!wrong.exists());
        let bad = d.path().join("bad");
        let mut b = fs::read(&archive).unwrap();
        let i = b.len() - 1;
        b[i] ^= 1;
        fs::write(&bad, b).unwrap();
        assert!(decrypt_archive(&bad, &d.path().join("bad-out"), "recovery phrase").is_err());
        let trunc = d.path().join("trunc");
        let mut b = fs::read(&archive).unwrap();
        b.truncate(b.len() - 5);
        fs::write(&trunc, b).unwrap();
        assert!(decrypt_archive(&trunc, &d.path().join("trunc-out"), "recovery phrase").is_err());
    }

    async fn wait_for_check(job: &CheckJob) {
        crate::job_test::bounded(async {
            while job.is_running() {
                tokio::task::yield_now().await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn aborted_check_holds_slot_until_decrypt_cleanup() {
        use crate::job_test::bounded;
        use CheckKind::{RestoreCheck, Verify};

        let dir = tempfile::tempdir().unwrap();
        let state = crate::job_test::state(dir.path()).await;
        let backups = dir.path().join("backups");
        fs::create_dir(&backups).unwrap();
        let id = "20260101T000000Z-0123456789ab";
        let record = BackupRecord {
            id: id.into(),
            ..Default::default()
        };
        write_record(dir.path(), &record).unwrap();
        let source = dir.path().join("source");
        fs::write(&source, [42; 16]).unwrap();
        let archive = backups.join(format!("{id}.sepia"));
        let phrase = hex::encode(rand::random::<[u8; 16]>());
        encrypt_archive(&source, &archive, &phrase, &[9; KEY_LEN]).unwrap();

        let first = state
            .backup_jobs
            .track_check(prepare_check(dir.path(), id, Verify).unwrap());
        let (writing, resume) = first.decrypting.arm();
        let task = spawn_check(&state, &first, &phrase);
        bounded(writing).await.unwrap();
        task.abort();
        assert!(bounded(task).await.unwrap_err().is_cancelled());
        let joined = start_check(&state, id, RestoreCheck, &phrase).unwrap();
        assert!(Arc::ptr_eq(&joined, &first));
        resume.send(()).unwrap();
        wait_for_check(&first).await;
        assert_eq!(first.snapshot()["phase"], "failed");
        assert_eq!(first.snapshot()["error"], "backup check interrupted");
        assert!(!backups.join(format!(".{id}.verify.db")).exists());

        let next = prepare_check(dir.path(), id, RestoreCheck).unwrap();
        let (writing, resume) = next.decrypting.arm();
        let next = start_prepared_check(&state, next, &phrase);
        assert!(!Arc::ptr_eq(&next, &first));
        bounded(writing).await.unwrap();
        next.cancel();
        resume.send(()).unwrap();
        wait_for_check(&next).await;
        assert_eq!(next.snapshot()["phase"], "cancelled");
        assert!(!backups.join(format!(".{id}.restore-check.db")).exists());
        assert_eq!(fs::read_dir(&backups).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn check_claim_shared_by_kind() {
        use crate::job_test::{bounded, race};
        use CheckKind::{RestoreCheck, Verify};

        let dir = tempfile::tempdir().unwrap();
        let state = crate::job_test::state(dir.path()).await;
        let backups = dir.path().join("backups");
        fs::create_dir(&backups).unwrap();
        let first = "20260101T000000Z-0123456789ab";
        let second = "20260102T000000Z-0123456789ab";
        for id in [first, second] {
            let record = BackupRecord {
                id: id.into(),
                ..Default::default()
            };
            write_record(dir.path(), &record).unwrap();
            // An empty archive fails at the header, before any key derivation.
            File::create(backups.join(format!("{id}.sepia"))).unwrap();
        }

        for requests in [
            [(first, Verify), (first, Verify)],
            [(first, RestoreCheck), (first, RestoreCheck)],
            [(first, Verify), (first, RestoreCheck)],
            [(first, Verify), (second, RestoreCheck)],
        ] {
            let callers = state.clone();
            let results = race(move |i, barrier| {
                let (id, kind) = requests[i];
                let candidate = prepare_check(&callers.data_directory, id, kind);
                barrier.wait();
                let candidate = candidate.unwrap();
                let (entered, release) = candidate.before_decrypt.arm();
                let answer = start_prepared_check(&callers, candidate.clone(), Default::default());
                (answer, candidate, entered, release)
            })
            .await;
            let same_record = requests[0].0 == requests[1].0;
            assert_eq!(Arc::ptr_eq(&results[0].0, &results[1].0), same_record);
            let mut workers = Vec::new();
            for (answer, candidate, entered, release) in results {
                let id = &answer.record;
                let visible = state.backup_jobs.running_check(id).unwrap();
                assert!(Arc::ptr_eq(&answer, &visible));
                assert_eq!(answer.snapshot()["kind"], visible.kind.as_str());
                if Arc::ptr_eq(&candidate, &answer) {
                    bounded(entered).await.unwrap();
                    // Stand in for a partial output. The real cleanup guard must remove it.
                    let path = backups.join(format!(".{id}.{}.db", answer.kind.as_str()));
                    File::create_new(&path).unwrap();
                    workers.push((answer, path, release));
                } else {
                    drop(candidate);
                    assert!(bounded(entered).await.is_err());
                }
            }
            assert_eq!(workers.len(), if same_record { 1 } else { 2 });
            state.backup_jobs.running_check(first).unwrap().cancel();
            for (job, path, release) in workers {
                assert_eq!(job.is_cancelled(), job.record == first);
                release.send(()).unwrap();
                wait_for_check(&job).await;
                assert_eq!(job.snapshot()["phase"], "failed");
                assert_eq!(job.snapshot()["error"], "backup header truncated");
                assert!(!path.exists());
            }
        }
    }

    #[test]
    fn the_status_listing_carries_the_newest_check_of_a_record_only() {
        let jobs = BackupJobs::default();
        let checked = BackupRecord {
            id: "20260101T000000Z-0123456789ab".into(),
            ..BackupRecord::default()
        };
        let untouched = BackupRecord {
            id: "20260102T000000Z-0123456789ab".into(),
            ..BackupRecord::default()
        };
        let listing =
            |jobs: &BackupJobs| overlay_progress(&[checked.clone(), untouched.clone()], jobs);
        assert_eq!(
            listing(&jobs)[0]["check"],
            serde_json::Value::Null,
            "this process ran no check for the record"
        );

        let job = jobs.track_check(CheckJob::new(&checked.id, CheckKind::Verify, Some(4000)));
        let check = &listing(&jobs)[0]["check"];
        assert_eq!(check["kind"], "verify");
        assert_eq!(check["phase"], "decrypting");
        assert!(check["started_at"].as_str().is_some_and(|s| !s.is_empty()));
        // The archive's size is known from the start; nothing is decrypted yet.
        assert_eq!(check["bytes_done"], 0);
        assert_eq!(check["bytes_total"], 4000);
        assert_eq!(check["result"], serde_json::Value::Null);
        assert_eq!(check["error"], serde_json::Value::Null);
        assert_eq!(listing(&jobs)[1]["check"], serde_json::Value::Null);

        job.decrypt_progress(1000, 4000);
        let check = &listing(&jobs)[0]["check"];
        assert_eq!(check["phase"], "decrypting");
        assert_eq!(check["bytes_done"], 1000);
        assert_eq!(check["bytes_total"], 4000);
        assert!(jobs.running_check(&checked.id).is_some());
        assert!(jobs.running_check(&untouched.id).is_none());

        job.set_phase(CheckPhase::Checking);
        let check = &listing(&jobs)[0]["check"];
        assert_eq!(check["phase"], "checking");
        assert_eq!(check["bytes_done"], 0, "only the decrypt counts bytes");
        assert_eq!(check["bytes_total"], 0);

        job.end(
            CheckPhase::Done,
            Ok(serde_json::json!({"id": checked.id, "verified": true})),
        );
        let check = &listing(&jobs)[0]["check"];
        assert_eq!(check["phase"], "done");
        assert_eq!(check["result"]["verified"], true);
        assert_eq!(check["error"], serde_json::Value::Null);
        assert!(jobs.running_check(&checked.id).is_none());
        // The ended job stays listed until a newer check replaces it.
        assert_eq!(
            jobs.check(&checked.id)
                .map(|job| job.snapshot()["phase"].clone()),
            Some("done".into())
        );

        let failed = jobs.track_check(CheckJob::new(&checked.id, CheckKind::RestoreCheck, None));
        assert_eq!(listing(&jobs)[0]["check"]["phase"], "downloading");
        assert_eq!(listing(&jobs)[0]["check"]["kind"], "restore-check");
        failed.end(
            CheckPhase::Failed,
            Err("wrong recovery password or backup authentication failed".into()),
        );
        let check = &listing(&jobs)[0]["check"];
        assert_eq!(check["phase"], "failed");
        assert_eq!(
            check["error"],
            "wrong recovery password or backup authentication failed"
        );
        assert_eq!(check["result"], serde_json::Value::Null);

        let cancelled = jobs.track_check(CheckJob::new(&checked.id, CheckKind::Verify, Some(4000)));
        cancelled.cancel();
        cancelled.end_cancelled();
        let check = &listing(&jobs)[0]["check"];
        assert_eq!(check["phase"], "cancelled");
        assert_eq!(check["error"], CANCELLED);
        assert_eq!(check["result"], serde_json::Value::Null);
    }

    #[test]
    fn a_decrypt_cancelled_before_it_starts_writes_nothing_and_an_uncancelled_one_reports_progress()
    {
        let d = tempfile::tempdir().unwrap();
        let source = d.path().join("source");
        let archive = d.path().join("backup");
        fs::write(&source, vec![42; CHUNK_LEN + 17]).unwrap();
        encrypt_archive(&source, &archive, "recovery phrase", &[9; KEY_LEN]).unwrap();

        let jobs = BackupJobs::default();
        let job = jobs.track_check(CheckJob::new(
            "20260101T000000Z-0123456789ab",
            CheckKind::Verify,
            None,
        ));
        job.cancel();
        let out = d.path().join("out");
        assert_eq!(
            decrypt_archive_watched(
                &archive,
                &out,
                "recovery phrase",
                Some(job.as_ref() as &dyn DecryptWatch)
            )
            .unwrap_err(),
            CANCELLED
        );
        assert!(!out.exists());
        let left: Vec<String> = fs::read_dir(d.path())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".out"))
            .collect();
        assert!(left.is_empty(), "no staging file may be left: {left:?}");
        job.end_cancelled();

        // A check nobody cancelled follows the decrypt to the archive's end;
        // the decrypt reports the size it was not told.
        let job = jobs.track_check(CheckJob::new(
            "20260101T000000Z-0123456789ab",
            CheckKind::Verify,
            None,
        ));
        let size = fs::metadata(&archive).unwrap().len();
        let made = decrypt_archive_watched(
            &archive,
            &out,
            "recovery phrase",
            Some(job.as_ref() as &dyn DecryptWatch),
        )
        .unwrap();
        assert_eq!(made.bytes, CHUNK_LEN as u64 + 17);
        let check = job.snapshot();
        assert_eq!(check["phase"], "decrypting");
        assert_eq!(check["bytes_total"], size);
        let done = check["bytes_done"].as_u64().unwrap();
        assert!(done > 0 && done <= size, "{check}");
        assert!(!job.is_cancelled());
    }
}
