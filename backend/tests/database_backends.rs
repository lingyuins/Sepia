//! Portable storage-backend contract for the three supported databases.
//!
//! One runner (`backend_contract`) exercises the real `Store` + `AppState`
//! surface against:
//!
//! * a throwaway SQLite file (always runs),
//! * PostgreSQL, when `SEPIA_TEST_POSTGRES_URL` names a dedicated test server,
//! * MySQL, when `SEPIA_TEST_MYSQL_URL` names a dedicated test server.
//!
//! A remote run creates an empty temporary database on that server, lets the
//! gateway run every migration from scratch, and drops only the database it
//! created (terminating that database's own sessions first on PostgreSQL). The
//! configured URL is refused unless its database name is recognizably a test
//! database, so a production server can never be touched by accident. Without
//! the environment variable the remote test reports an explicit SKIPPED line
//! and leaves the backend unexercised, which is visible in `--nocapture` logs.

#[path = "support/group_events.rs"]
mod group_events;
#[path = "support/scheduled_proxy.rs"]
mod scheduled_proxy;

use sepia_gateway::{
    KeyStore, NewProvider, NewRoute, ProviderProtocol, Store, UpsertClientKey,
    database::{DatabaseKind, install_drivers},
    observability::NewAttempt,
    plugin::Manifest,
    server::AppState,
    store::PluginRecord,
};
use serde_json::json;

const SQLITE_FILE: &str = "backend-contract.db";
const POSTGRES_URL: &str = "SEPIA_TEST_POSTGRES_URL";
const MYSQL_URL: &str = "SEPIA_TEST_MYSQL_URL";
const BOOTSTRAP_TOKEN: &str = "contract-bootstrap-token";

// ---------------------------------------------------------------------------
// Fresh database per run
// ---------------------------------------------------------------------------

/// Where the contract opens its store. Remote variants point at a temporary
/// database that `IsolatedDatabase` creates and later drops.
enum Backend {
    Sqlite(tempfile::TempDir),
    Server(String),
}

impl Backend {
    /// The positional placeholders a raw statement on a second connection
    /// takes on this engine (sqlx's Any driver does not translate `?` for
    /// PostgreSQL).
    fn marks(&self, count: usize) -> Vec<String> {
        match self {
            Self::Server(url) if url.starts_with("postgres") => {
                (1..=count).map(|n| format!("${n}")).collect()
            }
            _ => vec!["?".to_string(); count],
        }
    }

    /// A second connection to the same database, for rows the gateway's own
    /// API never writes (a request placed in an already closed hour).
    fn url(&self) -> String {
        match self {
            Self::Sqlite(directory) => {
                // The gateway's own SQLite URL shape (`Store::connect`).
                let path = directory
                    .path()
                    .join(SQLITE_FILE)
                    .display()
                    .to_string()
                    .replace('\\', "/");
                #[cfg(windows)]
                return format!("sqlite:///{}?mode=rwc", path.trim_start_matches('/'));
                #[cfg(not(windows))]
                format!("sqlite://{path}?mode=rwc")
            }
            Self::Server(url) => url.clone(),
        }
    }

    async fn connect(&self) -> Store {
        match self {
            Self::Sqlite(directory) => Store::connect(&directory.path().join(SQLITE_FILE)).await,
            Self::Server(url) => Store::connect_url(url).await,
        }
        .unwrap_or_else(|error| panic!("the backend cannot open a fresh database: {error}"))
    }
}

/// A database created by this test on a shared test server. `teardown` drops
/// only this database; nothing else on the server is read or written.
struct IsolatedDatabase {
    kind: DatabaseKind,
    name: String,
    base_url: String,
    admin: sqlx::AnyPool,
}

impl IsolatedDatabase {
    async fn create(kind: DatabaseKind, base_url: &str) -> Result<Self, String> {
        install_drivers();
        let admin = sqlx::any::AnyPoolOptions::new()
            .max_connections(1)
            .connect(base_url)
            .await
            .map_err(|error| format!("cannot connect to the test server: {error}"))?;
        let name = temporary_database_name(kind);
        let statement = match kind {
            DatabaseKind::Postgres => format!("CREATE DATABASE \"{name}\""),
            DatabaseKind::MySql => {
                format!("CREATE DATABASE `{name}` CHARACTER SET utf8mb4 COLLATE utf8mb4_bin")
            }
            DatabaseKind::Sqlite => {
                return Err("SQLite does not need a temporary server database".into());
            }
        };
        sqlx::query(&statement)
            .execute(&admin)
            .await
            .map_err(|error| {
                format!(
                    "cannot create the temporary test database {name}: {error} \
                     (the URL's user needs permission to create databases)"
                )
            })?;
        Ok(Self {
            kind,
            name,
            base_url: base_url.to_string(),
            admin,
        })
    }

    fn url(&self) -> String {
        with_database(&self.base_url, &self.name)
    }

    /// Best-effort cleanup of exactly the database this test created. The
    /// store's own pool is already closed (the contract task finished) except
    /// for leaked connections, which PostgreSQL is forced to release because
    /// `DROP DATABASE` refuses to run while sessions are attached.
    async fn teardown(self) {
        let dropped = match self.kind {
            DatabaseKind::Postgres => self.drop_postgres().await,
            DatabaseKind::MySql => {
                let statement = format!("DROP DATABASE IF EXISTS `{}`", self.name);
                sqlx::query(&statement)
                    .execute(&self.admin)
                    .await
                    .map(|_| ())
            }
            DatabaseKind::Sqlite => Ok(()),
        };
        if let Err(error) = dropped {
            eprintln!(
                "cleanup: could not drop the temporary database {}: {error}",
                self.name
            );
        }
        self.admin.close().await;
    }

    async fn drop_postgres(&self) -> Result<(), sqlx::Error> {
        let mut last_error = None;
        for _ in 0..5 {
            let terminate = format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = '{}' AND pid <> pg_backend_pid()",
                self.name
            );
            let _ = sqlx::query(&terminate).execute(&self.admin).await;
            let drop = format!("DROP DATABASE IF EXISTS \"{}\"", self.name);
            match sqlx::query(&drop).execute(&self.admin).await {
                Ok(_) => return Ok(()),
                Err(error) => {
                    last_error = Some(error);
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                }
            }
        }
        Err(last_error.expect("the drop loop either returned or recorded an error"))
    }
}

fn temporary_database_name(kind: DatabaseKind) -> String {
    let label = match kind {
        DatabaseKind::Postgres => "pg",
        DatabaseKind::MySql => "mysql",
        DatabaseKind::Sqlite => "sqlite",
    };
    format!(
        "sepia_test_{label}_{}",
        &uuid::Uuid::new_v4().simple().to_string()[..16]
    )
}

/// The database name a server URL points at. Generated test databases are
/// plain ASCII, so the raw path segment is enough.
fn database_name(url: &str) -> Option<&str> {
    let without_query = url.split('?').next()?;
    let name = without_query.rsplit('/').next()?;
    (!name.is_empty()).then_some(name)
}

/// Swap the database path of a server URL, preserving credentials, host, port
/// and query parameters (TLS settings and the like).
fn with_database(base: &str, name: &str) -> String {
    let (path, query) = match base.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (base, None),
    };
    let index = path
        .rfind('/')
        .unwrap_or_else(|| panic!("test database URL must include a database path: {base}"));
    let mut url = format!("{}/{}", &path[..index], name);
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}

