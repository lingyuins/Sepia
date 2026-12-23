//! Restoring backups: every archive carries a portable SQLite snapshot, and a
//! restore replaces the active database from it inside one transaction.
//!
//! The SQLite round trips always run. PostgreSQL and MySQL run when
//! `SEPIA_TEST_POSTGRES_URL` / `SEPIA_TEST_MYSQL_URL` name a dedicated test
//! server; each then covers a server backup, a server restore, a SQLite
//! backup restored into the server, and a server backup restored into SQLite.

use std::{future::Future, path::Path, pin::Pin, time::Duration};

use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey, backup, database,
    restore,
    server::{AppState, app},
};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::net::TcpListener;

const ADMIN_PASSWORD: &str = "correct horse battery";
const RECOVERY_PHRASE: &str = "recovery phrase for the gateway archive";
const UPSTREAM_SECRET: &str = "sk-restore-upstream-secret";
const POSTGRES_URL: &str = "SEPIA_TEST_POSTGRES_URL";
const MYSQL_URL: &str = "SEPIA_TEST_MYSQL_URL";

/// Freezes and drains like the live gateway but never restarts the process.
/// Since nothing restarts it, the freeze ends with the run: the state is left
/// open, as the restarted process would be.
struct TestRuntime;

impl sepia_gateway::database_admin::TransitionRuntime for TestRuntime {
    type Operation = sepia_gateway::maintenance::OperationGuard;
    type Freeze = sepia_gateway::maintenance::FreezeGuard;

    fn try_operation(&self, state: &AppState) -> Result<Self::Operation, String> {
        state
            .maintenance()
            .try_operation()
            .map_err(|_| "another operation is active".to_string())
    }

    fn enter<'a>(
        &'a self,
        state: &'a AppState,
        drain: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Self::Freeze, String>> + Send + 'a>> {
        Box::pin(async move { state.maintenance().enter(drain).await })
    }

    fn keep_closed(&self, freeze: Self::Freeze) {
        drop(freeze);
    }

    fn restart<'a>(
        &'a self,
        _state: &'a AppState,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }
}

fn new_provider(name: &str, model: &str) -> NewProvider {
    NewProvider {
        name: name.into(),
        protocol: ProviderProtocol::OpenAI,
        endpoint: "https://example.test/v1".into(),
        models: vec![model.into()],
        plugin_id: None,
        mode: "single".into(),
        rewrite: Default::default(),
    }
}

async fn state_for(store: Store, directory: &Path, keys: KeyStore) -> AppState {
    let mut state = AppState::for_testing(store).await;
    state.data_directory = directory.to_path_buf();
    state.keys = keys;
    state
}

