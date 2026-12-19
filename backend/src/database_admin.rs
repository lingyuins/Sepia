//! Administrator-only database switching.
//!
//! The console can retarget the gateway at SQLite, PostgreSQL or MySQL 8 and
//! restart into it. A switch is split into three API steps so the browser can
//! show the target before anything changes:
//!
//! * `POST /database/test` runs the read-only preflight (never migrations,
//!   never schema or keystore writes) and lists the hard-gate blockers.
//! * `POST /database/prepare` re-runs that preflight and records a `Prepared`
//!   transition plus, when the target is a new instance, the one-time
//!   bootstrap token in its restricted handoff file.
//! * `POST /database` applies that prepared transition: it freezes admissions,
//!   drains in-flight work (60 s), imports when asked, writes the new
//!   configuration only after every hard gate passed, and restarts.
//!
//! Connection URLs and driver errors never leave this module: responses are
//! limited to a non-reversible target fingerprint and fixed, sanitized text.
//! The transition record lives in the data directory (private permissions)
//! because it has to survive the restart it describes; the public status
//! endpoint accepts only the 256-bit transition id.

use std::{future::Future, path::Path, pin::Pin, time::Duration};

use axum::{
    Json,
    extract::{Extension, Path as AxumPath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

use crate::{
    database::DatabaseKind,
    db_settings::{
        DatabaseConfig, Preflight, TransitionPhase, TransitionState, effective_config,
        non_blank_environment_url,
    },
    server::AppState,
    store::{AdminSession, UserRole},
};

/// How long in-flight work may run before the switch is cancelled.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(60);
/// Lets the accepted HTTP response flush before any state changes or restart.
const SPAWN_DELAY: Duration = Duration::from_millis(300);
const BOOTSTRAP_PREFIX: &str = "sepia_bootstrap_";

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchMode {
    Connect,
    Migrate,
}

impl SwitchMode {
    fn name(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Migrate => "migrate",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "connect" => Some(Self::Connect),
            "migrate" => Some(Self::Migrate),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseInput {
    kind: DatabaseKind,
    url: String,
    mode: SwitchMode,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DatabaseApplyInput {
    transition_id: String,
    #[serde(default)]
    confirm: bool,
    #[serde(default)]
    bootstrap_saved: bool,
}

/// Injectable restart backend: production uses the shared maintenance gate and
/// self-update handoff; tests supply a fake so no server process is restarted.
pub trait TransitionRuntime: Send + Sync + 'static {
    type Operation: Send + 'static;
    type Freeze: Send + 'static;
    fn try_operation(&self, state: &AppState) -> Result<Self::Operation, String>;
    fn enter<'a>(
        &'a self,
        state: &'a AppState,
        drain: Duration,
    ) -> BoxFuture<'a, Result<Self::Freeze, String>>;
    fn keep_closed(&self, freeze: Self::Freeze);
    fn restart<'a>(&'a self, state: &'a AppState) -> BoxFuture<'a, Result<(), String>>;
}

pub struct LiveRuntime;

impl TransitionRuntime for LiveRuntime {
    type Operation = crate::maintenance::OperationGuard;
    type Freeze = crate::maintenance::FreezeGuard;

    fn try_operation(&self, state: &AppState) -> Result<Self::Operation, String> {
        state
            .maintenance()
            .try_operation()
            .map_err(|_| "an update or database transition is already in progress".to_string())
    }

    fn enter<'a>(
        &'a self,
        state: &'a AppState,
        drain: Duration,
    ) -> BoxFuture<'a, Result<Self::Freeze, String>> {
        Box::pin(async move { state.maintenance().enter(drain).await })
    }

    fn keep_closed(&self, freeze: Self::Freeze) {
        freeze.keep_closed();
    }

    fn restart<'a>(&'a self, state: &'a AppState) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move { crate::maintenance::restart_current(state).await })
    }
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

/// `GET /database` (administrator). Reports the effective backend and whether
/// the console may write the configuration file, without any connection data.
pub async fn database_status(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    let directory = &state.data_directory;
    let (effective, source) = match effective_config(directory) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database configuration is invalid",
            );
        }
    };
    let latest = crate::db_settings::read_transition(directory)
        .ok()
        .flatten();
    let transition_active = latest.as_ref().is_some_and(|transition| {
        !terminal(&transition.phase) && transition.phase != TransitionPhase::Prepared
    });
    let environment_set = match non_blank_environment_url() {
        Ok(value) => value.is_some(),
        Err(_) => false,
    };
    Json(json!({
        "kind": effective.kind,
        "configured": source == "configured",
        // True when a console selection is in force and the deployment's
        // `SEPIA_DATABASE_URL` is shadowed by it.
        "environment_overridden": source == "configured" && environment_set,
        "source": source,
        "writable": directory_writable(directory),
        "transition_active": transition_active,
        "transition": latest.as_ref().map(public_status),
    }))
    .into_response()
}