/// Return the configured server URL, or `None` after an explicit skip notice.
/// A URL that is not recognizably a dedicated test database panics before any
/// database is created, so a mistyped production URL cannot be touched.
fn configured_test_server(variable: &str, expected: DatabaseKind) -> Option<String> {
    let value = std::env::var(variable).unwrap_or_default();
    let url = value.trim();
    if url.is_empty() {
        eprintln!(
            "SKIPPED {variable}: not set, so the {expected:?} backend contract did not run. \
             Set it to a dedicated test database URL (database name containing \"test\") to \
             exercise this backend."
        );
        return None;
    }
    let kind = DatabaseKind::from_url(url)
        .unwrap_or_else(|error| panic!("{variable} is not a usable database URL: {error}"));
    assert_eq!(
        kind, expected,
        "{variable} must use a {expected:?} URL scheme, got {url}"
    );
    let name = database_name(url)
        .unwrap_or_else(|| panic!("{variable} must include a database name: {url}"));
    assert!(
        name.to_ascii_lowercase().contains("test"),
        "{variable} points at database {name:?}, which is not recognizably a dedicated test \
         database; refusing to create temporary databases on what may be a production server. \
         Use a database name containing \"test\" (for example sepia_test)."
    );
    Some(url.to_string())
}

// ---------------------------------------------------------------------------
// Test entry points
// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_backend_contract() {
    let outcome = tokio::spawn(async {
        let directory = tempfile::tempdir().expect("a temporary directory for the SQLite file");
        backend_contract(Backend::Sqlite(directory)).await;
    })
    .await;
    report(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_backend_contract_when_test_server_configured() {
    let Some(base_url) = configured_test_server(POSTGRES_URL, DatabaseKind::Postgres) else {
        return;
    };
    run_remote_contract(DatabaseKind::Postgres, "PostgreSQL", &base_url).await;
}

#[tokio::test]
async fn postgres_mcp_audit_key_cleanup() {
    let Some(base_url) = configured_test_server(POSTGRES_URL, DatabaseKind::Postgres) else {
        return;
    };
    let isolated = IsolatedDatabase::create(DatabaseKind::Postgres, &base_url)
        .await
        .unwrap();
    let url = isolated.url();
    let outcome = tokio::spawn(async move {
        let store = Store::connect_url(&url).await.unwrap();
        let pool = sqlx::PgPool::connect(&url).await.unwrap();
        let indexed: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM pg_index i
             JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = i.indkey[0]
             WHERE i.indrelid = 'mcp_audit'::regclass AND a.attname = 'client_key_id'
             AND i.indisvalid AND i.indpred IS NULL)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert!(indexed, "missing index on mcp_audit(client_key_id)");
        let key = sqlx::query_scalar::<_, i64>(
            "INSERT INTO client_keys (token_hash,name,models,token_limit,max_amount_micros,rpm,tpm)
             VALUES ('test','audit','[]',0,0,0,0) RETURNING id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO mcp_audit (client_key_id,key_name,tool,ok,created_at)
             VALUES ($1,'audit','test',TRUE,'2026-01-01')",
        )
        .bind(key)
        .execute(&pool)
        .await
        .unwrap();
        assert!(store.finish_delete_client_key(key).await.unwrap());
        let detached: Option<i64> = sqlx::query_scalar("SELECT client_key_id FROM mcp_audit")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(detached, None);
    })
    .await;
    isolated.teardown().await;
    report(outcome);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mysql_backend_contract_when_test_server_configured() {
    let Some(base_url) = configured_test_server(MYSQL_URL, DatabaseKind::MySql) else {
        return;
    };
    run_remote_contract(DatabaseKind::MySql, "MySQL", &base_url).await;
}

async fn run_remote_contract(kind: DatabaseKind, label: &str, base_url: &str) {
    let isolated = IsolatedDatabase::create(kind, base_url)
        .await
        .unwrap_or_else(|error| panic!("{label}: cannot isolate the test database: {error}"));
    let url = isolated.url();
    // Run the contract in its own task so a failing assertion still unwinds
    // the store before the temp database is dropped.
    let outcome = tokio::spawn(backend_contract(Backend::Server(url))).await;
    isolated.teardown().await;
    report(outcome);
}

fn report(outcome: Result<(), tokio::task::JoinError>) {
    match outcome {
        Ok(()) => {}
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("the backend contract task failed: {error}"),
    }
}

// ---------------------------------------------------------------------------
// The contract
// ---------------------------------------------------------------------------

async fn assert_model_sync_toggle(state: AppState, session: &str, provider_id: i64) {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let router = sepia_gateway::server::app(state);
    let cookie = format!("sepia_session={session}");
    for enabled in [true, false] {
        let update = Request::put(format!("/api/v1/providers/{provider_id}/model-sync"))
            .header("cookie", &cookie)
            .header("content-type", "application/json")
            .body(Body::from(json!({"enabled": enabled}).to_string()))
            .unwrap();
        let saved = router.clone().oneshot(update).await.unwrap();
        assert_eq!(saved.status(), 200);

        let list = Request::get("/api/v1/providers")
            .header("cookie", &cookie)
            .body(Body::empty())
            .unwrap();
        let response = router.clone().oneshot(list).await.unwrap();
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(status, 200, "enabled={enabled}: {body:?}");
        let providers: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(providers[0]["id"], provider_id);
        assert_eq!(providers[0]["auto_sync_models"], enabled);
    }
}

/// The enable endpoints of a provider, a route and a client key name an id
/// that does not exist (404) instead of reporting a change that never
/// happened, and they still find a row whose value the update leaves as it is.
async fn assert_enable_endpoints_reject_a_missing_resource(
    state: AppState,
    session: &str,
    provider_id: i64,
    route_id: i64,
    key_id: i64,
) {
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    let cookie = format!("sepia_session={session}");
    let set_enabled = |resource: &str, id: i64, enabled: bool| {
        Request::post(format!("/api/v1/{resource}/{id}/enabled"))
            .header("cookie", &cookie)
            .header("content-type", "application/json")
            .body(Body::from(json!({"enabled": enabled}).to_string()))
            .unwrap()
    };
    let resources = [
        ("providers", provider_id, "provider not found"),
        ("routes", route_id, "route not found"),
        ("keys", key_id, "client key not found"),
    ];
    let router = sepia_gateway::server::app(state.clone());
    let snapshot = state.snapshots.get();
    for (resource, _, message) in resources {
        let response = router
            .clone()
            .oneshot(set_enabled(resource, 999_999_999, true))
            .await
            .unwrap();
        assert_eq!(response.status(), 404, "{resource}");
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            json!({"error": {"message": message}}),
            "{resource}"
        );
        // Nothing was saved, so the runtime snapshot was not replaced.
        assert!(
            std::sync::Arc::ptr_eq(&snapshot, &state.snapshots.get()),
            "{resource}"
        );
    }
    // A row is found even when the update leaves its value unchanged: on
    // MySQL an affected-row count of zero would otherwise read as missing.
    let store = &state.store;
    for enabled in [false, false, true, true] {
        for (resource, id, _) in resources {
            let response = router
                .clone()
                .oneshot(set_enabled(resource, id, enabled))
                .await
                .unwrap();
            assert_eq!(response.status(), 200, "{resource} enabled={enabled}");
        }
        assert_eq!(
            store.provider(provider_id).await.unwrap().enabled,
            enabled,
            "provider"
        );
        assert_eq!(
            store.route_by_id(route_id).await.unwrap().unwrap().enabled,
            enabled,
            "route"
        );
        let key = store
            .client_keys()
            .await
            .unwrap()
            .into_iter()
            .find(|key| key.id == key_id)
            .unwrap();
        assert_eq!(key.enabled, enabled, "client key");
    }
}

