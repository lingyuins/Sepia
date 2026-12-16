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
            status: "retry",
            error: Some("upstream HTTP 503 Service Unavailable (responses)"),
            input_tokens: 0,
            output_tokens: 0,
            latency_ms: 10,
        })
        .await
        .unwrap();
    store
        .record_attempt(NewAttempt {
            request_id: &request,
            provider_id: Some(provider.id),
            provider_key_id: Some(scoped_keys[0].id),
            model: "scoped-a",
            status: "success",
            error: None,
            input_tokens: 7,
            output_tokens: 3,
            latency_ms: 42,
        })
        .await
        .unwrap();
    store
        .finish_request_with_cost(&request, "success", 7, 3, Some(1_234), 42)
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
    assert_eq!(
        store.client_key_usage("30 days", None, None).await.unwrap()[0]["requests"],
        1
    );
    assert_eq!(store.prune_requests(1).await.unwrap(), 0);
    assert_eq!(store.prune_mcp_audit(1).await.unwrap(), 0);
    // The client key's own usage counters read back consistently.
    assert_eq!(store.amount_used(client.id).await.unwrap(), 0);

    // AppState wiring -------------------------------------------------------
    let state = AppState::for_testing(store.clone()).await;
    assert_eq!(state.bootstrap_token, "test");
    assert_eq!(
        state.store.provider(provider.id).await.unwrap().name,
        "Contract"
    );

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
    assert_eq!(first_item_id, format!("item_{conversation_id}_0"));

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
    let second_item_id = format!("item_{conversation_id}_1");
    assert_eq!(items[1]["id"].as_str(), Some(second_item_id.as_str()));
    assert_eq!(
        items[1]["content"][0]["text"].as_str(),
        Some(large.as_str())
    );

    // The cursor resolves the synthetic item id back to its position.
    let after = store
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
    store.delete_plugin("contract-plugin").await.unwrap();
    assert!(store.plugin("contract-plugin").await.unwrap().is_none());
    store.clear_requests().await.unwrap();
    assert!(store.requests().await.unwrap().is_empty());
}