/// `POST /database/test` (administrator). Read-only: reports the preflight and
/// the hard-gate blockers that would stop a switch, but changes nothing.
pub async fn database_test(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<DatabaseInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    let mode = input.mode;
    let target = DatabaseConfig {
        kind: input.kind,
        url: input.url,
    };
    if invalid_url(&target) {
        return error(
            StatusCode::BAD_REQUEST,
            "database URL is invalid for the selected backend",
        );
    }
    let (previous, _) = match effective_config(&state.data_directory) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database configuration is invalid",
            );
        }
    };
    if previous.kind == target.kind && previous.url == target.url {
        return Json(unavailable_preflight_body(
            &target,
            mode,
            vec!["target database is already active".to_string()],
        ))
        .into_response();
    }
    match preflight_target(&state, &target, mode).await {
        Ok(preflight) => {
            let mut blockers = Vec::new();
            if mode == SwitchMode::Migrate
                && let Err(message) = precheck_source(&state, &previous).await
            {
                blockers.push(message);
            }
            let mut body = preflight_body(&preflight, mode);
            if let Value::Object(map) = &mut body {
                map.insert("ready".into(), json!(blockers.is_empty()));
                map.insert("blockers".into(), json!(blockers));
            }
            Json(body).into_response()
        }
        Err(message) => {
            Json(unavailable_preflight_body(&target, mode, vec![message])).into_response()
        }
    }
}

fn unavailable_preflight_body(
    target: &DatabaseConfig,
    mode: SwitchMode,
    blockers: Vec<String>,
) -> Value {
    json!({
        "kind": target.kind,
        "target_id": target_fingerprint(target),
        "target_state": Value::Null,
        "empty": false,
        "initialized": false,
        "needs_bootstrap": false,
        "master_key_compatible": Value::Null,
        "mode": mode,
        "ready": false,
        "blockers": blockers,
    })
}