async fn assert_scheduled_entry_races(backend: &Backend, state: &AppState, session: &str) {
    use axum::{Router, body::Body, http::Request, routing::get};
    use sepia_gateway::proxy_refresh::refresh_scheduled_subscription;
    use std::sync::{Arc, Mutex};
    use tokio::{sync::broadcast::error::TryRecvError, time::Duration};
    use tower::ServiceExt;

    let Backend::Server(url) = backend else {
        return; // SQLite already holds the writer lock before reading entries.
    };
    let side = sqlx::any::AnyPoolOptions::new()
        .max_connections(2)
        .connect(url)
        .await
        .unwrap();
    let store = &state.store;
    let pool = store
        .create_proxy_pool("Concurrent edits", 3, 60)
        .await
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let first = "http://127.0.0.1:8002";
    let pair = |revision| format!("{first}\n{}", scheduled_proxy::plain_node(revision));
    let body = Arc::new(Mutex::new(pair(1)));
    let response = body.clone();
    let app = Router::new().route(
        "/",
        get(move || async move { response.lock().unwrap().clone() }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let feed = format!("http://{}/", listener.local_addr().unwrap());
    let server = tokio::spawn(axum::serve(listener, app).into_future());
    let sub = store
        .create_proxy_subscription(pool.id, &feed, "raw", 3600, true)
        .await
        .unwrap();
    store
        .refresh_proxy_subscription(
            sub.id,
            &client,
            &state.keys,
            None,
            &sepia_gateway::traffic::TrafficMeter::new(),
        )
        .await
        .unwrap();
    let initial = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(initial.len(), 2);
    assert!(initial[1].has_secret);
    let refresh = || refresh_scheduled_subscription(state, sub.id, &client);
    let mark = &backend.marks(1)[0];
    let probe = format!("SELECT id FROM proxy_entries WHERE id = {mark} FOR UPDATE SKIP LOCKED");
    let clear = format!(
        "UPDATE proxy_entries SET secret_nonce = NULL, secret_ciphertext = NULL WHERE id = {mark}"
    );
    let delete = format!("DELETE FROM proxy_entries WHERE id = {mark}");

    // Hold the second row with a direct write outside the shared lock.
    let hold_entry = async |sql: &str, target: i64| {
        let mut edit = side.begin().await.unwrap();
        let result = sqlx::query(sql)
            .bind(target)
            .execute(&mut *edit)
            .await
            .unwrap();
        assert_eq!(result.rows_affected(), 1);
        edit
    };
    let race = async |sql: &str, target: i64, input: String, expected: bool| {
        *body.lock().unwrap() = input;
        let before = store.config_version().await.unwrap();
        let mut events = state.events.subscribe();
        // Commit the edit only once the merge has locked the first row.
        let edit = hold_entry(sql, target).await;
        let (changed, ()) = tokio::join!(refresh(), async {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let mut observer = side.begin().await.unwrap();
                    let row = sqlx::query(&probe)
                        .bind(initial[0].id)
                        .fetch_optional(&mut *observer)
                        .await
                        .unwrap();
                    observer.rollback().await.unwrap();
                    if row.is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("merge never locked the first entry");
            edit.commit().await.unwrap();
        });
        assert_eq!(changed.unwrap(), expected);
        let entries = store.proxy_entries(pool.id).await.unwrap();
        assert_eq!(entries[0].id, initial[0].id);
        let after = store.config_version().await.unwrap();
        if expected {
            assert_eq!(after, before + 1);
            assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
        } else {
            assert_eq!(after, before);
        }
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        // A silent replay also checks the persisted value without exposing it.
        assert!(!refresh().await.unwrap());
        assert_eq!(store.config_version().await.unwrap(), after);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        entries
    };

    // Restore a concurrently cleared value, reinsert a deleted node still
    // in the feed, then stay silent if the deleted node also left the feed.
    let restored = race(&clear, initial[1].id, pair(1), true).await;
    assert_eq!(restored.len(), 2);
    assert_eq!(restored[1].id, initial[1].id);
    assert!(restored[1].has_secret);
    let replaced = race(&delete, restored[1].id, pair(2), true).await;
    assert_eq!(replaced.len(), 2);
    assert_ne!(replaced[1].id, restored[1].id);
    assert!(replaced[1].has_secret);

    // Hold an edit on the second entry, queue the admin DELETE behind it,
    // then queue the merge behind the DELETE. Observe only this test database's
    // statements so the edit cannot commit before both writers are waiting.
    let active = if url.starts_with("postgres") {
        "SELECT 1 FROM pg_stat_activity WHERE datname = current_database() \
         AND wait_event_type = 'Lock' AND query LIKE $1"
    } else {
        "SELECT 1 FROM information_schema.processlist WHERE db = DATABASE() \
         AND id <> CONNECTION_ID() AND info LIKE ?"
    };
    let wait_for = async |statement: &str| {
        tokio::time::timeout(Duration::from_secs(5), async {
            while sqlx::query(active)
                .bind(statement)
                .fetch_optional(&side)
                .await
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("never observed blocked statement {statement}"));
    };
    let before = store.config_version().await.unwrap();
    let mut events = state.events.subscribe();
    let target = replaced[1].id;
    let mut edit = hold_entry(&clear, target).await;
    let router = sepia_gateway::server::app(state.clone());
    let cookie = format!("sepia_session={session}");
    let request = Request::delete(format!("/api/v1/proxy-pools/{}/entries/{target}", pool.id))
        .header("cookie", &cookie)
        .body(Body::empty())
        .unwrap();
    let remove = router.clone().oneshot(request);
    let (deleted, changed) = tokio::join!(remove, async {
        wait_for("DELETE FROM proxy_entries%").await;
        let writer =
            sqlx::query("SELECT id FROM sepia_write_lock WHERE id = 1 FOR UPDATE SKIP LOCKED")
                .fetch_optional(&mut *edit)
                .await
                .unwrap();
        assert!(writer.is_none(), "DELETE must hold the shared writer lock");
        let (changed, ()) = tokio::join!(refresh(), async {
            wait_for("SELECT id FROM sepia_write_lock%").await;
            edit.commit().await.unwrap();
        });
        changed
    });
    assert_eq!(deleted.unwrap().status(), 200);
    assert!(changed.unwrap());
    let merged = store.proxy_entries(pool.id).await.unwrap();
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[0].id, initial[0].id);
    assert_ne!(merged[1].id, target);
    assert!(merged[1].has_secret);
    assert_eq!(store.config_version().await.unwrap(), before + 2);
    for _ in 0..2 {
        assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
    }
    assert!(!refresh().await.unwrap());
    assert_eq!(store.config_version().await.unwrap(), before + 2);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    let remaining = race(&delete, merged[1].id, first.to_owned(), false).await;
    assert_eq!(remaining.len(), 1);

    // Queue a PUT that omits the secret behind a merge. The edit must keep
    // the rotated value. If the merge drops the row, only the merge publishes.
    *body.lock().unwrap() = pair(2);
    assert!(refresh().await.unwrap());
    let entry = store.proxy_entries(pool.id).await.unwrap().remove(1);
    for (input, status, writes) in [(pair(3), 200, 2), (first.to_owned(), 400, 1)] {
        *body.lock().unwrap() = input;
        let before = store.config_version().await.unwrap();
        let mut events = state.events.subscribe();
        let request = Request::put(format!(
            "/api/v1/proxy-pools/{}/entries/{}",
            pool.id, entry.id
        ))
        .header("cookie", &cookie)
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "scheme": entry.scheme, "host": entry.host, "port": entry.port,
                "username": entry.username, "enabled": false
            })
            .to_string(),
        ))
        .unwrap();
        // Hold the merge at its locking read until the PUT queues for the
        // shared writer lock, then roll back the temporary change.
        let blocker = hold_entry(&clear, entry.id).await;
        let (changed, response) = tokio::join!(refresh(), async {
            wait_for("SELECT %FROM proxy_entries WHERE pool_id = %FOR UPDATE%").await;
            let (response, ()) = tokio::join!(router.clone().oneshot(request), async {
                wait_for("SELECT id FROM sepia_write_lock%").await;
                blocker.rollback().await.unwrap();
            });
            response.unwrap()
        });
        assert!(changed.unwrap());
        assert_eq!(response.status(), status);
        let entries = store.proxy_entries(pool.id).await.unwrap();
        let edited = entries.iter().find(|row| row.id == entry.id);
        if status == 200 {
            let edited = edited.unwrap();
            assert!(!edited.enabled);
            assert!(edited.has_secret);
        } else {
            assert!(edited.is_none());
        }
        assert_eq!(store.config_version().await.unwrap(), before + writes);
        for _ in 0..writes {
            assert_eq!(events.try_recv().unwrap(), ["providers", "routes"]);
        }
        // A stale value restored by the PUT would trigger another rotation.
        assert!(!refresh().await.unwrap());
        assert_eq!(store.config_version().await.unwrap(), before + writes);
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    }
    server.abort();
    store.delete_proxy_pool(pool.id).await.unwrap();
    side.close().await;
}

