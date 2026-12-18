//! Database switch API and lifecycle coverage.
//!
//! The HTTP cases exercise administrator-only access, URL/gate rejections,
//! prepare/bootstrap handoff, the public transition-status capability and the
//! guarantee that no response or status record carries a connection URL.
//!
//! The lifecycle cases drive the real drain/import/config/restart pipeline
//! through a fake [`TransitionRuntime`], so no gateway process is restarted:
//! the restart failure is injected and must restore the previous database
//! configuration and reopen admissions. Migration into an empty PostgreSQL is
//! opt-in via `SEPIA_TEST_POSTGRES_URL` (same contract as the existing
//! migration and backend tests): a temporary database is created, migrated and
//! dropped.

use std::{
    future::Future,
    path::Path,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use sepia_gateway::{
    KeyStore, Store,
    database::DatabaseKind,
    database_admin::{self, TransitionRuntime},
    db_settings::{self, DatabaseConfig, TransitionPhase},
    server::{AppState, app},
    store::UserRole,
};
use serde_json::{Value, json};
use sqlx::{AnyPool, any::AnyPoolOptions};
use tempfile::tempdir;
use tokio::net::TcpListener;

const POSTGRES_URL: &str = "SEPIA_TEST_POSTGRES_URL";
const ADMIN_PASSWORD: &str = "correct horse battery";
static DATABASE_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ---------------------------------------------------------------------------
// Fake restart runtime
// ---------------------------------------------------------------------------

struct TestFreeze {
    reopened: Arc<AtomicBool>,
}

impl Drop for TestFreeze {
    fn drop(&mut self) {
        self.reopened.store(true, Ordering::SeqCst);
    }
}

struct TestRuntime {
    restart_ok: bool,
    kept_closed: Arc<AtomicBool>,
    reopened: Arc<AtomicBool>,
    restarted: Arc<AtomicBool>,
}

impl TestRuntime {
    fn new(restart_ok: bool) -> Self {
        Self {
            restart_ok,
            kept_closed: Arc::new(AtomicBool::new(false)),
            reopened: Arc::new(AtomicBool::new(false)),
            restarted: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl TransitionRuntime for TestRuntime {
    type Operation = ();
    type Freeze = TestFreeze;

    fn try_operation(&self, _state: &AppState) -> Result<Self::Operation, String> {
        Ok(())
    }

    fn enter<'a>(
        &'a self,
        _state: &'a AppState,
        _drain: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Freeze, String>> + Send + 'a>> {
        Box::pin(async move {
            Ok(TestFreeze {
                reopened: self.reopened.clone(),
            })
        })
    }

    fn keep_closed(&self, freeze: Self::Freeze) {
        self.kept_closed.store(true, Ordering::SeqCst);
        // Keeping admissions closed means the freeze guard is never dropped.
        std::mem::forget(freeze);
    }

    fn restart<'a>(
        &'a self,
        _state: &'a AppState,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        let ok = self.restart_ok;
        let restarted = self.restarted.clone();
        Box::pin(async move {
            restarted.store(true, Ordering::SeqCst);
            if ok {
                Ok(())
            } else {
                Err("injected restart failure".into())
            }
        })
    }
}

// ---------------------------------------------------------------------------
// HTTP harness
// ---------------------------------------------------------------------------

async fn test_app(directory: &Path) -> (AppState, String) {
    let store = Store::connect(&directory.join("sepia.db")).await.unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    seed_admin(&store, "admin").await;
    store
        .create_user("editor", ADMIN_PASSWORD, UserRole::Editor)
        .await
        .unwrap();
    store
        .create_user("viewer", ADMIN_PASSWORD, UserRole::Viewer)
        .await
        .unwrap();
    let previous = db_settings::sqlite_config("sepia.db").unwrap();
    db_settings::save_config(directory, &previous).unwrap();
    let mut state = AppState::for_testing(store.clone()).await;
    state.data_directory = directory.to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state.clone()).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    (state, format!("http://{address}"))
}

async fn login(base: &str, username: &str) -> String {
    let response = reqwest::Client::new()
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username": username, "password": ADMIN_PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "login failed for {username}");
    response
        .headers()
        .get("set-cookie")
        .expect("a session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

// ---------------------------------------------------------------------------
// API behaviour
// ---------------------------------------------------------------------------

#[tokio::test]
async fn database_settings_require_an_administrator_role_even_for_reads() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let client = client();

    let anonymous = client
        .get(format!("{base}/api/v1/database"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    let viewer = login(&base, "viewer").await;
    let viewer_get = client
        .get(format!("{base}/api/v1/database"))
        .header("cookie", &viewer)
        .send()
        .await
        .unwrap();
    assert_eq!(viewer_get.status(), 403);

    let editor = login(&base, "editor").await;
    let editor_test = client
        .post(format!("{base}/api/v1/database/test"))
        .header("cookie", &editor)
        .json(&json!({"kind":"sqlite","url":"sqlite://fresh.db","mode":"connect"}))
        .send()
        .await
        .unwrap();
    assert_eq!(editor_test.status(), 403);

    let admin = login(&base, "admin").await;
    let admin_get = client
        .get(format!("{base}/api/v1/database"))
        .header("cookie", &admin)
        .send()
        .await
        .unwrap();
    assert_eq!(admin_get.status(), 200);
    let body: Value = admin_get.json().await.unwrap();
    assert_eq!(body["kind"], "sqlite");
    assert_eq!(body["configured"], true);
    assert_eq!(body["writable"], true);
    assert!(body["transition_active"].is_boolean());
    assert!(!body.to_string().contains("://"));
    assert!(!body.to_string().contains("sepia.db"));
}

#[tokio::test]
async fn malformed_target_urls_are_rejected_without_echoing_input() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let response = client()
        .post(format!("{base}/api/v1/database/test"))
        .header("cookie", &admin)
        .json(&json!({
            "kind": "postgres",
            "url": "sqlite://trap.db",
            "mode": "connect"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["error"]["message"],
        "database URL is invalid for the selected backend"
    );
    assert!(!body.to_string().contains("trap.db"));
}

#[tokio::test]
async fn test_reports_an_empty_sqlite_target_read_only() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let response = client()
        .post(format!("{base}/api/v1/database/test"))
        .header("cookie", &admin)
        .json(&json!({"kind":"sqlite","url":"sqlite://fresh.db","mode":"connect"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["ready"], true, "{body}");
    assert_eq!(body["empty"], true);
    assert_eq!(body["needs_bootstrap"], true);
    assert_eq!(body["target_state"], "empty");
    assert_eq!(body["kind"], "sqlite");
    assert!(!body.to_string().contains("sqlite://"));
    // A preflight must never create the target file or schema.
    assert!(!directory.path().join("fresh.db").exists());
}

#[tokio::test]
async fn prepare_persists_a_prepared_transition_and_hands_off_the_bootstrap_token_once() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let previous = db_settings::load_config(directory.path()).unwrap().unwrap();
    let response = client()
        .post(format!("{base}/api/v1/database/prepare"))
        .header("cookie", &admin)
        .json(&json!({"kind":"sqlite","url":"sqlite://target.db","mode":"connect"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let body: Value = response.json().await.unwrap();
    let transition_id = body["transition_id"].as_str().unwrap().to_string();
    assert_eq!(transition_id.len(), 64);
    assert!(transition_id.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_eq!(body["ready"], true);
    assert!(!body.to_string().contains("sqlite://"));
    assert!(!body.to_string().contains("target.db"));

    let token = body["bootstrap_token"].as_str().unwrap().to_string();
    assert!(token.starts_with("sepia_bootstrap_"));
    assert_eq!(
        std::fs::read_to_string(sepia_gateway::bootstrap::token_path(directory.path())).unwrap(),
        token
    );
    // Preparing must not switch the running configuration.
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        previous.url
    );
    let record = db_settings::read_transition(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(record.id, transition_id);
    assert_eq!(record.phase, TransitionPhase::Prepared);
    assert_eq!(record.target.url, "sqlite://target.db");

    // The public capability works without a session and is sanitized.
    let public = client()
        .get(format!("{base}/api/v1/database-transition/{transition_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(public.status(), 200);
    let public_body: Value = public.json().await.unwrap();
    assert_eq!(public_body["id"].as_str(), Some(transition_id.as_str()));
    assert_eq!(public_body["phase"], "prepared");
    assert_eq!(public_body["complete"], false);
    assert!(!public_body.to_string().contains("sqlite://"));
    assert!(!public_body.to_string().contains(&token));

    // A new prepare supersedes the old transition id.
    let second = client()
        .post(format!("{base}/api/v1/database/prepare"))
        .header("cookie", &admin)
        .json(&json!({"kind":"sqlite","url":"sqlite://target2.db","mode":"connect"}))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), 200);
    let stale = client()
        .get(format!("{base}/api/v1/database-transition/{transition_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), 404);
    // The running configuration is still untouched.
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        previous.url
    );
}

#[tokio::test]
async fn apply_rejects_an_unacknowledged_bootstrap_and_never_restarts() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let admin = login(&base, "admin").await;
    let prepared: Value = client()
        .post(format!("{base}/api/v1/database/prepare"))
        .header("cookie", &admin)
        .json(&json!({"kind":"sqlite","url":"sqlite://empty-target.db","mode":"connect"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = prepared["transition_id"].as_str().unwrap();
    assert_eq!(prepared["needs_bootstrap"], true);

    let unconfirmed = client()
        .post(format!("{base}/api/v1/database"))
        .header("cookie", &admin)
        .json(&json!({"transition_id": id, "confirm": false, "bootstrap_saved": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(unconfirmed.status(), 400);

    let unacknowledged = client()
        .post(format!("{base}/api/v1/database"))
        .header("cookie", &admin)
        .json(&json!({"transition_id": id, "confirm": true, "bootstrap_saved": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unacknowledged.status(), 400);
    let message: Value = unacknowledged.json().await.unwrap();
    assert_eq!(
        message["error"]["message"],
        "save the bootstrap token before switching to an empty database"
    );

    let unknown = client()
        .post(format!("{base}/api/v1/database"))
        .header("cookie", &admin)
        .json(&json!({"transition_id": "f".repeat(64), "confirm": true, "bootstrap_saved": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), 404);

    // Nothing above may have changed the phase or the configuration.
    let record = db_settings::read_transition(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(record.phase, TransitionPhase::Prepared);
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        "sqlite://sepia.db"
    );
    // The empty target was not initialized by a rejected apply.
    assert!(!directory.path().join("empty-target.db").exists());
}

#[tokio::test]
async fn transition_status_rejects_unknown_and_malformed_ids() {
    let directory = tempdir().unwrap();
    let (_state, base) = test_app(directory.path()).await;
    let client = client();
    for id in [
        "not-an-id",
        &"a".repeat(63),
        &"z".repeat(64),
        &"a".repeat(64),
    ] {
        let response = client
            .get(format!("{base}/api/v1/database-transition/{id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "id {id:?} must not resolve");
    }
}

#[tokio::test]
async fn blank_database_url_environment_uses_default_sqlite_for_status_and_startup_resolution() {
    let _env_guard = DATABASE_ENV_LOCK.lock().await;
    let directory = tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    seed_admin(&store, "admin").await;
    let mut state = AppState::for_testing(store).await;
    state.data_directory = directory.path().to_path_buf();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    let base = format!("http://{address}");
    let admin = login(&base, "admin").await;
    let original = std::env::var_os("SEPIA_DATABASE_URL");
    struct RestoreEnvironment(Option<std::ffi::OsString>);
    impl Drop for RestoreEnvironment {
        fn drop(&mut self) {
            // SAFETY: restores the single variable this test changed.
            unsafe {
                match &self.0 {
                    Some(value) => std::env::set_var("SEPIA_DATABASE_URL", value),
                    None => std::env::remove_var("SEPIA_DATABASE_URL"),
                }
            }
        }
    }
    let _restore = RestoreEnvironment(original);

    for value in [None, Some(""), Some("   ")] {
        // SAFETY: the test only manipulates this variable to compare blank and
        // missing values; both now resolve to the same default SQLite config.
        unsafe {
            match value {
                Some(value) => std::env::set_var("SEPIA_DATABASE_URL", value),
                None => std::env::remove_var("SEPIA_DATABASE_URL"),
            }
        }
        let (config, source) = db_settings::effective_config(directory.path()).unwrap();
        assert_eq!(config.kind, DatabaseKind::Sqlite, "value {value:?}");
        assert_eq!(config.url, "sqlite://sepia.db", "value {value:?}");
        assert_eq!(source, "default", "value {value:?}");

        let response = client()
            .get(format!("{base}/api/v1/database"))
            .header("cookie", &admin)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "value {value:?}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["kind"], "sqlite", "value {value:?}: {body}");
        assert_eq!(body["source"], "default", "value {value:?}: {body}");
        assert_eq!(body["configured"], false, "value {value:?}: {body}");
        assert_eq!(
            body["environment_overridden"], false,
            "value {value:?}: {body}"
        );
    }
}

#[tokio::test]
async fn blank_database_url_environment_starts_gateway_on_default_sqlite() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let _env_guard = DATABASE_ENV_LOCK.lock().await;
    for value in [None, Some(""), Some("   ")] {
        let directory = tempdir().unwrap();
        let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_sepia-gateway"));
        command
            .current_dir(directory.path())
            .env("SEPIA_DATA_DIR", "data")
            .env("SEPIA_LISTEN", "127.0.0.1:0")
            .env("SEPIA_DEV_INSECURE_KEYSTORE", "1")
            .env_remove("SEPIA_MASTER_KEY")
            .env_remove("SEPIA_HANDOFF_PARENT_PID")
            .env_remove("SEPIA_FRONTEND_DIR")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        match value {
            Some(value) => {
                command.env("SEPIA_DATABASE_URL", value);
            }
            None => {
                command.env_remove("SEPIA_DATABASE_URL");
            }
        }
        let mut child = command.spawn().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let ready = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.starts_with("Sepia gateway listening") {
                    return true;
                }
            }
            false
        })
        .await;
        child.kill().await.ok();
        child.wait().await.unwrap();
        assert!(
            ready.unwrap_or(false),
            "gateway did not start with SEPIA_DATABASE_URL={value:?}"
        );
        assert!(
            directory.path().join("data/sepia.db").is_file(),
            "startup did not choose the default SQLite file for {value:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Lifecycle (fake restart)
// ---------------------------------------------------------------------------

/// Bootstraps the first administrator. The `admins` row (not just a `users`
/// row) is what makes a database initialized, so preflight sees a real
/// existing instance instead of a fresh install.
async fn seed_admin(store: &Store, username: &str) {
    store
        .bootstrap(username, ADMIN_PASSWORD, "switch-test", "switch-test")
        .await
        .unwrap();
}

async fn initialized_sqlite(path: &Path, username: &str) -> Store {
    let store = Store::connect(path).await.unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    seed_admin(&store, username).await;
    store
}

async fn lifecycle_state(directory: &Path) -> AppState {
    let store = Store::connect(&directory.join("sepia.db")).await.unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    seed_admin(&store, "admin").await;
    let previous = db_settings::sqlite_config("sepia.db").unwrap();
    db_settings::save_config(directory, &previous).unwrap();
    let mut state = AppState::for_testing(store).await;
    state.data_directory = directory.to_path_buf();
    state
}

#[tokio::test]
async fn restart_failure_restores_the_previous_config_and_reopens_admissions() {
    let directory = tempdir().unwrap();
    let state = lifecycle_state(directory.path()).await;
    let target_store =
        initialized_sqlite(&directory.path().join("target.db"), "target-admin").await;
    let previous = db_settings::sqlite_config("sepia.db").unwrap();
    let target = db_settings::sqlite_config("target.db").unwrap();
    let transition = db_settings::begin_transition(
        directory.path(),
        previous.clone(),
        target.clone(),
        "connect",
    )
    .unwrap();
    let runtime = TestRuntime::new(false);
    let kept = runtime.kept_closed.clone();
    let reopened = runtime.reopened.clone();
    let restarted = runtime.restarted.clone();
    let outcome = database_admin::run_transition(state, runtime, transition, ()).await;

    assert!(restarted.load(Ordering::SeqCst));
    assert!(!kept.load(Ordering::SeqCst), "a failed switch must reopen");
    assert!(
        reopened.load(Ordering::SeqCst),
        "freeze guard must be released"
    );
    assert_eq!(outcome.phase, TransitionPhase::Failed);
    assert!(outcome.rollback_attempted);
    assert_eq!(
        outcome.message,
        "database restart failed; the previous database remains active"
    );
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        previous.url
    );
    assert_eq!(
        db_settings::effective_config(directory.path()).unwrap().0,
        previous,
        "the next startup must resolve the restored configuration"
    );
    let persisted = db_settings::read_transition(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(persisted.phase, TransitionPhase::Failed);
    assert!(persisted.rollback_attempted);
    // The source and the target database both stay intact.
    assert!(target_store.initialized().await.unwrap());
}

#[tokio::test]
async fn successful_restart_keeps_admissions_closed_and_switches_the_configuration() {
    let directory = tempdir().unwrap();
    let state = lifecycle_state(directory.path()).await;
    let _target_store =
        initialized_sqlite(&directory.path().join("target.db"), "target-admin").await;
    let previous = db_settings::sqlite_config("sepia.db").unwrap();
    let target = db_settings::sqlite_config("target.db").unwrap();
    let transition =
        db_settings::begin_transition(directory.path(), previous, target.clone(), "connect")
            .unwrap();
    let runtime = TestRuntime::new(true);
    let kept = runtime.kept_closed.clone();
    let reopened = runtime.reopened.clone();
    let restarted = runtime.restarted.clone();
    let outcome = database_admin::run_transition(state, runtime, transition, ()).await;

    assert!(restarted.load(Ordering::SeqCst));
    assert!(kept.load(Ordering::SeqCst));
    assert!(!reopened.load(Ordering::SeqCst));
    assert_eq!(outcome.phase, TransitionPhase::Starting);
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        target.url
    );
    let persisted = db_settings::read_transition(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(persisted.phase, TransitionPhase::Starting);
}

#[tokio::test]
async fn restart_failure_with_unrestorable_previous_keeps_a_retryable_rollback() {
    let directory = tempdir().unwrap();
    let state = lifecycle_state(directory.path()).await;
    let _target_store =
        initialized_sqlite(&directory.path().join("target.db"), "target-admin").await;
    // Restoring the previous SQLite configuration fails: its path is a
    // directory rather than a regular file.
    std::fs::create_dir(directory.path().join("previous.db")).unwrap();
    let previous = db_settings::sqlite_config("previous.db").unwrap();
    let target = db_settings::sqlite_config("target.db").unwrap();
    let transition = db_settings::begin_transition(
        directory.path(),
        previous.clone(),
        target.clone(),
        "connect",
    )
    .unwrap();
    let runtime = TestRuntime::new(false);
    let reopened = runtime.reopened.clone();
    let outcome = database_admin::run_transition(state, runtime, transition, ()).await;

    assert_eq!(outcome.phase, TransitionPhase::Draining);
    assert!(
        outcome.message.contains("could not be restored"),
        "{}",
        outcome.message
    );
    assert!(outcome.rollback_attempted);
    assert!(
        reopened.load(Ordering::SeqCst),
        "a failed rollback must reopen admissions for the old database"
    );
    // The old configuration write failed, so the disk configuration still
    // names the target while the running gateway serves the source.
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        target.url
    );
    let mut persisted = db_settings::read_transition(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(persisted.phase, TransitionPhase::Draining);
    assert!(persisted.rollback_attempted);

    // Startup must refuse to use the target while the retryable rollback is
    // still blocked, and leave the state pending for a later attempt.
    let error = db_settings::apply_startup_rollback(directory.path(), &mut persisted).unwrap_err();
    assert!(error.contains("could not be restored"), "{error}");
    let still = db_settings::read_transition(directory.path())
        .unwrap()
        .unwrap();
    assert_eq!(still.phase, TransitionPhase::Draining);
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        target.url
    );

    // Once writing the previous configuration succeeds, startup chooses the
    // source rather than the target.
    std::fs::remove_dir(directory.path().join("previous.db")).unwrap();
    db_settings::apply_startup_rollback(directory.path(), &mut persisted).unwrap();
    assert!(persisted.rollback_attempted);
    assert_eq!(
        db_settings::effective_config(directory.path()).unwrap().0,
        previous
    );
}

#[tokio::test]
async fn reconnect_to_the_active_database_is_refused_before_any_freeze() {
    let directory = tempdir().unwrap();
    let state = lifecycle_state(directory.path()).await;
    let previous = db_settings::sqlite_config("sepia.db").unwrap();
    let transition = db_settings::begin_transition(
        directory.path(),
        previous.clone(),
        previous.clone(),
        "connect",
    )
    .unwrap();
    let runtime = TestRuntime::new(true);
    let reopened = runtime.reopened.clone();
    let kept = runtime.kept_closed.clone();
    let restarted = runtime.restarted.clone();
    let outcome = database_admin::run_transition(state, runtime, transition, ()).await;
    assert_eq!(outcome.phase, TransitionPhase::Failed);
    assert!(!restarted.load(Ordering::SeqCst));
    assert!(reopened.load(Ordering::SeqCst));
    assert!(!kept.load(Ordering::SeqCst));
    assert_eq!(
        db_settings::load_config(directory.path())
            .unwrap()
            .unwrap()
            .url,
        previous.url
    );
}

// ---------------------------------------------------------------------------
// Opt-in real PostgreSQL migration
// ---------------------------------------------------------------------------

struct IsolatedPostgres {
    name: String,
    base_url: String,
    admin: AnyPool,
}

impl IsolatedPostgres {
    async fn create(base_url: &str) -> Result<Self, String> {
        sepia_gateway::database::install_drivers();
        let admin = AnyPoolOptions::new()
            .max_connections(1)
            .connect(base_url)
            .await
            .map_err(|error| format!("cannot connect to the PostgreSQL test server: {error}"))?;
        let name = format!(
            "sepia_test_switch_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..16]
        );
        sqlx::query(&format!("CREATE DATABASE \"{name}\""))
            .execute(&admin)
            .await
            .map_err(|error| format!("cannot create the temporary database {name}: {error}"))?;
        Ok(Self {
            name,
            base_url: base_url.to_string(),
            admin,
        })
    }

    fn url(&self) -> String {
        with_database(&self.base_url, &self.name)
    }

    async fn teardown(self) {
        let terminate = format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
             WHERE datname = '{}' AND pid <> pg_backend_pid()",
            self.name
        );
        let _ = sqlx::query(&terminate).execute(&self.admin).await;
        let _ = sqlx::query(&format!("DROP DATABASE IF EXISTS \"{}\"", self.name))
            .execute(&self.admin)
            .await;
        self.admin.close().await;
    }
}

fn configured_postgres_server() -> Option<String> {
    let value = std::env::var(POSTGRES_URL).unwrap_or_default();
    let url = value.trim();
    if url.is_empty() {
        eprintln!(
            "SKIPPED {POSTGRES_URL}: not set, so the database-switch PostgreSQL migration test \
             did not run."
        );
        return None;
    }
    let kind = DatabaseKind::from_url(url).unwrap();
    assert_eq!(kind, DatabaseKind::Postgres);
    assert!(
        database_name(url)
            .unwrap()
            .to_ascii_lowercase()
            .contains("test")
    );
    Some(url.to_string())
}

fn database_name(url: &str) -> Option<&str> {
    let without_query = url.split('?').next()?;
    let name = without_query.rsplit('/').next()?;
    (!name.is_empty()).then_some(name)
}

fn with_database(base: &str, name: &str) -> String {
    let (path, query) = match base.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (base, None),
    };
    let index = path.rfind('/').unwrap();
    let mut url = format!("{}/{}", &path[..index], name);
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_postgres_target_is_accepted_for_migration_and_receives_every_row() {
    let Some(base_url) = configured_postgres_server() else {
        return;
    };
    let isolated = IsolatedPostgres::create(&base_url)
        .await
        .unwrap_or_else(|error| panic!("cannot isolate the switch test database: {error}"));
    let target_url = isolated.url();
    let outcome = tokio::spawn(run_migration_switch(target_url)).await;
    isolated.teardown().await;
    match outcome {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("the migration switch task failed: {error}"),
    }
}

async fn run_migration_switch(target_url: String) {
    let directory = tempdir().unwrap();
    let keys = KeyStore::testing();
    let source = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    source.verify_keystore(&keys).await.unwrap();
    seed_admin(&source, "source-admin").await;
    let previous = db_settings::sqlite_config("sepia.db").unwrap();
    db_settings::save_config(directory.path(), &previous).unwrap();
    let target = DatabaseConfig {
        kind: DatabaseKind::Postgres,
        url: target_url.clone(),
    };
    // The hard gate must accept a truly empty PostgreSQL target even though it
    // cannot carry the source master-key marker (the draft gate required it,
    // making migration impossible).
    let preflight = db_settings::preflight(&target, directory.path(), &keys, "migrate")
        .await
        .unwrap_or_else(|error| panic!("preflight rejected an empty PostgreSQL target: {error}"));
    assert!(preflight.empty);
    assert_eq!(preflight.kind, DatabaseKind::Postgres);

    let mut state = AppState::for_testing(source.clone()).await;
    state.data_directory = directory.path().to_path_buf();
    let transition = db_settings::begin_transition(
        directory.path(),
        previous.clone(),
        target.clone(),
        "migrate",
    )
    .unwrap();
    let runtime = TestRuntime::new(true);
    let kept = runtime.kept_closed.clone();
    let reopened = runtime.reopened.clone();
    let result = database_admin::run_transition(state, runtime, transition, ()).await;
    assert_eq!(
        result.phase,
        TransitionPhase::Starting,
        "{}",
        result.message
    );
    assert!(kept.load(Ordering::SeqCst));
    assert!(!reopened.load(Ordering::SeqCst));

    let saved = db_settings::load_config(directory.path()).unwrap().unwrap();
    assert_eq!(saved.kind, DatabaseKind::Postgres);
    assert_eq!(saved.url, target_url);

    let imported = Store::connect_url(&target_url).await.unwrap();
    assert!(
        imported.initialized().await.unwrap(),
        "admins must be imported"
    );
    imported.verify_keystore(&keys).await.unwrap();

    // The source database is unchanged and still the previous configuration.
    assert!(source.initialized().await.unwrap());
    assert_eq!(previous.url, "sqlite://sepia.db");

    let users = imported.users().await.unwrap();
    assert!(users.iter().any(|user| user.username == "source-admin"));
}

#[tokio::test]
async fn migration_target_lock_loss_returns_without_stopping_the_source_gateway() {
    let Some(server) = configured_postgres_server() else {
        return;
    };
    let target = IsolatedPostgres::create(&server).await.unwrap();
    let config = DatabaseConfig {
        kind: DatabaseKind::Postgres,
        url: target.url(),
    };
    let mut lock = db_settings::acquire_migration_lock_raw(&config)
        .await
        .unwrap();
    let directory = tempdir().unwrap();
    let source = lifecycle_state(directory.path()).await;
    sqlx::query("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = $1 AND pid <> pg_backend_pid()")
        .bind(&target.name).execute(&target.admin).await.unwrap();
    tokio::time::timeout(Duration::from_secs(8), lock.wait_lost())
        .await
        .expect(
            "a lost migration lock must signal cancellation instead of exiting the source process",
        );
    assert!(source.store.initialized().await.unwrap());
    assert!(!source.maintenance().is_closed());
    drop(lock);
    target.teardown().await;
}