/// `POST /database/prepare` (administrator). Persists a `Prepared` transition
/// (target credentials stay in the restricted transition file) and hands the
/// one-time bootstrap token to the next process when the target is a new
/// instance. Nothing is written to the target and no config is saved.
pub async fn database_prepare(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<DatabaseInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    let mode = input.mode;
    let target = DatabaseConfig {
        kind: input.kind,
        url: input.url,
    };
    if invalid_url(&target) {
        return error(
            StatusCode::BAD_REQUEST,
            "database URL is invalid for the selected backend",
        );
    }
    let _operation = match LiveRuntime.try_operation(&state) {
        Ok(operation) => operation,
        Err(message) => return error(StatusCode::CONFLICT, message),
    };
    match crate::db_settings::read_transition(&state.data_directory) {
        Ok(Some(existing))
            if !matches!(
                existing.phase,
                TransitionPhase::Prepared
                    | TransitionPhase::Complete
                    | TransitionPhase::Failed
                    | TransitionPhase::FailedStopped
            ) =>
        {
            return error(
                StatusCode::CONFLICT,
                "a database transition is already active",
            );
        }
        Ok(_) => {}
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database transition record is invalid",
            );
        }
    }
    let (previous, _) = match effective_config(&state.data_directory) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database configuration is invalid",
            );
        }
    };
    if previous.kind == target.kind && previous.url == target.url {
        return error(StatusCode::CONFLICT, "target database is already active");
    }
    let preflight = match preflight_target(&state, &target, mode).await {
        Ok(preflight) => preflight,
        Err(message) => return error(StatusCode::CONFLICT, message),
    };
    if mode == SwitchMode::Migrate
        && let Err(message) = precheck_source(&state, &previous).await
    {
        return error(StatusCode::BAD_REQUEST, message);
    }

    let bootstrap_token = if mode == SwitchMode::Connect && preflight.needs_bootstrap {
        Some(crate::crypto::random_token(BOOTSTRAP_PREFIX))
    } else {
        None
    };
    let mut transition = match crate::db_settings::begin_transition(
        &state.data_directory,
        previous,
        target.clone(),
        mode.name(),
    ) {
        Ok(transition) => transition,
        Err(message) if message.contains("already active") => {
            return error(
                StatusCode::CONFLICT,
                "a database transition is already active",
            );
        }
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database transition record could not be written",
            );
        }
    };
    if let Some(token) = &bootstrap_token {
        if write_bootstrap_handoff(&state.data_directory, token).is_err() {
            let _ = crate::db_settings::update_transition(
                &state.data_directory,
                &mut transition,
                TransitionPhase::Failed,
                "the bootstrap token could not be handed to the next process",
            );
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the bootstrap token handoff could not be written",
            );
        }
    } else {
        // A stale handoff from an earlier prepared empty target must never be
        // consumed by this switch; the selected target already has an owner
        // database.
        let _ = crate::bootstrap::remove_token(&state.data_directory).await;
    }

    let mut body = preflight_body(&preflight, mode);
    if let Value::Object(map) = &mut body {
        map.insert("transition_id".into(), json!(transition.id));
        map.insert("ready".into(), json!(true));
        map.insert("blockers".into(), json!(Vec::<String>::new()));
        if let Some(token) = bootstrap_token {
            map.insert("bootstrap_token".into(), json!(token));
        }
    }
    Json(body).into_response()
}

/// `POST /database` (administrator). Accepts the prepared transition, persists
/// the `Draining` phase for the public status endpoint, answers `202`, and only
/// then starts the switch in the background.
pub async fn database_switch(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<DatabaseApplyInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    if !input.confirm {
        return error(StatusCode::BAD_REQUEST, "confirm the database switch");
    }
    // Serialize with prepare and self-update before reading anything: a
    // concurrent apply or a superseding prepare must never race this request's
    // preflight and phase transition.
    let operation = match LiveRuntime.try_operation(&state) {
        Ok(operation) => operation,
        Err(message) => return error(StatusCode::CONFLICT, message),
    };
    let directory = state.data_directory.clone();
    let mut transition = match crate::db_settings::read_transition(&directory) {
        Ok(Some(transition)) => transition,
        Ok(None) => {
            return error(StatusCode::NOT_FOUND, "database transition not found");
        }
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database transition record is invalid",
            );
        }
    };
    if transition.id != input.transition_id {
        return error(StatusCode::NOT_FOUND, "database transition not found");
    }
    if transition.phase != TransitionPhase::Prepared {
        return error(StatusCode::CONFLICT, "database transition is not prepared");
    }
    let Some(mode) = SwitchMode::parse(&transition.mode) else {
        return error(
            StatusCode::CONFLICT,
            "database transition record is invalid",
        );
    };
    let (current, _) = match effective_config(&directory) {
        Ok(value) => value,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "database configuration is invalid",
            );
        }
    };
    if current.kind != transition.previous.kind || current.url != transition.previous.url {
        return error(
            StatusCode::CONFLICT,
            "the running database configuration changed; prepare the switch again",
        );
    }
    if transition.previous.kind == transition.target.kind
        && transition.previous.url == transition.target.url
    {
        return error(StatusCode::CONFLICT, "target database is already active");
    }
    let target = transition.target.clone();
    let preflight = match preflight_target(&state, &target, mode).await {
        Ok(preflight) => preflight,
        Err(message) => return error(StatusCode::CONFLICT, message),
    };
    if preflight.needs_bootstrap {
        if !input.bootstrap_saved {
            return error(
                StatusCode::BAD_REQUEST,
                "save the bootstrap token before switching to an empty database",
            );
        }
        if std::fs::read_to_string(crate::bootstrap::token_path(&directory)).is_err() {
            return error(
                StatusCode::BAD_REQUEST,
                "the bootstrap token handoff is missing; prepare the switch again",
            );
        }
    }
    transition.phase = TransitionPhase::Draining;
    transition.message = "draining in-flight requests".into();
    transition.attempt = 1;
    transition.updated_at = chrono::Utc::now().timestamp();
    if crate::db_settings::write_transition(&directory, &transition).is_err() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "database transition record could not be updated",
        );
    }
    let id = transition.id.clone();
    spawn_switch(state.clone(), transition, operation);
    (
        StatusCode::ACCEPTED,
        Json(json!({"transition_id": id, "phase": "draining"})),
    )
        .into_response()
}