// A padded ID must never select the unpadded plugin, even on MySQL where
// the VARCHAR primary key compares equal to a value with trailing spaces.
async fn assert_padded_plugin_id_rejected(state: &AppState, session: &str, record: &PluginRecord) {
    use axum::{body::Body, http::Request};
    use tokio::sync::broadcast::error::TryRecvError;
    use tower::ServiceExt;

    let router = sepia_gateway::server::app(state.clone());
    let cookie = format!("sepia_session={session}");
    let url = format!("/api/v1/plugins/{}%20", record.id);
    let mut padded = record.manifest.clone();
    padded.id.push(' ');
    let rejection = json!({"error": {"message": padded.validate().unwrap_err()}});
    let version = state.store.config_version().await.unwrap();
    let mut events = state.events.subscribe();
    for (request, body) in [
        (Request::put(format!("{url}/config")), r#"{"changed":true}"#),
        (
            Request::post(format!("{url}/enabled")),
            r#"{"enabled":false}"#,
        ),
        (Request::delete(url), ""),
    ] {
        let request = request
            .header("cookie", &cookie)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), 400, "padded plugin ID: {body}");
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
            rejection
        );
    }
    let after = state.store.plugin(&record.id).await.unwrap().unwrap();
    assert_eq!(after.enabled, record.enabled);
    assert_eq!(after.status, record.status);
    assert_eq!(after.version, record.version);
    assert_eq!(after.config, record.config);
    assert_eq!(after.updated_at, record.updated_at);
    assert_eq!(state.store.config_version().await.unwrap(), version);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}

// Run the replacement through the real guest and install transaction. MySQL's
// utf8mb4_bin primary keys ignore trailing spaces, unlike SQLite and Postgres.
async fn assert_plugin_migration_order(backend: &Backend, state: &AppState, kind: DatabaseKind) {
    use sepia_gateway::plugin::Package;
    use sepia_gateway::plugin_install::{InstalledReview, start_install};
    use std::time::Duration;

    let id = "contract-plugin";
    let store = &state.store;
    let padded = kind == DatabaseKind::MySql;
    store.plugin_kv_set(id, "schema ", "old").await.unwrap();
    let (nonce, ciphertext) = state.keys.encrypt("old").unwrap();
    store
        .plugin_secret_set(id, "schema ", &nonce, &ciphertext)
        .await
        .unwrap();
    assert_eq!(
        store.plugin_kv_get(id, "schema").await.unwrap().is_some(),
        padded
    );
    assert_eq!(
        store
            .plugin_secret_get(id, "schema")
            .await
            .unwrap()
            .is_some(),
        padded
    );

    if kind == DatabaseKind::Sqlite {
        // Distinct keys would hide reordered SQL on SQLite. Check the deletion
        // has already happened when the insert reaches each actual table.
        let db = sqlx::SqlitePool::connect(&backend.url()).await.unwrap();
        for table in ["plugin_kv", "plugin_secrets"] {
            sqlx::query(&format!(
                "CREATE TRIGGER check_{table}_order BEFORE INSERT ON {table}
                 WHEN NEW.key = 'schema' AND EXISTS (SELECT 1 FROM {table}
                   WHERE plugin_id = NEW.plugin_id AND key = 'schema ')
                 BEGIN SELECT RAISE(ABORT, '{table}: insert before delete'); END"
            ))
            .execute(&db)
            .await
            .unwrap();
        }
        db.close().await;
    }

    let expected_keys = if padded {
        vec!["both ", "schema"]
    } else {
        vec!["both", "both ", "removed ", "schema"]
    };
    let mut data = String::new();
    let mut calls = String::new();
    let mut ptr = 4096;
    let mut call = |capability: &str, payload, result| {
        let request = json!({"capability":capability,"payload":payload}).to_string();
        let reply = json!({"ok":true,"result":result}).to_string();
        data.push_str(&format!("(data (i32.const {ptr}) {request:?})\n"));
        calls.push_str(&format!(
            "(local.set $reply (call $host (i32.const {ptr}) (i32.const {})))
             (if (i32.ne (i32.wrap_i64 (local.get $reply)) (i32.const {})) (then unreachable))
             (local.set $p (i32.wrap_i64 (i64.shr_u (local.get $reply) (i64.const 32))))\n",
            request.len(),
            reply.len()
        ));
        for (offset, byte) in reply.bytes().enumerate() {
            calls.push_str(&format!(
                "(if (i32.ne (i32.load8_u offset={offset} (local.get $p)) (i32.const {byte})) (then unreachable))\n"
            ));
        }
        ptr += request.len();
    };
    for area in ["kv", "secret"] {
        for (op, key, value) in [
            ("delete", "schema ", ""),
            ("set", "schema", "new"),
            ("set", "removed ", "keep"),
            ("delete", "removed", ""),
            ("set", "both ", "first"),
            ("set", "both", "last"),
        ] {
            call(
                &format!("{area}.{op}"),
                json!({"key":key,"value":value}),
                json!({}),
            );
        }
        for (key, value) in [
            ("schema", Some("new")),
            ("removed ", (!padded).then_some("keep")),
            ("both ", Some(if padded { "last" } else { "first" })),
        ] {
            call(
                &format!("{area}.get"),
                json!({"key":key}),
                json!({"value":value}),
            );
        }
    }
    call("kv.keys", json!({}), json!({"keys":expected_keys}));
    let package = Package {
        manifest: serde_json::from_value(json!({
            "id":id, "name":"Contract plugin", "version":"2.0.0", "timeout_ms":2000,
            "permissions":["kv","secret"], "events":["plugin.migrate"]
        }))
        .unwrap(),
        wasm: wat::parse_str(format!(
            r#"(module
                (import "env" "host_call" (func $host (param i32 i32) (result i64)))
                (memory (export "memory") 1) (data (i32.const 0) "{{}}") {data}
                (func (export "handle") (param i32 i32) (result i64)
                    (local $reply i64) (local $p i32) {calls} i64.const 2))"#
        ))
        .unwrap(),
        ui: Default::default(),
        sha256: "cd".repeat(32),
    };
    let job = start_install(state, package, InstalledReview::Unreviewed)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(30), async {
        while !matches!(job.snapshot().phase, "done" | "failed") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(job.snapshot().phase, "done", "{:?}", job.snapshot());
    let installed = store.plugin(id).await.unwrap().unwrap();
    assert_eq!(installed.version, "2.0.0");
    assert!(!installed.enabled);
    assert_eq!(store.plugin_kv_keys(id).await.unwrap(), expected_keys);
    for (key, expected) in [
        ("schema", Some("new")),
        ("schema ", padded.then_some("new")),
        ("removed", None),
        ("removed ", (!padded).then_some("keep")),
        ("both", Some("last")),
        ("both ", Some(if padded { "last" } else { "first" })),
    ] {
        assert_eq!(
            store.plugin_kv_get(id, key).await.unwrap().as_deref(),
            expected,
            "KV {key:?}"
        );
        let secret = store
            .plugin_secret_get(id, key)
            .await
            .unwrap()
            .map(|(n, c)| state.keys.decrypt(&n, &c).unwrap().to_string());
        assert_eq!(secret.as_deref(), expected, "secret {key:?}");
    }
}