/// An administrator, a provider whose upstream secret is encrypted with the
/// gateway's master key, one route and one client key.
async fn seed(store: &Store, keys: &KeyStore, name: &str) {
    store.verify_keystore(keys).await.unwrap();
    store
        .bootstrap("admin", ADMIN_PASSWORD, "restore-test", "restore-test")
        .await
        .unwrap();
    let provider = store
        .create_provider(
            new_provider(name, "restore-model"),
            UPSTREAM_SECRET,
            &[(UPSTREAM_SECRET.to_string(), Vec::new())],
            keys,
        )
        .await
        .unwrap();
    store
        .create_route(NewRoute {
            slug: "restore-route".into(),
            name: "Restore route".into(),
            description: String::new(),
            patterns: vec!["restore-*".into()],
            provider_id: provider.id,
            model: "restore-model".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "restore-model".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    store
        .create_client_key(UpsertClientKey {
            name: "Restore key".into(),
            models: vec!["restore-*".into()],
            token_limit: 1_000,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: Some("sk-restore-client".into()),
        })
        .await
        .unwrap();
}

async fn create_backup(state: &AppState, include_bodies: bool) -> backup::BackupRecord {
    if !backup::recovery_configured(&state.data_directory) {
        backup::configure_recovery(&state.data_directory, &state.keys, RECOVERY_PHRASE).unwrap();
    }
    backup::create_backup(state, include_bodies).await.unwrap()
}

/// Registers an archive file with `state` and restores it exactly as the
/// management endpoint does, minus the process restart.
async fn restore_archive(state: &AppState, archive: &Path) -> restore::RestoreState {
    let uploads = state.data_directory.join("backups");
    std::fs::create_dir_all(&uploads).unwrap();
    let upload = uploads.join(".test-upload.part");
    std::fs::copy(archive, &upload).unwrap();
    let record = backup::import_archive(&state.data_directory, &upload, RECOVERY_PHRASE)
        .await
        .unwrap();
    let snapshot = uploads.join(format!(".{}.restore.db", record.id));
    let metadata = backup::decrypt_archive(
        &uploads.join(format!("{}.sepia", record.id)),
        &snapshot,
        RECOVERY_PHRASE,
    )
    .unwrap();
    restore::validate_restore_target(&snapshot, &state.store)
        .await
        .unwrap();
    let operation = state.maintenance().try_operation().unwrap();
    let started = restore::begin_restore(&state.data_directory, &record.id).unwrap();
    restore::run_restore(
        state.clone(),
        TestRuntime,
        started,
        snapshot,
        metadata.master_key(),
        metadata.settings,
        operation,
    )
    .await
}

async fn assert_seeded(store: &Store, keys: &KeyStore, name: &str) {
    let providers = store.providers().await.unwrap();
    assert_eq!(providers.len(), 1, "exactly the seeded provider survives");
    assert_eq!(providers[0].name, name);
    assert_eq!(store.routes().await.unwrap().len(), 1);
    assert_eq!(
        store.upstream_key(providers[0].id, keys).await.unwrap(),
        UPSTREAM_SECRET,
        "the upstream secret must decrypt with the restored key"
    );
    assert!(
        store
            .authenticate_client("sk-restore-client")
            .await
            .unwrap()
            .is_some()
    );
}

async fn serve(state: AppState) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(
        axum::serve(
            listener,
            app(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .into_future(),
    );
    format!("http://{address}")
}

/// Signs in over HTTP, which creates a stored session, and returns the
/// session cookie.
async fn login(base: &str, username: &str) -> String {
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/api/v1/auth/login"))
        .json(&json!({"username": username, "password": ADMIN_PASSWORD}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200, "login must succeed");
    response
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

// ---------------------------------------------------------------------------
// SQLite: always runs
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_replaces_the_active_database_with_the_backup() {
    let directory = tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    let state = state_for(store, directory.path(), KeyStore::testing()).await;
    seed(&state.store, &state.keys, "Original").await;
    let base = serve(state.clone()).await;
    let cookie = login(&base, "admin").await;
    let session = cookie.split_once('=').unwrap().1.to_string();
    assert!(state.store.session(&session).await.unwrap().is_some());
    let record = create_backup(&state, true).await;
    let archive = directory
        .path()
        .join("backups")
        .join(format!("{}.sepia", record.id));

    // Diverge after the backup: another provider and another client key.
    state
        .store
        .create_provider(
            new_provider("Added later", "later-model"),
            "sk-later",
            &[],
            &state.keys,
        )
        .await
        .unwrap();
    state
        .store
        .create_client_key(UpsertClientKey {
            name: "Later key".into(),
            models: vec!["*".into()],
            token_limit: 0,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: Some("sk-later-client".into()),
        })
        .await
        .unwrap();
    assert_eq!(state.store.providers().await.unwrap().len(), 2);

    let outcome = restore_archive(&state, &archive).await;
    assert_eq!(outcome.phase, "starting", "{}", outcome.message);
    assert!(
        outcome.message.contains("restarting"),
        "{}",
        outcome.message
    );
    assert_seeded(&state.store, &state.keys, "Original").await;
    assert!(
        state
            .store
            .authenticate_client("sk-later-client")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        !state
            .data_directory
            .join("restore-staged-master-key")
            .exists()
    );
    // The session the backup was taken with no longer opens the console.
    assert!(state.store.session(&session).await.unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_adopts_the_master_key_of_another_gateway() {
    // The restoring gateway uses the debug key store, so the installed key
    // lands in its temporary directory and never in the developer's keyring.
    unsafe { std::env::set_var("SEPIA_DEV_INSECURE_KEYSTORE", "1") };
    let source = tempdir().unwrap();
    let source_store = Store::connect(&source.path().join("sepia.db"))
        .await
        .unwrap();
    let source_state = state_for(source_store, source.path(), KeyStore::testing()).await;
    seed(
        &source_state.store,
        &source_state.keys,
        "From the old machine",
    )
    .await;
    let record = create_backup(&source_state, true).await;
    let archive = source
        .path()
        .join("backups")
        .join(format!("{}.sepia", record.id));

    // A second gateway with its own master key and its own administrator.
    let target = tempdir().unwrap();
    let target_store = Store::connect(&target.path().join("sepia.db"))
        .await
        .unwrap();
    let target_keys = KeyStore::from_backup_master([9; 32]);
    let target_state = state_for(target_store, target.path(), target_keys.clone()).await;
    target_state
        .store
        .verify_keystore(&target_keys)
        .await
        .unwrap();
    target_state
        .store
        .bootstrap("newadmin", ADMIN_PASSWORD, "t", "t")
        .await
        .unwrap();

    let outcome = restore_archive(&target_state, &archive).await;
    assert_eq!(outcome.phase, "starting", "{}", outcome.message);

    let restored_key = KeyStore::from_backup_master([7; 32]);
    assert_seeded(&target_state.store, &restored_key, "From the old machine").await;
    target_state
        .store
        .verify_keystore(&restored_key)
        .await
        .expect("the database marker must open with the backup's key");
    // The backup's own settings travel with it: the new gateway keeps the
    // recovery phrase and can schedule backups without any further setup.
    assert!(backup::recovery_configured(target.path()));
    let carried = backup::config(target.path());
    let expected = backup::config(source.path());
    assert_eq!(
        (
            carried.daily_time.clone(),
            carried.keep_daily,
            carried.max_bytes
        ),
        (
            expected.daily_time.clone(),
            expected.keep_daily,
            expected.max_bytes
        )
    );
    assert!(
        !outcome.message.contains("could not be restored"),
        "{}",
        outcome.message
    );
    use base64::Engine;
    let installed = std::fs::read_to_string(target.path().join("development-master-key"))
        .expect("the backup's key must be installed where the gateway loads it");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(installed.trim())
            .unwrap(),
        vec![7u8; 32]
    );
    assert!(!target.path().join("restore-staged-master-key").exists());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_without_an_administrator_is_refused_before_anything_is_replaced() {
    let directory = tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    let state = state_for(store, directory.path(), KeyStore::testing()).await;
    seed(&state.store, &state.keys, "Original").await;
    let record = create_backup(&state, true).await;
    let archive = directory
        .path()
        .join("backups")
        .join(format!("{}.sepia", record.id));

    // Re-encrypt the record's archive with a snapshot of an uninitialized
    // gateway: valid, decryptable, but nothing to sign in with.
    let empty = tempdir().unwrap();
    let empty_store = Store::connect(&empty.path().join("sepia.db"))
        .await
        .unwrap();
    empty_store
        .verify_keystore(&KeyStore::testing())
        .await
        .unwrap();
    let snapshot = empty.path().join("snapshot.db");
    backup::sqlite_snapshot(&empty.path().join("sepia.db"), &snapshot)
        .await
        .unwrap();
    let replacement = empty.path().join("replacement.sepia");
    backup::encrypt_archive(&snapshot, &replacement, RECOVERY_PHRASE, &[7u8; 32]).unwrap();
    std::fs::copy(&replacement, &archive).unwrap();

    // The restore check answers the same question the restore does: this
    // archive is intact, but it cannot be restored here.
    let base = serve(state.clone()).await;
    let admin = login(&base, "admin").await;
    let checked = reqwest::Client::new()
        .post(format!("{base}/api/v1/backups/{}/restore-check", record.id))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        checked.status(),
        400,
        "an archive without an administrator is not restorable"
    );

    // The endpoint's preflight refuses it before any row is touched.
    let staged = directory
        .path()
        .join("backups")
        .join(format!(".{}.preflight.db", record.id));
    backup::decrypt_archive(&archive, &staged, RECOVERY_PHRASE).unwrap();
    let refused = restore::validate_restore_target(&staged, &state.store).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_seeded(&state.store, &state.keys, "Original").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_engine_generic_copy_round_trips_through_sqlite() {
    // The code path the server engines take, with SQLite on both sides.
    let source = tempdir().unwrap();
    let store = Store::connect(&source.path().join("sepia.db"))
        .await
        .unwrap();
    let state = state_for(store, source.path(), KeyStore::testing()).await;
    seed(&state.store, &state.keys, "Generic").await;
    let snapshot = source.path().join("generic-snapshot.db");
    restore::snapshot_from_store(&state.store, &snapshot)
        .await
        .unwrap();

    let target = tempdir().unwrap();
    let target_store = Store::connect(&target.path().join("sepia.db"))
        .await
        .unwrap();
    target_store
        .verify_keystore(&KeyStore::testing())
        .await
        .unwrap();
    let mut tables = 0usize;
    let summary = restore::replace_from_snapshot(
        &snapshot,
        &target_store,
        &KeyStore::testing(),
        &mut |_, _, _| tables += 1,
    )
    .await
    .unwrap();
    assert!(summary.total_rows > 0);
    assert_eq!(tables, summary.tables.len());
    assert_seeded(&target_store, &KeyStore::testing(), "Generic").await;
}

// ---------------------------------------------------------------------------
// Management endpoints
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_endpoints_reject_bad_input_without_disturbing_the_database() {
    let directory = tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    let state = state_for(store, directory.path(), KeyStore::testing()).await;
    seed(&state.store, &state.keys, "Original").await;
    let record = create_backup(&state, true).await;
    let base = serve(state.clone()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();

    let wrong = client
        .post(format!("{base}/api/v1/backups/{}/restore", record.id))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": "wrong recovery phrase", "confirm": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 400);

    let unconfirmed = client
        .post(format!("{base}/api/v1/backups/{}/restore", record.id))
        .header("cookie", &admin)
        .json(&json!({"recovery_password": RECOVERY_PHRASE, "confirm": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(unconfirmed.status(), 400);

    state
        .store
        .create_user(
            "viewer",
            ADMIN_PASSWORD,
            sepia_gateway::store::UserRole::Viewer,
        )
        .await
        .unwrap();
    let viewer_cookie = login(&base, "viewer").await;
    let forbidden = client
        .post(format!("{base}/api/v1/backups/{}/restore", record.id))
        .header("cookie", &viewer_cookie)
        .json(&json!({"recovery_password": RECOVERY_PHRASE, "confirm": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden.status(), 403);

    let status = client
        .get(format!("{base}/api/v1/backups/restore/{}", "0".repeat(32)))
        .send()
        .await
        .unwrap();
    assert_eq!(status.status(), 404);
    assert!(
        restore::read_restore_state(&state.data_directory)
            .unwrap()
            .is_none(),
        "no restore may have started"
    );
    assert_seeded(&state.store, &state.keys, "Original").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_backup_file_is_uploaded_in_chunks_and_registered_as_a_local_backup() {
    let directory = tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    let state = state_for(store, directory.path(), KeyStore::testing()).await;
    seed(&state.store, &state.keys, "Original").await;
    let record = create_backup(&state, true).await;
    let bytes = std::fs::read(
        directory
            .path()
            .join("backups")
            .join(format!("{}.sepia", record.id)),
    )
    .unwrap();
    let base = serve(state.clone()).await;
    let admin = login(&base, "admin").await;
    let client = reqwest::Client::new();

    // No administrator session: the import is closed on an initialized gateway.
    let closed = client
        .post(format!("{base}/api/v1/backups/import/begin"))
        .json(&json!({"total_bytes": bytes.len()}))
        .send()
        .await
        .unwrap();
    assert_eq!(closed.status(), 401);

    let begun: Value = client
        .post(format!("{base}/api/v1/backups/import/begin"))
        .header("cookie", &admin)
        .json(&json!({"total_bytes": bytes.len()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let upload = begun["upload_id"].as_str().unwrap().to_string();
    assert_eq!(upload.len(), 32);

    // The upload id alone authorises nothing: a chunk or an abort needs the
    // same caller that started the upload.
    let foreign = client
        .post(format!(
            "{base}/api/v1/backups/import/chunk?upload_id={upload}&offset=0"
        ))
        .body(bytes[..16].to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), 401);
    let foreign_abort = client
        .delete(format!(
            "{base}/api/v1/backups/import/abort?upload_id={upload}&offset=0"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(foreign_abort.status(), 401);

    // Another upload started meanwhile leaves this one in place.
    let other: Value = client
        .post(format!("{base}/api/v1/backups/import/begin"))
        .header("cookie", &admin)
        .json(&json!({"total_bytes": bytes.len()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(other["upload_id"].as_str().unwrap(), upload);

    // A chunk at the wrong offset is refused and changes nothing.
    let misplaced = client
        .post(format!(
            "{base}/api/v1/backups/import/chunk?upload_id={upload}&offset=17"
        ))
        .header("cookie", &admin)
        .body(bytes[..16].to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(misplaced.status(), 409);

    let half = bytes.len() / 2;
    for (offset, slice) in [(0, &bytes[..half]), (half, &bytes[half..])] {
        let accepted: Value = client
            .post(format!(
                "{base}/api/v1/backups/import/chunk?upload_id={upload}&offset={offset}"
            ))
            .header("cookie", &admin)
            .body(slice.to_vec())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            accepted["bytes"].as_u64().unwrap() as usize,
            offset + slice.len()
        );
    }

    // The wrong phrase rejects the archive and discards the upload.
    let rejected = client
        .post(format!("{base}/api/v1/backups/import/finish"))
        .header("cookie", &admin)
        .json(&json!({"upload_id": upload, "recovery_password": "wrong recovery phrase"}))
        .send()
        .await
        .unwrap();
    assert_eq!(rejected.status(), 400);
    assert!(
        !directory
            .path()
            .join("backups")
            .join(format!(".upload-{upload}.part"))
            .exists()
    );
    assert_eq!(backup::list(&state.data_directory).len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninitialized_gateway_accepts_upload_chunks_only_with_its_bootstrap_token() {
    let directory = tempdir().unwrap();
    let store = Store::connect(&directory.path().join("sepia.db"))
        .await
        .unwrap();
    store.verify_keystore(&KeyStore::testing()).await.unwrap();
    let mut state = state_for(store, directory.path(), KeyStore::testing()).await;
    state.bootstrap_token = "sepia_bootstrap_restore".into();
    let base = serve(state.clone()).await;
    let client = reqwest::Client::new();

    let begun: Value = client
        .post(format!("{base}/api/v1/backups/import/begin"))
        .json(&json!({"total_bytes": 8, "token": "sepia_bootstrap_restore"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let upload = begun["upload_id"].as_str().unwrap().to_string();
    let chunk = format!("{base}/api/v1/backups/import/chunk?upload_id={upload}&offset=0");

    // The chunk body is raw archive bytes, so the token travels in a header;
    // the upload id alone authorises nothing.
    let anonymous = client.post(&chunk).body(vec![0u8; 8]).send().await.unwrap();
    assert_eq!(anonymous.status(), 401);
    let wrong = client
        .post(&chunk)
        .header("x-sepia-bootstrap-token", "not the token")
        .body(vec![0u8; 8])
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    let accepted: Value = client
        .post(&chunk)
        .header("x-sepia-bootstrap-token", "sepia_bootstrap_restore")
        .body(vec![0u8; 8])
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(accepted["bytes"], 8);
    let aborted = client
        .delete(format!(
            "{base}/api/v1/backups/import/abort?upload_id={upload}&offset=0"
        ))
        .header("x-sepia-bootstrap-token", "sepia_bootstrap_restore")
        .send()
        .await
        .unwrap();
    assert_eq!(aborted.status(), 204);
    assert!(
        !directory
            .path()
            .join("backups")
            .join(format!(".upload-{upload}.part"))
            .exists()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_key_stage_lifts_the_maintenance_freeze() {
    let source = tempdir().unwrap();
    let source_store = Store::connect(&source.path().join("sepia.db"))
        .await
        .unwrap();
    let source_state = state_for(source_store, source.path(), KeyStore::testing()).await;
    seed(&source_state.store, &source_state.keys, "From the backup").await;
    let record = create_backup(&source_state, true).await;
    let archive = source
        .path()
        .join("backups")
        .join(format!("{}.sepia", record.id));

    // A gateway with another master key, and a directory where the staged key
    // would be written: staging it fails before the database is touched.
    let target = tempdir().unwrap();
    let target_store = Store::connect(&target.path().join("sepia.db"))
        .await
        .unwrap();
    let target_keys = KeyStore::from_backup_master([9; 32]);
    let target_state = state_for(target_store, target.path(), target_keys.clone()).await;
    target_state
        .store
        .verify_keystore(&target_keys)
        .await
        .unwrap();
    target_state
        .store
        .bootstrap("newadmin", ADMIN_PASSWORD, "t", "t")
        .await
        .unwrap();
    std::fs::create_dir(target.path().join("restore-staged-master-key")).unwrap();

    let outcome = restore_archive(&target_state, &archive).await;
    assert_eq!(outcome.phase, "failed", "{}", outcome.message);
    let users = target_state.store.users().await.unwrap();
    assert_eq!(users.len(), 1, "the backup's administrator must not arrive");
    assert_eq!(users[0].username, "newadmin");
    assert!(
        target_state.maintenance().try_activity().is_some(),
        "a restore that never touched the database must not leave admission frozen"
    );
    assert!(
        target_state.maintenance().try_operation().is_ok(),
        "the operation slot must be free again"
    );
}

// ---------------------------------------------------------------------------
// Server engines (opt-in)
// ---------------------------------------------------------------------------

fn configured_test_server(variable: &str, expected: database::DatabaseKind) -> Option<String> {
    let url = std::env::var(variable)
        .unwrap_or_default()
        .trim()
        .to_string();
    if url.is_empty() {
        eprintln!(
            "SKIPPED {variable}: not set; this engine's backup and restore contract did not run."
        );
        return None;
    }
    assert_eq!(
        database::DatabaseKind::from_url(&url).ok(),
        Some(expected),
        "{variable} must use a {expected:?} URL"
    );
    let name = url.split('?').next().unwrap().rsplit('/').next().unwrap();
    assert!(
        name.to_ascii_lowercase().contains("test"),
        "{variable} must name a dedicated test database"
    );
    Some(url)
}

struct ServerDatabase {
    kind: database::DatabaseKind,
    name: String,
    admin: sqlx::AnyPool,
}

impl ServerDatabase {
    async fn create(kind: database::DatabaseKind, base_url: &str) -> Self {
        database::install_drivers();
        let admin = sqlx::any::AnyPoolOptions::new()
            .max_connections(1)
            .connect(base_url)
            .await
            .expect("connect to the test server");
        let name = format!(
            "sepia_test_{}",
            &uuid::Uuid::new_v4().simple().to_string()[..16]
        );
        let statement = match kind {
            database::DatabaseKind::Postgres => format!("CREATE DATABASE \"{name}\""),
            database::DatabaseKind::MySql => {
                format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_bin")
            }
            database::DatabaseKind::Sqlite => unreachable!(),
        };
        sqlx::query(&statement)
            .execute(&admin)
            .await
            .expect("create the temporary test database");
        Self { kind, name, admin }
    }

    fn url(&self, base_url: &str) -> String {
        let (path, query) = match base_url.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (base_url, None),
        };
        let index = path.rfind('/').expect("the URL names a database");
        let mut url = format!("{}/{}", &path[..index], self.name);
        if let Some(query) = query {
            url.push('?');
            url.push_str(query);
        }
        url
    }

    async fn drop(self) {
        for _ in 0..5 {
            if self.kind == database::DatabaseKind::Postgres {
                let terminate = format!(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                     WHERE datname = '{}' AND pid <> pg_backend_pid()",
                    self.name
                );
                let _ = sqlx::query(&terminate).execute(&self.admin).await;
            }
            let drop = match self.kind {
                database::DatabaseKind::Postgres => {
                    format!("DROP DATABASE IF EXISTS \"{}\"", self.name)
                }
                _ => format!("DROP DATABASE IF EXISTS `{}`", self.name),
            };
            if sqlx::query(&drop).execute(&self.admin).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_backup_and_restore_when_test_server_configured() {
    let Some(base_url) = configured_test_server(POSTGRES_URL, database::DatabaseKind::Postgres)
    else {
        return;
    };
    server_round_trip(database::DatabaseKind::Postgres, &base_url).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mysql_backup_and_restore_when_test_server_configured() {
    let Some(base_url) = configured_test_server(MYSQL_URL, database::DatabaseKind::MySql) else {
        return;
    };
    server_round_trip(database::DatabaseKind::MySql, &base_url).await;
}

async fn server_round_trip(kind: database::DatabaseKind, base_url: &str) {
    let isolated = ServerDatabase::create(kind, base_url).await;
    let url = isolated.url(base_url);
    let server_dir = tempdir().unwrap();
    let server_store = Store::connect_url(&url).await.unwrap();
    let server = state_for(server_store, server_dir.path(), KeyStore::testing()).await;
    seed(&server.store, &server.keys, "Server").await;

    // 1. A server backup restores into the same server database.
    let record = create_backup(&server, true).await;
    let server_archive = server_dir
        .path()
        .join("backups")
        .join(format!("{}.sepia", record.id));
    server
        .store
        .create_provider(
            new_provider("Added later", "later-model"),
            "sk-later",
            &[],
            &server.keys,
        )
        .await
        .unwrap();
    let outcome = restore_archive(&server, &server_archive).await;
    assert_eq!(outcome.phase, "starting", "{}", outcome.message);
    assert_seeded(&server.store, &server.keys, "Server").await;

    // 2. The same archive restores into a plain SQLite gateway.
    let sqlite_dir = tempdir().unwrap();
    let sqlite_store = Store::connect(&sqlite_dir.path().join("sepia.db"))
        .await
        .unwrap();
    let sqlite = state_for(sqlite_store, sqlite_dir.path(), KeyStore::testing()).await;
    let outcome = restore_archive(&sqlite, &server_archive).await;
    assert_eq!(outcome.phase, "starting", "{}", outcome.message);
    assert_seeded(&sqlite.store, &sqlite.keys, "Server").await;

    // 3. A SQLite backup restores into the server database.
    let record = create_backup(&sqlite, true).await;
    let sqlite_archive = sqlite_dir
        .path()
        .join("backups")
        .join(format!("{}.sepia", record.id));
    let outcome = restore_archive(&server, &sqlite_archive).await;
    assert_eq!(outcome.phase, "starting", "{}", outcome.message);
    assert_seeded(&server.store, &server.keys, "Server").await;

    isolated.drop().await;
}