/// `GET /database-transition/{id}` — public capability by 256-bit id only.
/// Returns the phase and sanitized record, never a target or connection text.
pub async fn database_transition_status(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if !is_transition_id(&id) {
        return error(StatusCode::NOT_FOUND, "database transition not found");
    }
    match crate::db_settings::read_transition(&state.data_directory) {
        Ok(Some(transition)) if transition.id == id => {
            Json(public_status(&transition)).into_response()
        }
        Ok(_) => error(StatusCode::NOT_FOUND, "database transition not found"),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "database transition status is unavailable",
        ),
    }
}

// ---------------------------------------------------------------------------
// Switch lifecycle (generic over the runtime so tests never restart a process)
// ---------------------------------------------------------------------------

fn spawn_switch(
    state: AppState,
    transition: TransitionState,
    operation: <LiveRuntime as TransitionRuntime>::Operation,
) {
    tokio::spawn(async move {
        // Let the 202 response reach the browser before the gateway freezes.
        tokio::time::sleep(SPAWN_DELAY).await;
        run_transition(state, LiveRuntime, transition, operation).await;
    });
}

/// Runs one accepted switch on a frozen gateway. The freeze guard is kept
/// closed only after the restart reports success; any failure drops it, which
/// reopens admissions, and persists a sanitized `Failed` record.
pub async fn run_transition<R: TransitionRuntime>(
    state: AppState,
    runtime: R,
    mut transition: TransitionState,
    _operation: R::Operation,
) -> TransitionState {
    let directory = state.data_directory.clone();
    let freeze = match runtime.enter(&state, DRAIN_TIMEOUT).await {
        Ok(freeze) => freeze,
        Err(_) => {
            fail_transition(
                &directory,
                &mut transition,
                "database switch cancelled: in-flight requests did not finish in time",
                false,
            );
            return transition;
        }
    };
    match perform_switch(&state, &runtime, &mut transition).await {
        Ok(()) => {
            runtime.keep_closed(freeze);
            transition.phase = TransitionPhase::Starting;
            transition.message = "restarting with the selected database".into();
            transition.updated_at = chrono::Utc::now().timestamp();
            transition.rollback_attempted = false;
            let _ = crate::db_settings::write_transition(&directory, &transition);
        }
        Err(failure) => {
            if failure.rollback_pending {
                // Keep a retryable rollback state: startup retries writing the
                // previous configuration and refuses to open the target while
                // that rollback is still pending.
                transition.rollback_attempted = failure.rollback_attempted;
                let _ = crate::db_settings::update_transition(
                    &directory,
                    &mut transition,
                    TransitionPhase::Draining,
                    &failure.message,
                );
                let _ = std::fs::remove_file(crate::bootstrap::token_path(&directory));
            } else {
                fail_transition(
                    &directory,
                    &mut transition,
                    &failure.message,
                    failure.rollback_attempted,
                );
            }
            // `freeze` drops here, reopening admissions for the old database.
        }
    }
    transition
}