async fn backend_contract(backend: Backend) {
    let keys = KeyStore::testing();

    // Fresh schema + keystore continuity marker ----------------------------
    let store = backend.connect().await;
    let instance_guard = store.acquire_instance_lock().await.unwrap();
    if instance_guard.is_some() {
        assert!(
            store.acquire_instance_lock().await.is_err(),
            "a second gateway must not own the same database"
        );
    }
    assert!(
        !store.initialized().await.unwrap(),
        "a freshly migrated schema must be uninitialized"
    );
    store.verify_keystore(&keys).await.unwrap();
    store
        .verify_keystore(&keys)
        .await
        .expect("writing the keystore marker twice must stay idempotent");
    store
        .bootstrap(
            "admin",
            "correct-horse-battery",
            BOOTSTRAP_TOKEN,
            BOOTSTRAP_TOKEN,
        )
        .await
        .unwrap();
    let (session, _) = store.login("admin", "correct-horse-battery").await.unwrap();

    // A second connection must observe the admin, the session and the marker:
    // the schema and the encrypted keystore continuity check persisted.
    let reopened = backend.connect().await;
    assert!(
        reopened.initialized().await.unwrap(),
        "the bootstrapped admin must survive a reconnect"
    );
    assert_eq!(
        reopened
            .session(&session)
            .await
            .unwrap()
            .expect("the admin session must survive a reconnect")
            .username,
        "admin"
    );
    reopened
        .verify_keystore(&keys)
        .await
        .expect("the same master key must decrypt the persisted marker");
    let config_directory = tempfile::tempdir().unwrap();
    let config = match &backend {
        Backend::Sqlite(directory) => sepia_gateway::db_settings::DatabaseConfig {
            kind: DatabaseKind::Sqlite,
            url: format!("sqlite://{}", directory.path().join(SQLITE_FILE).display()),
        },
        Backend::Server(url) => sepia_gateway::db_settings::DatabaseConfig {
            kind: DatabaseKind::from_url(url).unwrap(),
            url: url.clone(),
        },
    };
    assert!(
        sepia_gateway::db_settings::verify_existing_keystore(
            &config,
            config_directory.path(),
            &keys,
        )
        .await
        .expect("raw startup inspection must decode the persisted marker")
    );
    let other_keys_directory = tempfile::tempdir().unwrap();
    let other_keys = KeyStore::at(&other_keys_directory.path().join("master-key")).unwrap();
    assert!(
        reopened.verify_keystore(&other_keys).await.is_err(),
        "a different master key must not unlock the persisted credentials"
    );

    // Provider + per-key scopes --------------------------------------------
    let upstream_secret = "sk-contract-upstream";
    let provider = store
        .create_provider(
            NewProvider {
                name: "Contract".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "https://example.test/v1".into(),
                models: vec!["scoped-a".into(), "scoped-b".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            upstream_secret,
            &[(upstream_secret.to_string(), vec!["scoped-a".to_string()])],
            &keys,
        )
        .await
        .unwrap();
    assert_eq!(provider.name, "Contract");
    assert_eq!(provider.key_count, 1);
    assert_eq!(
        store.upstream_key(provider.id, &keys).await.unwrap(),
        upstream_secret
    );
    let scoped_keys = store.provider_keys(provider.id).await.unwrap();
    assert_eq!(scoped_keys.len(), 1);
    assert_eq!(scoped_keys[0].models, Some(vec!["scoped-a".to_string()]));

    let second_secret = "sk-contract-second";
    let second_key_id = store
        .add_provider_key(
            provider.id,
            second_secret,
            Some(&["scoped-b".to_string()]),
            None,
            &keys,
        )
        .await
        .unwrap();
    assert!(second_key_id > 0);
    let scoped_keys = store.provider_keys(provider.id).await.unwrap();
    assert_eq!(scoped_keys.len(), 2);
    assert_eq!(scoped_keys[1].models, Some(vec!["scoped-b".to_string()]));
    let reread = store.provider(provider.id).await.unwrap();
    assert_eq!(reread.key_count, 2);
    assert_eq!(
        reread.models,
        vec!["scoped-a".to_string(), "scoped-b".to_string()]
    );

    // Route + client key ----------------------------------------------------
    let route = store
        .create_route(NewRoute {
            slug: "scoped-route".into(),
            name: "Scoped route".into(),
            description: "backend contract".into(),
            patterns: vec!["scoped-*".into()],
            provider_id: provider.id,
            model: "scoped-a".into(),
            is_default: false,
            list_members: false,
            candidates: vec![(provider.id, "scoped-a".into())],
            rewrite: Default::default(),
        })
        .await
        .unwrap();
    let stored_route = store
        .route_by_id(route.id)
        .await
        .unwrap()
        .expect("the route must be readable");
    assert_eq!(stored_route.slug, "scoped-route");
    assert_eq!(
        stored_route.candidates,
        vec![(provider.id, "scoped-a".to_string())]
    );
    assert!(stored_route.enabled);
    assert_eq!(store.routes().await.unwrap().len(), 1);

    let client = store
        .create_client_key(UpsertClientKey {
            name: "Contract key".into(),
            models: vec!["scoped-*".into()],
            token_limit: 1_000,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: Some("sk-contract-client".into()),
        })
        .await
        .unwrap();
    assert!(store.authorize_model(client.id, "scoped-a").await.unwrap());
    assert!(
        !store
            .authorize_model(client.id, "outside-scope")
            .await
            .unwrap()
    );
    let authenticated = store
        .authenticate_client("sk-contract-client")
        .await
        .unwrap()
        .expect("the plaintext client token must authenticate");
    // The key panel's per-model limits read their counters on every engine:
    // a limit named by a listed route slug appears with the given minute's
    // counters; a configured limit the key cannot call is not disclosed.
    let quota_policy = sepia_gateway::policy::ClientPolicy {
        ip_whitelist: Vec::new(),
        model_quotas: [
            (
                "scoped-route".to_string(),
                sepia_gateway::policy::ModelQuota { rpm: 2, tpm: 0 },
            ),
            (
                "outside-scope".to_string(),
                sepia_gateway::policy::ModelQuota { rpm: 9, tpm: 9 },
            ),
        ]
        .into_iter()
        .collect(),
        allowed_groups: Vec::new(),
        excluded_providers: Vec::new(),
        model_groups: Vec::new(),
    };
    let quota_now = chrono::Utc::now();
    install_drivers();
    let marks = backend.marks(5);
    let side = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect(&backend.url())
        .await
        .unwrap();
    sqlx::query(&format!(
        "INSERT INTO quota_model_usage (client_key_id, model, period, requests, tokens) VALUES ({}, {}, {}, {}, {})",
        marks[0], marks[1], marks[2], marks[3], marks[4]
    ))
    .bind(authenticated.id)
    .bind("scoped-route")
    .bind(quota_now.format("%Y%m%d%H%M").to_string())
    .bind(3_i64)
    .bind(45_i64)
    .execute(&side)
    .await
    .unwrap();
    side.close().await;
    let model_limits = store
        .key_panel_model_quotas(
            &authenticated,
            &quota_policy,
            &["scoped-route".to_string()],
            quota_now,
        )
        .await
        .expect("the per-model limits read must work on this engine");
    assert_eq!(
        model_limits,
        vec![json!({"model": "scoped-route", "rpm": 2, "tpm": 0, "rpm_used": 3, "tpm_used": 45})],
        "{model_limits:?}"
    );
    let quiet = store
        .key_panel_model_quotas(
            &authenticated,
            &quota_policy,
            &["scoped-route".to_string()],
            quota_now - chrono::Duration::minutes(1),
        )
        .await
        .unwrap();
    assert_eq!(quiet[0]["rpm_used"], 0);
    assert_eq!(quiet[0]["tpm_used"], 0);
    assert_eq!(authenticated.id, client.id);
    let stored_client = store
        .client_keys()
        .await
        .unwrap()
        .into_iter()
        .find(|key| key.id == client.id)
        .expect("the client key must be readable");
    assert_eq!(stored_client.token_limit, 1_000);
    assert!(stored_client.enabled);
    assert_eq!(stored_client.models, vec!["scoped-*".to_string()]);

    // Request analytics + reads --------------------------------------------
    let request = store
        .begin_request(client.id, ProviderProtocol::OpenAI, "scoped-a")
        .await
        .unwrap();
    store
        .set_request_route(&request, "scoped-route")
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &request,
            provider_id: Some(provider.id),
            provider_key_id: Some(scoped_keys[0].id),
            model: "scoped-a",
            protocol: None,
            status: "retry",
            error: Some("upstream HTTP 503 Service Unavailable (responses)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 10,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &request,
            provider_id: Some(provider.id),
            provider_key_id: Some(scoped_keys[0].id),
            model: "scoped-a",
            protocol: None,
            status: "success",
            error: None,
            input_tokens: 7,
            output_tokens: 3,
            latency_ms: 42,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request_with_cost(&request, "success", 7, 3, Some(1_234), 42, 0, 0)
        .await
        .unwrap();
    let analytics = store
        .analytics_for("30 days", None, None, Some(client.id))
        .await
        .unwrap();
    assert_eq!(
        analytics["requests"].as_i64(),
        Some(1),
        "analytics must count the stored request: {analytics}"
    );
    assert_eq!(analytics["input_tokens"].as_i64(), Some(7));
    assert_eq!(analytics["output_tokens"].as_i64(), Some(3));
    assert_eq!(analytics["cost_micros"].as_i64(), Some(1_234));
    assert_eq!(analytics["priced_requests"], 1);
    assert_eq!(analytics["by_provider"][0]["successful_attempts"], 1);
    assert_eq!(analytics["by_provider"][0]["attempts"], 2);
    assert_eq!(analytics["successful"].as_i64(), Some(1));
    assert_eq!(analytics["coverage"]["has_usage"].as_bool(), Some(true));
    let by_route = analytics["by_route"].as_array().unwrap();
    let route_row = by_route
        .iter()
        .find(|row| row["route"].as_str() == Some("scoped-route"))
        .unwrap_or_else(|| panic!("the routed request must appear in by_route: {analytics}"));
    assert_eq!(route_row["requests"].as_i64(), Some(1));
    assert_eq!(route_row["tokens"].as_i64(), Some(10));
    assert_eq!(store.requests().await.unwrap().len(), 1);
    let errors = store
        .channel_errors(sepia_gateway::attempts::ChannelErrorFilter {
            provider_id: Some(provider.id),
            provider: Some("Contract"),
            model: Some("scoped-a"),
            http_status: Some(503),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(errors["errors"].as_array().unwrap().len(), 1);
    assert_eq!(errors["errors"][0]["request_id"], request);
    assert_eq!(errors["errors"][0]["http_status"], 503);
    assert_eq!(errors["errors"][0]["has_body"], false);
    assert_eq!(errors["errors"][0]["request_status"], "success");
    let record = store.request_record(&request).await.unwrap().unwrap();
    assert_eq!(record.provider.as_deref(), Some("Contract"));
    assert!(record.errors.is_empty());
    let usage = store.client_key_usage("30 days", None, None).await.unwrap();
    assert_eq!(usage[0]["requests"], 1);
    for counter in [
        "token_limit_used",
        "amount_used_today_micros",
        "rpm_used",
        "tpm_used",
    ] {
        assert!(
            usage[0]
                .get(counter)
                .and_then(|value| value.as_i64())
                .is_some(),
            "client_key_usage must report integer quota counter {counter}: {}",
            usage[0]
        );
    }
    let routing = store.usage_routing(3600).await.unwrap();
    let routed = routing["records"]
        .as_array()
        .expect("usage_routing must return a records array")
        .iter()
        .find(|record| record["request_id"].as_str() == Some(request.as_str()))
        .unwrap_or_else(|| panic!("the stored request must appear in usage_routing: {routing}"));
    let attempts = routed["attempts"]
        .as_array()
        .expect("usage_routing records must carry an attempts array");
    assert_eq!(
        attempts.len(),
        2,
        "both attempt hops must be returned: {routed}"
    );
    assert_eq!(attempts[0]["status"], "retry");
    assert_eq!(attempts[1]["status"], "success");
    for field in [
        "provider_id",
        "provider_key_id",
        "status",
        "error",
        "latency_ms",
    ] {
        assert!(
            attempts[0].get(field).is_some(),
            "attempt is missing {field}: {routed}"
        );
    }
    assert_eq!(store.prune_requests(1).await.unwrap(), 0);
    assert_eq!(store.prune_mcp_audit(1, false).await.unwrap(), 0);
    // The client key's own usage counters read back consistently.
    assert_eq!(store.amount_used(client.id).await.unwrap(), 0);

    // AppState wiring -------------------------------------------------------
    let state = AppState::for_testing(store.clone()).await;
    assert_eq!(state.bootstrap_token, "test");
    assert_eq!(
        state.store.provider(provider.id).await.unwrap().name,
        "Contract"
    );
    group_events::channel_group_action_names_publish_after_commit(
        &state,
        &format!("sepia_session={session}"),
        provider.id,
    )
    .await;
    scheduled_proxy::assert_scheduled_merges(&state).await;
    assert_scheduled_entry_races(&backend, &state, &session).await;
    assert_model_sync_toggle(state.clone(), &session, provider.id).await;
    assert_enable_endpoints_reject_a_missing_resource(
        state.clone(),
        &session,
        provider.id,
        route.id,
        client.id,
    )
    .await;

    // Quota boundary: two concurrent reservations against one exact limit ---
    let boundary = store
        .create_client_key(UpsertClientKey {
            name: "Boundary key".into(),
            models: vec!["scoped-*".into()],
            token_limit: 10,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        })
        .await
        .unwrap();
    let first = store.reserve_quota_estimate(boundary.id, "scoped-a", 5, 5);
    let second = store.reserve_quota_estimate(boundary.id, "scoped-a", 5, 5);
    let (first, second) = tokio::join!(first, second);
    let accepted = usize::from(first.is_ok()) + usize::from(second.is_ok());
    assert_eq!(
        accepted, 1,
        "a 10-token key limit must admit exactly one concurrent 10-token reservation, \
         got {first:?} and {second:?}"
    );
    let rejected = match (&first, &second) {
        (Err(error), _) | (_, Err(error)) => error.clone(),
        _ => unreachable!("exactly one reservation failed"),
    };
    assert!(
        rejected.contains("quota exceeded"),
        "the rejected reservation must report a quota error, got {rejected:?}"
    );
    if let Ok(reservation) = first.as_ref().or(second.as_ref()) {
        assert!(store.settle_quota(reservation, 10).await.unwrap());
    }

    // Responses: background flag, cancellation monotonicity, JSON roundtrip -
    let large = "0123456789abcdef".repeat(32 * 1024); // 512 KiB of text
    let request_json = json!({
        "model": "scoped-a",
        "input": large.clone(),
        "unicode": "日本語 🎉 λ",
        "nested": {"values": [1, 2.5, true, null], "empty": ""},
    });
    let input_items = vec![json!({
        "type": "message",
        "role": "user",
        "content": [{"type": "input_text", "text": large.clone()}],
    })];
    store
        .create_response(
            client.id,
            "resp_contract_background",
            "scoped-a",
            true,
            None,
            None,
            &request_json,
            &input_items,
        )
        .await
        .unwrap();
    let background = store
        .response(client.id, "resp_contract_background")
        .await
        .unwrap()
        .expect("the created response must be readable");
    assert!(background.background);
    assert_eq!(background.status, "queued");
    assert!(!background.cancel_requested);
    assert_eq!(background.request_json, request_json);
    assert_eq!(background.input_items, input_items);

    store
        .create_response(
            client.id,
            "resp_contract_foreground",
            "scoped-a",
            false,
            None,
            None,
            &request_json,
            &input_items,
        )
        .await
        .unwrap();
    assert!(
        !store
            .request_response_cancel(client.id, "resp_contract_foreground")
            .await
            .unwrap(),
        "a foreground response must not be cancellable"
    );
    assert!(
        store
            .request_response_cancel(client.id, "resp_contract_background")
            .await
            .unwrap()
    );
    let cancelled = store
        .response(client.id, "resp_contract_background")
        .await
        .unwrap()
        .unwrap();
    assert!(cancelled.cancel_requested);
    assert_eq!(cancelled.status, "cancelled");
    assert!(
        !store
            .request_response_cancel(client.id, "resp_contract_background")
            .await
            .unwrap(),
        "cancellation must remain terminal"
    );
    assert!(
        !store
            .update_response(
                client.id,
                "resp_contract_background",
                "completed",
                &json!({"status": "completed"}),
                &[json!({
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "late"}],
                })],
                &[],
            )
            .await
            .unwrap(),
        "a completed write must not overwrite a cancelled response"
    );
    store
        .fail_active_response(client.id, "resp_contract_background")
        .await
        .unwrap();
    let cancelled = store
        .response(client.id, "resp_contract_background")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert!(cancelled.output_items.is_empty());

    // JSON body updates and the large-text roundtrip on a live response.
    store
        .update_response_json(
            client.id,
            "resp_contract_foreground",
            "in_progress",
            &json!({"status": "in_progress", "note": large.clone()}),
        )
        .await
        .unwrap();
    let in_progress = store
        .response(client.id, "resp_contract_foreground")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(in_progress.status, "in_progress");
    assert_eq!(
        in_progress.response_json.as_ref().unwrap()["note"].as_str(),
        Some(large.as_str())
    );
    let output_items = vec![json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "output_text", "text": large.clone()}],
    })];
    let events = vec![
        json!({"type": "response.completed"}),
        json!({"type": "ping", "payload": {"n": 1}}),
    ];
    let completed_body = json!({
        "id": "resp_contract_foreground",
        "status": "completed",
        "output": output_items.clone(),
    });
    assert!(
        store
            .update_response(
                client.id,
                "resp_contract_foreground",
                "completed",
                &completed_body,
                &output_items,
                &events,
            )
            .await
            .unwrap()
    );
    let completed = store
        .response(client.id, "resp_contract_foreground")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(completed.status, "completed");
    assert_eq!(completed.output_items, output_items);
    assert_eq!(completed.stream_events, events);
    assert_eq!(
        completed.response_json.as_ref().unwrap()["status"].as_str(),
        Some("completed")
    );
    assert_eq!(
        completed.response_json.as_ref().unwrap()["output"][0]["content"][0]["text"].as_str(),
        Some(large.as_str())
    );

    // Conversations: lifecycle, cursors, and response appends --------------
    let conversation = store
        .create_conversation(
            client.id,
            &json!({"topic": "contract", "unicode": "日本語"}),
            &[json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "hello"}],
            })],
        )
        .await
        .unwrap();
    assert_eq!(conversation["object"].as_str(), Some("conversation"));
    let conversation_id = conversation["id"].as_str().unwrap().to_string();
    let loaded_conversation = store
        .conversation(client.id, &conversation_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        loaded_conversation["metadata"]["topic"].as_str(),
        Some("contract")
    );
    let items = store
        .conversation_items(client.id, &conversation_id, 10, false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.len(), 1);
    let first_item_id = items[0]["id"].as_str().unwrap().to_string();
    assert!(first_item_id.starts_with("item_"));

    store
        .append_conversation_items(
            client.id,
            &conversation_id,
            &[json!({
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": large.clone()}],
            })],
        )
        .await
        .unwrap();
    let items = store
        .conversation_items(client.id, &conversation_id, 10, false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], first_item_id);
    let second_item_id = items[1]["id"].as_str().unwrap().to_string();
    assert!(second_item_id.starts_with("item_"));
    assert_ne!(second_item_id, first_item_id);
    assert_eq!(
        items[1]["content"][0]["text"].as_str(),
        Some(large.as_str())
    );

    // The persisted ID must resolve to the same cursor on another connection.
    let after = reopened
        .conversation_items(client.id, &conversation_id, 10, false, Some(&first_item_id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0]["id"].as_str(), Some(second_item_id.as_str()));
    let newest = store
        .conversation_items(client.id, &conversation_id, 1, true, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0]["id"].as_str(), Some(second_item_id.as_str()));

    assert!(
        store
            .update_conversation(client.id, &conversation_id, &json!({"topic": "updated"}))
            .await
            .unwrap()
    );
    assert_eq!(
        store
            .conversation(client.id, &conversation_id)
            .await
            .unwrap()
            .unwrap()["metadata"]["topic"]
            .as_str(),
        Some("updated")
    );
    let removed = store
        .delete_conversation_item(client.id, &conversation_id, &first_item_id)
        .await
        .unwrap()
        .expect("the stored item must be deletable");
    assert_eq!(removed["id"].as_str(), Some(first_item_id.as_str()));
    assert_eq!(
        store
            .conversation_items(client.id, &conversation_id, 10, false, None)
            .await
            .unwrap()
            .unwrap()
            .len(),
        1
    );
    assert!(
        store
            .delete_conversation(client.id, &conversation_id)
            .await
            .unwrap()
    );
    assert!(
        store
            .conversation(client.id, &conversation_id)
            .await
            .unwrap()
            .is_none()
    );

    // A completed response appends its stored input + output to its conversation.
    let linked = store
        .create_conversation(
            client.id,
            &json!({}),
            &[json!({
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "seed"}],
            })],
        )
        .await
        .unwrap();
    let linked_id = linked["id"].as_str().unwrap().to_string();
    store
        .create_response(
            client.id,
            "resp_contract_linked",
            "scoped-a",
            false,
            Some(&linked_id),
            None,
            &request_json,
            &input_items,
        )
        .await
        .unwrap();
    assert!(
        store
            .update_response(
                client.id,
                "resp_contract_linked",
                "completed",
                &json!({"status": "completed", "output": output_items.clone()}),
                &output_items,
                &[],
            )
            .await
            .unwrap()
    );
    let linked_items = store
        .conversation_items(client.id, &linked_id, 10, false, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        linked_items.len(),
        3,
        "the seeded item plus the response's stored input and output must be appended"
    );
    assert_eq!(
        linked_items[2]["content"][0]["text"].as_str(),
        Some(large.as_str())
    );

    // Plugin binary bytes and key/value/secret storage ---------------------
    let wasm: Vec<u8> = (0..64 * 1024).map(|index| (index % 251) as u8).collect();
    let manifest: Manifest = serde_json::from_value(json!({
        "id": "contract-plugin",
        "name": "Contract plugin",
        "version": "1.2.3",
    }))
    .unwrap();
    let record = PluginRecord {
        id: "contract-plugin".into(),
        name: "Contract plugin".into(),
        version: "1.2.3".into(),
        enabled: true,
        status: "installed".into(),
        manifest,
        config: json!({"greeting": "こんにちは", "flags": [true, false, null]}),
        wasm: wasm.clone(),
        ui_bundle: json!({"entry": "index.html", "title": "Contract"}),
        sha256: "ab".repeat(32),
        installed_at: "2026-01-01T00:00:00Z".into(),
        updated_at: "2026-01-01T00:00:00Z".into(),
    };
    store.insert_plugin(&record, false).await.unwrap();
    let loaded = store
        .plugin("contract-plugin")
        .await
        .unwrap()
        .expect("the installed plugin must be readable");
    assert_eq!(loaded.wasm, wasm, "plugin wasm bytes must round-trip");
    assert_eq!(loaded.config, record.config);
    assert_eq!(loaded.ui_bundle, record.ui_bundle);
    assert_eq!(loaded.sha256, record.sha256);
    assert_eq!(loaded.manifest.version, "1.2.3");
    assert!(loaded.enabled);
    assert_padded_plugin_id_rejected(&state, &session, &loaded).await;

    store
        .plugin_kv_set("contract-plugin", "greeting", "こんにちは🌏")
        .await
        .unwrap();
    assert_eq!(
        store
            .plugin_kv_get("contract-plugin", "greeting")
            .await
            .unwrap(),
        Some("こんにちは🌏".to_string())
    );
    store
        .plugin_kv_set("contract-plugin", "greeting", "changed")
        .await
        .unwrap();
    assert_eq!(
        store.plugin_kv_keys("contract-plugin").await.unwrap(),
        vec!["greeting".to_string()]
    );
    store
        .plugin_kv_delete("contract-plugin", "greeting")
        .await
        .unwrap();
    assert!(
        store
            .plugin_kv_get("contract-plugin", "greeting")
            .await
            .unwrap()
            .is_none()
    );

    let (nonce, ciphertext) = keys.encrypt("plugin-secret").unwrap();
    store
        .plugin_secret_set("contract-plugin", "api", &nonce, &ciphertext)
        .await
        .unwrap();
    let (stored_nonce, stored_ciphertext) = store
        .plugin_secret_get("contract-plugin", "api")
        .await
        .unwrap()
        .expect("the plugin secret must be readable");
    assert_eq!(
        keys.decrypt(&stored_nonce, &stored_ciphertext)
            .unwrap()
            .as_str(),
        "plugin-secret"
    );
    store
        .plugin_secret_delete("contract-plugin", "api")
        .await
        .unwrap();
    assert!(
        store
            .plugin_secret_get("contract-plugin", "api")
            .await
            .unwrap()
            .is_none()
    );

    store
        .set_plugin_enabled("contract-plugin", false, "disabled")
        .await
        .unwrap();
    let disabled = store.plugin("contract-plugin").await.unwrap().unwrap();
    assert!(!disabled.enabled);
    assert_eq!(disabled.status, "disabled");
    store
        .set_plugin_config("contract-plugin", &json!({"changed": true}))
        .await
        .unwrap();
    assert_eq!(
        store
            .plugin("contract-plugin")
            .await
            .unwrap()
            .unwrap()
            .config,
        json!({"changed": true})
    );
    assert_plugin_migration_order(&backend, &state, config.kind).await;
    store.delete_plugin("contract-plugin").await.unwrap();
    assert!(store.plugin("contract-plugin").await.unwrap().is_none());

    // Channel removal detaches attempt history on every engine ------------
    let doomed = store
        .create_provider(
            NewProvider {
                name: "Doomed".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "https://example.test/v1".into(),
                models: vec!["scoped-a".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "sk-contract-doomed",
            &[],
            &keys,
        )
        .await
        .unwrap();
    let history = store
        .begin_request(client.id, ProviderProtocol::OpenAI, "scoped-a")
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &history,
            provider_id: Some(doomed.id),
            provider_key_id: None,
            model: "scoped-a",
            protocol: None,
            status: "failed",
            error: Some("upstream HTTP 500 Internal Server Error (chat)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 3,
            bytes_to_upstream: 0,
            bytes_from_upstream: 0,
        })
        .await
        .unwrap();
    store
        .finish_request(&history, "failed", 0, 0, 0)
        .await
        .unwrap();
    assert!(
        store.delete_provider(doomed.id).await.unwrap(),
        "the removal must complete on this engine"
    );
    let kept = store.attempts(&history).await.unwrap();
    assert_eq!(kept.len(), 1, "history stays without the channel");
    assert_eq!(kept[0].provider_id, None);

    // The usage rollup writes its hour keys on every engine ---------------
    install_drivers();
    let side = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect(&backend.url())
        .await
        .unwrap();
    let two_hours_ago = chrono::Utc::now() - chrono::Duration::hours(2);
    let marks = backend.marks(2);
    sqlx::query(&format!(
        "UPDATE requests SET created_at = {} WHERE id = {}",
        marks[0], marks[1]
    ))
    .bind(two_hours_ago.to_rfc3339())
    .bind(&history)
    .execute(&side)
    .await
    .unwrap();
    // The history pass rolls one closed hour per step, newest first, until
    // it reaches the first request.
    while store
        .maintain_usage_rollup_step()
        .await
        .expect("the rollup must write a closed hour on this engine")
    {}
    let hour = two_hours_ago.format("%Y-%m-%dT%H:00:00Z").to_string();
    let rolled: i64 = sqlx::query_scalar(&format!(
        "SELECT COUNT(*) FROM usage_hourly WHERE hour = {} AND dimension = 'total'",
        backend.marks(1)[0]
    ))
    .bind(&hour)
    .fetch_one(&side)
    .await
    .unwrap();
    assert!(rolled > 0, "the closed hour is in the rollup");
    side.close().await;
    // The key panel's read is scoped to the key's own rows on every engine:
    // the closed hour from the rollup (the id stored as text) and the current
    // hour from the raw rows (the id bound as an integer).
    let panel = store
        .key_panel_usage(client.id)
        .await
        .expect("the scoped key read must work on this engine");
    assert_eq!(panel["requests"], 2, "{panel}");
    assert_eq!(panel["successful"], 1, "{panel}");
    assert_eq!(panel["input_tokens"], 7, "{panel}");
    assert_eq!(panel["output_tokens"], 3, "{panel}");
    assert_eq!(panel["cost_micros"], 1_234, "{panel}");
    let idle = store
        .key_panel_usage(boundary.id)
        .await
        .expect("a key without traffic must answer on this engine");
    assert_eq!(idle["requests"], 0, "{idle}");
    // An unscoped window read takes the rollup for the closed hour and the
    // raw rows around it, for every dimension, on this engine.
    let expected = store.requests().await.unwrap().len() as i64;
    let analytics = store
        .analytics_for("30 days", None, None, None)
        .await
        .expect("the unscoped window read must work on this engine");
    assert_eq!(
        analytics["requests"].as_i64(),
        Some(expected),
        "{analytics}"
    );

    // The configuration snapshot a primary hands to its replicas is read in
    // one read-only transaction on every engine: it holds the addresses and
    // keys the contract created.
    let snapshot = store
        .config_snapshot(&keys)
        .await
        .expect("the configuration snapshot must read on this engine");
    let rows_of = |name: &str| {
        snapshot
            .tables
            .iter()
            .find(|table| table.name == name)
            .map(|table| table.rows.len())
    };
    assert_eq!(rows_of("provider_endpoints"), Some(1));
    assert_eq!(rows_of("provider_keys"), Some(2));
    assert_eq!(rows_of("routes"), Some(1));

    store.clear_requests(None, false).await.unwrap();
    assert!(store.requests().await.unwrap().is_empty());
}