struct SwitchFailure {
    message: String,
    rollback_attempted: bool,
    rollback_pending: bool,
}

fn failure(message: &str) -> SwitchFailure {
    SwitchFailure {
        message: message.to_string(),
        rollback_attempted: false,
        rollback_pending: false,
    }
}

async fn perform_switch<R: TransitionRuntime>(
    state: &AppState,
    runtime: &R,
    transition: &mut TransitionState,
) -> Result<(), SwitchFailure> {
    let directory = &state.data_directory;
    let previous = transition.previous.clone();
    let target = transition.target.clone();
    let Some(mode) = SwitchMode::parse(&transition.mode) else {
        return Err(failure("database transition record is invalid"));
    };
    if previous.kind == target.kind && previous.url == target.url {
        return Err(failure("target database is already active"));
    }

    // Every hard gate is re-evaluated after the drain, against the frozen
    // gateway, so a target that changed since prepare is never accepted.
    let preflight = preflight_target(state, &target, mode)
        .await
        .map_err(|message| failure(&message))?;
    if preflight.needs_bootstrap
        && std::fs::read_to_string(crate::bootstrap::token_path(directory)).is_err()
    {
        return Err(failure(
            "the bootstrap token handoff is missing; prepare the switch again",
        ));
    }

    let mut _target_store = None;
    let mut _target_lock = None;
    if mode == SwitchMode::Migrate {
        precheck_source(state, &previous)
            .await
            .map_err(|message| failure(&message))?;
        crate::db_settings::update_transition(
            directory,
            transition,
            TransitionPhase::Migrating,
            "importing the SQLite database",
        )
        .map_err(|_| failure("database transition record could not be updated"))?;
        // The target instance lock is taken on a raw connection before the
        // target migrations run, so a second gateway can never migrate or
        // import into the same database concurrently.
        let mut lock = crate::db_settings::acquire_migration_lock_raw(&target)
            .await
            .map_err(|_| failure("another gateway is already using the target database"))?;
        let migration = async {
            let info = crate::db_settings::test_connection(&target, directory)
                .await
                .map_err(|_| failure("target database preflight failed"))?;
            if !info["empty"].as_bool().unwrap_or(false) {
                return Err(failure("target database is no longer empty"));
            }
            let url = crate::db_settings::resolve_url(&target, directory)
                .map_err(|_| failure("target database URL is invalid"))?;
            let store = crate::Store::connect_url(&url)
                .await
                .map_err(|_| failure("target database initialization failed"))?;
            let source_path = sqlite_source_path(directory, &previous.url)
                .map_err(|message| failure(&message))?;
            crate::database_migration::migrate_sqlite_to_postgres_with_progress(
                &source_path,
                &store,
                |_, index, total| {
                    // Throttle status writes to a handful of points per import;
                    // the public status endpoint reads this message live.
                    if index == 1 || index == total || index % 5 == 0 {
                        let _ = crate::db_settings::update_transition(
                            directory,
                            transition,
                            TransitionPhase::Migrating,
                            &format!("importing table {index}/{total}"),
                        );
                    }
                },
            )
            .await
            .map_err(|_| failure("SQLite import into the target database failed"))?;
            store
                .verify_keystore(&state.keys)
                .await
                .map_err(|_| failure("target database keystore check failed"))?;
            Ok::<_, SwitchFailure>(store)
        };
        let store = tokio::select! {
            result = migration => result?,
            _ = lock.wait_lost() => return Err(failure("target database instance lock was lost; database switch cancelled")),
        };
        _target_store = Some(store);
        _target_lock = Some(lock);
    }

    // The configuration file is the commit point for "use this database next".
    crate::db_settings::save_config(directory, &target)
        .map_err(|_| failure("database configuration could not be saved"))?;
    let restart = async {
        crate::db_settings::update_transition(
            directory,
            transition,
            TransitionPhase::Restarting,
            "restarting with the selected database",
        )?;
        runtime.restart(state).await
    }
    .await;
    if restart.is_err() {
        // Record rollback intent before touching the configuration so a crash
        // or a failed restore leaves a retryable state rather than a
        // `Failed` record whose on-disk configuration still points at the
        // target database.
        let _ = crate::db_settings::update_transition(
            directory,
            transition,
            TransitionPhase::Draining,
            "database restart failed; restoring the previous database",
        );
        // Keep the previous database serving and put the old configuration
        // back; the imported target stays intact for diagnosis or cleanup.
        // `restore_config` accepts an absolute SQLite URL that came from the
        // environment, which the strict console gate would reject.
        if crate::db_settings::restore_config(directory, &previous).is_ok() {
            return Err(SwitchFailure {
                message: "database restart failed; the previous database remains active".into(),
                rollback_attempted: true,
                rollback_pending: false,
            });
        }
        return Err(SwitchFailure {
            message: "database restart failed; the previous database configuration could not be \
                      restored and will be retried at startup"
                .into(),
            rollback_attempted: true,
            rollback_pending: true,
        });
    }
    Ok(())
}

fn fail_transition(
    directory: &Path,
    transition: &mut TransitionState,
    message: &str,
    rollback_attempted: bool,
) {
    transition.phase = TransitionPhase::Failed;
    transition.message = sanitized_text(message);
    transition.rollback_attempted = rollback_attempted;
    transition.updated_at = chrono::Utc::now().timestamp();
    let _ = crate::db_settings::write_transition(directory, transition);
    // The running database is initialized (the caller holds a console
    // session), so its bootstrap handoff file is normally absent. An
    // abandoned switch must not leave the new target's token behind: restore
    // exactly that previous state.
    let _ = std::fs::remove_file(crate::bootstrap::token_path(directory));
}

// ---------------------------------------------------------------------------
// Preflight and source checks
// ---------------------------------------------------------------------------

async fn preflight_target(
    state: &AppState,
    target: &DatabaseConfig,
    mode: SwitchMode,
) -> Result<Preflight, String> {
    crate::db_settings::preflight(target, &state.data_directory, &state.keys, mode.name())
        .await
        .map_err(|message| sanitized_text(&message))
}

/// Source-side migration precheck: file presence, master-key continuity,
/// SQLite integrity and foreign-key validity. Every returned string is fixed
/// text; no path or driver detail leaves this function.
async fn precheck_source(state: &AppState, source: &DatabaseConfig) -> Result<(), String> {
    if source.kind != DatabaseKind::Sqlite {
        return Err("migration requires a SQLite source database".into());
    }
    let path = sqlite_source_path(&state.data_directory, &source.url)?;
    if !path.is_file() {
        return Err("source database file is unavailable".into());
    }
    crate::database_migration::verify_source_key(&path, &state.keys)
        .await
        .map_err(|_| "master key cannot decrypt the source database credentials".to_string())?;
    let options = SqliteConnectOptions::new()
        .filename(&path)
        .read_only(true)
        .create_if_missing(false);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|_| "source database could not be opened".to_string())?;
    let result = async {
        let integrity: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_all(&pool)
            .await
            .map_err(|_| "source database integrity check failed".to_string())?;
        if integrity.len() != 1 || !integrity[0].eq_ignore_ascii_case("ok") {
            return Err("source database integrity check failed".to_string());
        }
        let violations = sqlx::query("PRAGMA foreign_key_check")
            .fetch_all(&pool)
            .await
            .map_err(|_| "source database foreign-key check failed".to_string())?;
        if !violations.is_empty() {
            return Err("source database foreign-key check failed".into());
        }
        Ok(())
    }
    .await;
    pool.close().await;
    result
}

/// Filesystem path of the current SQLite source. The UI gate only allows a
/// filename inside the data directory, but an environment URL may name an
/// absolute database, so both forms are resolved here.
fn sqlite_source_path(directory: &Path, url: &str) -> Result<std::path::PathBuf, String> {
    let path = crate::db_settings::sqlite_path(url)?;
    Ok(if path.is_absolute() {
        path
    } else {
        directory.join(path)
    })
}

// ---------------------------------------------------------------------------
// Sanitized output
// ---------------------------------------------------------------------------

fn preflight_body(preflight: &Preflight, mode: SwitchMode) -> Value {
    json!({
        "kind": preflight.kind,
        "target_id": preflight.target_id,
        "target_state": derived_target_state(
            preflight.empty,
            preflight.initialized,
            preflight.marker_present,
        ),
        "empty": preflight.empty,
        "initialized": preflight.initialized,
        "needs_bootstrap": preflight.needs_bootstrap,
        "master_key_compatible": preflight.master_key_compatible,
        "admin_available": preflight.admin_available,
        "migration_supported": preflight.migration_supported,
        "target": format!("{} {}", kind_name(preflight.kind), preflight.target_id),
        "mode": mode,
    })
}

fn derived_target_state(empty: bool, initialized: bool, marker_present: bool) -> &'static str {
    if empty {
        "empty"
    } else if !marker_present {
        "schema_without_key_marker"
    } else if initialized {
        "initialized"
    } else {
        "pending_bootstrap"
    }
}

fn public_status(transition: &TransitionState) -> Value {
    json!({
        "id": transition.id,
        "phase": transition.phase,
        "message": sanitized_text(&transition.message),
        "rollback_attempted": transition.rollback_attempted,
        "attempt": transition.attempt,
        "mode": transition.mode,
        "started_at": transition.started_at,
        "updated_at": transition.updated_at,
        "complete": terminal(&transition.phase),
    })
}

fn terminal(phase: &TransitionPhase) -> bool {
    matches!(
        phase,
        TransitionPhase::Complete | TransitionPhase::Failed | TransitionPhase::FailedStopped
    )
}

fn invalid_url(config: &DatabaseConfig) -> bool {
    crate::db_settings::validate_config(&config.kind, &config.url).is_err()
}

/// A stable display identity for a target. The URL is hashed, never returned,
/// so two servers with equal (empty) schemas remain distinguishable without
/// exposing host, user or password.
fn target_fingerprint(config: &DatabaseConfig) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"sepia-database-target-v1|");
    hasher.update(kind_name(config.kind).as_bytes());
    hasher.update(b"|");
    hasher.update(config.url.as_bytes());
    hex::encode(hasher.finalize())[..16].to_string()
}

fn kind_name(kind: DatabaseKind) -> &'static str {
    match kind {
        DatabaseKind::Sqlite => "sqlite",
        DatabaseKind::Postgres => "postgres",
        DatabaseKind::MySql => "mysql",
    }
}

fn is_transition_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn admin_only(session: &AdminSession) -> Option<Response> {
    (session.role != UserRole::Admin)
        .then(|| error(StatusCode::FORBIDDEN, "administrator role required"))
}

fn directory_writable(directory: &Path) -> bool {
    let probe = directory.join(format!(
        ".sepia-write-probe-{}",
        crate::crypto::random_token("")
    ));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Atomically writes the one-time bootstrap token used by the restarted
/// process. The database settings layer owns the platform-specific private
/// file policy (0600 on Unix, restricted ACL on Windows).
fn write_bootstrap_handoff(directory: &Path, token: &str) -> Result<(), String> {
    crate::db_settings::write_private_file(
        &crate::bootstrap::token_path(directory),
        token.as_bytes(),
    )
}

/// Fixed, bounded text for anything that can reach a response or the persisted
/// transition record. Strings carrying a URL, credentials or a driver hint are
/// replaced wholesale rather than trimmed.
fn sanitized_text(message: &str) -> String {
    let lower = message.to_ascii_lowercase();
    let unsafe_text = message.contains("://")
        || message.contains('@')
        || lower.contains("password")
        || lower.contains("keyring");
    if unsafe_text {
        return "database transition failed".into();
    }
    let trimmed = message.trim();
    if trimmed.is_empty() {
        "database transition failed".into()
    } else if trimmed.chars().count() > 200 {
        trimmed.chars().take(200).collect()
    } else {
        trimmed.to_string()
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error": {"message": message.into()}}))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(kind: DatabaseKind, url: &str) -> DatabaseConfig {
        DatabaseConfig {
            kind,
            url: url.into(),
        }
    }

    #[test]
    fn transition_ids_are_only_accepted_as_256_bit_hex() {
        assert!(is_transition_id(&"a".repeat(64)));
        assert!(is_transition_id(&"0123456789abcdef".repeat(4)));
        assert!(!is_transition_id(&"a".repeat(63)));
        assert!(!is_transition_id(&"g".repeat(64)));
        assert!(!is_transition_id(""));
    }

    #[test]
    fn public_status_never_carries_secrets_or_urls() {
        let transition = TransitionState {
            id: "b".repeat(64),
            phase: TransitionPhase::Failed,
            message: "postgres://admin:password@db.example/sepia".into(),
            started_at: 1,
            updated_at: 2,
            attempt: 1,
            mode: "migrate".into(),
            previous: config(DatabaseKind::Sqlite, "sqlite://sepia.db"),
            target: config(
                DatabaseKind::Postgres,
                "postgres://admin:password@db.example/sepia",
            ),
            rollback_attempted: true,
        };
        let public = serde_json::to_string(&public_status(&transition)).unwrap();
        assert!(!public.contains("password"));
        assert!(!public.contains("db.example"));
        assert!(!public.contains("postgres://"));
        assert!(public.contains("\"phase\":\"failed\""));
        assert!(public.contains("\"complete\":true"));
    }

    #[test]
    fn sanitized_text_replaces_driver_or_url_text() {
        assert_eq!(
            sanitized_text("connection refused: postgres://u:password@h/db"),
            "database transition failed"
        );
        assert_eq!(
            sanitized_text("SQLite import into the target database failed"),
            "SQLite import into the target database failed"
        );
    }

    #[test]
    fn target_fingerprint_is_stable_and_never_contains_the_url() {
        let target = config(
            DatabaseKind::MySql,
            "mysql://user:password@db.example/sepia",
        );
        let first = target_fingerprint(&target);
        assert_eq!(first, target_fingerprint(&target));
        assert_eq!(first.len(), 16);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(!first.contains("example"));
        let other = config(
            DatabaseKind::MySql,
            "mysql://user:password@db.example/other",
        );
        assert_ne!(first, target_fingerprint(&other));
    }

    #[test]
    fn target_state_derivation_covers_every_preflight_combination() {
        assert_eq!(derived_target_state(true, false, false), "empty");
        assert_eq!(derived_target_state(false, true, true), "initialized");
        assert_eq!(
            derived_target_state(false, false, true),
            "pending_bootstrap"
        );
        assert_eq!(
            derived_target_state(false, false, false),
            "schema_without_key_marker"
        );
        assert_eq!(
            derived_target_state(false, true, false),
            "schema_without_key_marker"
        );
    }

    #[test]
    fn terminal_phases_are_not_reported_active_after_restart() {
        for phase in [
            TransitionPhase::Complete,
            TransitionPhase::Failed,
            TransitionPhase::FailedStopped,
        ] {
            assert!(terminal(&phase));
        }
        for phase in [
            TransitionPhase::Prepared,
            TransitionPhase::Draining,
            TransitionPhase::Migrating,
            TransitionPhase::Restarting,
            TransitionPhase::Starting,
        ] {
            assert!(!terminal(&phase));
        }
    }

    #[test]
    fn sqlite_source_path_resolves_relative_and_absolute_urls() {
        let directory = Path::new("data");
        assert_eq!(
            sqlite_source_path(directory, "sqlite://sepia.db").unwrap(),
            Path::new("data/sepia.db")
        );
        #[cfg(unix)]
        {
            let root = Path::new("/data");
            assert_eq!(
                sqlite_source_path(root, "sqlite:///srv/sepia.db").unwrap(),
                Path::new("/srv/sepia.db")
            );
        }
        #[cfg(windows)]
        {
            let root = Path::new("D:/data");
            assert_eq!(
                sqlite_source_path(root, "sqlite:///D:/sepia.db").unwrap(),
                Path::new("D:/sepia.db")
            );
        }
    }
}
