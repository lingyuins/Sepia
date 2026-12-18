//! Real SQLite -> PostgreSQL import coverage.
//!
//! This test is opt-in: it needs `SEPIA_TEST_POSTGRES_URL` pointing at a
//! dedicated PostgreSQL test server whose database name contains "test". A
//! temporary database is created, migrated by `Store::connect_url`, imported
//! into, checked and then dropped. Without the variable the test prints an
//! explicit SKIPPED line and returns.

use std::collections::BTreeMap;

use sepia_gateway::{
    KeyStore, NewProvider, POSTGRES_MIGRATIONS, ProviderProtocol, Store, UpsertClientKey,
    database::{DatabaseKind, install_drivers},
    database_migration::{IMPORT_TABLE_ORDER, migrate_database_cli, migrate_sqlite_to_postgres},
    db_settings::{self, DatabaseConfig},
    plugin::{HOST_API, Manifest},
    store::PluginRecord,
};
use serde_json::json;
use sqlx::{
    AnyPool, Row,
    any::AnyPoolOptions,
    sqlite::{SqliteConnectOptions, SqlitePool, SqlitePoolOptions},
};
use tempfile::tempdir;

const POSTGRES_URL: &str = "SEPIA_TEST_POSTGRES_URL";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_to_postgres_migration_when_test_server_configured() {
    let Some(base_url) = configured_postgres_server() else {
        return;
    };
    let isolated = IsolatedPostgres::create(&base_url)
        .await
        .unwrap_or_else(|error| panic!("cannot isolate the migration test database: {error}"));
    let url = isolated.url();
    let outcome = tokio::spawn(run_migration_case(url)).await;
    isolated.teardown().await;
    match outcome {
        Ok(()) => {}
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("the migration test task failed: {error}"),
    }
}

async fn run_migration_case(url: String) {
    install_drivers();
    let directory = tempdir().expect("a temporary directory for the SQLite source");
    let source_path = directory.path().join("migration-source.db");
    let keys = KeyStore::testing();

    // Representative encrypted, BLOB, key and keystore data -----------------
    let source = Store::connect(&source_path)
        .await
        .expect("a fresh SQLite source");
    source
        .verify_keystore(&keys)
        .await
        .expect("the source keystore marker");
    let first_secret = "sk-migration-first";
    let provider = source
        .create_provider(
            NewProvider {
                name: "Migration Provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "https://migration.example.test/v1".into(),
                models: vec!["migration-a".into(), "migration-b".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            first_secret,
            &[(first_secret.to_string(), vec!["migration-a".to_string()])],
            &keys,
        )
        .await
        .expect("a provider and its first key");
    source
        .add_provider_key(
            provider.id,
            "sk-migration-second",
            Some(&["migration-b".to_string()]),
            None,
            &keys,
        )
        .await
        .expect("a second provider key");
    source
        .create_client_key(UpsertClientKey {
            name: "Migration client".into(),
            models: vec!["migration-a".into()],
            token_limit: 100,
            max_amount_micros: 1_000,
            rpm: 10,
            tpm: 1_000,
            expires_at: None,
            secret: Some("sk-migration-client".into()),
        })
        .await
        .expect("a client key");

    let (plugin_nonce, plugin_ciphertext) = keys
        .encrypt("plugin-migration-secret")
        .expect("a plugin secret ciphertext");
    let wasm = vec![
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, 0x7f, 0x80, 0xff, 0x42,
    ];
    let record = PluginRecord {
        id: "migration-blob".into(),
        name: "Migration Blob".into(),
        version: "1.0.0".into(),
        enabled: true,
        status: "enabled".into(),
        manifest: Manifest {
            id: "migration-blob".into(),
            name: "Migration Blob".into(),
            version: "1.0.0".into(),
            host_api: HOST_API,
            entry: "handle".into(),
            description: String::new(),
            events: Vec::new(),
            permissions: Vec::new(),
            http_origins: Vec::new(),
            priority: 0,
            timeout_ms: 100,
            memory_mib: 16,
            config_schema: json!({"type": "object"}),
            ui: None,
        },
        config: json!({"mode": "migration"}),
        wasm,
        ui_bundle: json!({"entry": "index.html"}),
        sha256: "migration-test-sha256".into(),
        installed_at: "2026-01-01 00:00:00".into(),
        updated_at: "2026-01-02 00:00:00".into(),
    };
    source
        .insert_plugin(&record, false)
        .await
        .expect("a plugin with a BLOB payload");
    source
        .plugin_secret_set(&record.id, "api-token", &plugin_nonce, &plugin_ciphertext)
        .await
        .expect("a plugin secret");

    let source_reader = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&source_path)
                .read_only(true),
        )
        .await
        .expect("a read-only view of the source");

    let source_counts = counts_sqlite(&source_reader).await;
    let source_marker = marker_sqlite(&source_reader).await;
    let source_provider_keys = provider_keys_sqlite(&source_reader).await;
    let source_plugin_secret = plugin_secret_sqlite(&source_reader).await;
    let source_wasm: Vec<u8> =
        sqlx::query_scalar("SELECT wasm FROM plugins WHERE id = 'migration-blob'")
            .fetch_one(&source_reader)
            .await
            .expect("the source plugin BLOB");
    let imported_provider_id = provider.id;
    let imported_key_id = source_provider_keys
        .iter()
        .map(|(id, _, _)| *id)
        .max()
        .expect("at least one imported provider key");

    // Empty target + non-empty rejection ------------------------------------
    let target = Store::connect_url(&url)
        .await
        .expect("a freshly migrated PostgreSQL target");
    let target_reader = AnyPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .expect("a direct view of the PostgreSQL target");

    sqlx::query("INSERT INTO meta (key, value) VALUES ('migration-nonempty', '1')")
        .execute(&target_reader)
        .await
        .expect("a destination marker row");
    let error = migrate_sqlite_to_postgres(&source_path, &target)
        .await
        .expect_err("a non-empty destination must be refused");
    assert!(
        error.contains("not empty"),
        "the refusal must name the non-empty destination: {error}"
    );
    sqlx::query("DELETE FROM meta WHERE key = 'migration-nonempty'")
        .execute(&target_reader)
        .await
        .expect("removing the destination marker row");

    // Import -----------------------------------------------------------------
    let summary = migrate_sqlite_to_postgres(&source_path, &target)
        .await
        .expect("the SQLite import must succeed");
    assert_eq!(
        summary.total_rows,
        source_counts.values().sum::<i64>() as u64,
        "the summary total must match the source row count"
    );
    let target_counts = counts_any(&target_reader).await;
    for (table, source_count) in &source_counts {
        assert_eq!(
            summary.rows_for(table),
            Some(*source_count as u64),
            "summary count for {table}"
        );
        assert_eq!(
            target_counts.get(table),
            Some(source_count),
            "imported row count for {table}"
        );
    }

    // Ciphertext, BLOB and key continuity -----------------------------------
    assert_eq!(marker_any(&target_reader).await, source_marker);
    assert_eq!(
        provider_keys_any(&target_reader).await,
        source_provider_keys
    );
    assert_eq!(
        plugin_secret_any(&target_reader).await,
        source_plugin_secret
    );
    let target_wasm: Vec<u8> =
        sqlx::query_scalar("SELECT wasm FROM plugins WHERE id = 'migration-blob'")
            .fetch_one(&target_reader)
            .await
            .expect("the imported plugin BLOB");
    assert_eq!(target_wasm, source_wasm);
    assert_eq!(
        target
            .upstream_key(provider.id, &keys)
            .await
            .expect("the imported provider key must decrypt with the same master key"),
        first_secret
    );
    target
        .verify_keystore(&keys)
        .await
        .expect("the same master key must decrypt the imported keystore marker");
    let other_key_directory = tempdir().expect("a temporary directory for another master key");
    let other_keys = KeyStore::at(&other_key_directory.path().join("master-key"))
        .expect("a different master key");
    assert!(
        target.verify_keystore(&other_keys).await.is_err(),
        "a different master key must not unlock the imported marker"
    );

    // Identity sequences continue after the explicitly imported ids ---------
    let created = target
        .create_provider(
            NewProvider {
                name: "Post-import provider".into(),
                protocol: ProviderProtocol::OpenAI,
                endpoint: "https://post-import.example.test/v1".into(),
                models: vec!["post-import".into()],
                plugin_id: None,
                mode: "single".into(),
                rewrite: Default::default(),
            },
            "sk-post-import",
            &[],
            &keys,
        )
        .await
        .expect("a provider created after the import");
    assert!(
        created.id > imported_provider_id,
        "provider identity must continue after the imported id {imported_provider_id}, got {}",
        created.id
    );
    let created_key = target
        .add_provider_key(created.id, "sk-post-import-key", None, None, &keys)
        .await
        .expect("a provider key created after the import");
    assert!(
        created_key > imported_key_id,
        "provider-key identity must continue after the imported id {imported_key_id}, got {created_key}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_migration_refuses_an_occupied_older_target_without_changing_it() {
    let Some(base_url) = configured_postgres_server() else {
        return;
    };
    let isolated = IsolatedPostgres::create(&base_url)
        .await
        .unwrap_or_else(|error| panic!("cannot isolate the CLI migration test database: {error}"));
    let url = isolated.url();
    let outcome = tokio::spawn(run_occupied_cli_case(url)).await;
    isolated.teardown().await;
    match outcome {
        Ok(()) => {}
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(error) => panic!("the occupied CLI migration test task failed: {error}"),
    }
}

async fn run_occupied_cli_case(url: String) {
    install_drivers();
    let directory = tempdir().unwrap();
    let keys = KeyStore::testing();

    // A valid SQLite source so only the occupied target decides the result.
    let source_path = directory.path().join("cli-source.db");
    let source = Store::connect(&source_path).await.unwrap();
    source.verify_keystore(&keys).await.unwrap();

    // An older PostgreSQL schema (migrations 1..=5, before the
    // provider_model_sync table and the route strategy migration) with
    // business rows that a later migration would change.
    let old_migrations: Vec<_> = POSTGRES_MIGRATIONS
        .migrations
        .iter()
        .filter(|migration| migration.version <= 5)
        .cloned()
        .collect();
    assert_eq!(old_migrations.len(), 5);
    let old_migrator = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Owned(old_migrations),
        ignore_missing: false,
        locking: true,
        no_tx: false,
    };
    let target_pool = AnyPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await
        .unwrap();
    old_migrator.run(&target_pool).await.unwrap();
    sqlx::query("INSERT INTO meta (key, value) VALUES ('legacy-marker', 'unchanged')")
        .execute(&target_pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO routes (slug, patterns, position, strategy) \
         VALUES ('legacy-route', '[]', 0, 'priority')",
    )
    .execute(&target_pool)
    .await
    .unwrap();

    let target = DatabaseConfig {
        kind: DatabaseKind::Postgres,
        url: url.clone(),
    };
    // Occupy the target like another gateway holding the instance lock.
    let lock = db_settings::acquire_migration_lock_raw(&target)
        .await
        .expect("occupy target with the instance lock");

    let error = migrate_database_cli(&source_path, &target, directory.path(), &keys)
        .await
        .expect_err("an occupied target must be refused");
    assert!(error.contains("already using"), "{error}");

    let version: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&target_pool)
        .await
        .unwrap();
    assert_eq!(version, 5, "the target migration version must not change");
    let sync_tables: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM information_schema.tables \
          WHERE table_schema = current_schema() AND table_name = 'provider_model_sync'",
    )
    .fetch_one(&target_pool)
    .await
    .unwrap();
    assert_eq!(sync_tables, 0, "no later migration may create tables");
    let strategy: String =
        sqlx::query_scalar("SELECT strategy FROM routes WHERE slug = 'legacy-route'")
            .fetch_one(&target_pool)
            .await
            .unwrap();
    assert_eq!(strategy, "priority", "business rows must stay unchanged");
    let marker: String = sqlx::query_scalar("SELECT value FROM meta WHERE key = 'legacy-marker'")
        .fetch_one(&target_pool)
        .await
        .unwrap();
    assert_eq!(marker, "unchanged");

    drop(lock);
    target_pool.close().await;
    drop(source);
}

// ---------------------------------------------------------------------------
// Snapshot queries
// ---------------------------------------------------------------------------

async fn counts_sqlite(reader: &SqlitePool) -> BTreeMap<String, i64> {
    let mut counts = BTreeMap::new();
    for table in IMPORT_TABLE_ORDER {
        let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
        let count: i64 = sqlx::query_scalar(&sql)
            .fetch_one(reader)
            .await
            .unwrap_or_else(|error| panic!("cannot count source table {table}: {error}"));
        counts.insert((*table).to_string(), count);
    }
    counts
}

async fn counts_any(reader: &AnyPool) -> BTreeMap<String, i64> {
    let mut counts = BTreeMap::new();
    for table in IMPORT_TABLE_ORDER {
        let sql = format!("SELECT COUNT(*) FROM \"{table}\"");
        let count: i64 = sqlx::query_scalar(&sql)
            .fetch_one(reader)
            .await
            .unwrap_or_else(|error| panic!("cannot count destination table {table}: {error}"));
        counts.insert((*table).to_string(), count);
    }
    counts
}

async fn marker_sqlite(reader: &SqlitePool) -> (String, String) {
    let row = sqlx::query("SELECT nonce, ciphertext FROM keystore_metadata WHERE id = 1")
        .fetch_one(reader)
        .await
        .expect("the source keystore marker");
    (row.get("nonce"), row.get("ciphertext"))
}

async fn marker_any(reader: &AnyPool) -> (String, String) {
    let row = sqlx::query("SELECT nonce, ciphertext FROM keystore_metadata WHERE id = 1")
        .fetch_one(reader)
        .await
        .expect("the destination keystore marker");
    (row.get("nonce"), row.get("ciphertext"))
}

async fn provider_keys_sqlite(reader: &SqlitePool) -> Vec<(i64, String, String)> {
    sqlx::query("SELECT id, nonce, ciphertext FROM provider_keys ORDER BY id")
        .fetch_all(reader)
        .await
        .expect("the source provider keys")
        .into_iter()
        .map(|row| (row.get("id"), row.get("nonce"), row.get("ciphertext")))
        .collect()
}

async fn provider_keys_any(reader: &AnyPool) -> Vec<(i64, String, String)> {
    sqlx::query("SELECT id, nonce, ciphertext FROM provider_keys ORDER BY id")
        .fetch_all(reader)
        .await
        .expect("the destination provider keys")
        .into_iter()
        .map(|row| (row.get("id"), row.get("nonce"), row.get("ciphertext")))
        .collect()
}

async fn plugin_secret_sqlite(reader: &SqlitePool) -> (String, String) {
    let row = sqlx::query(
        "SELECT nonce, ciphertext FROM plugin_secrets \
          WHERE plugin_id = 'migration-blob' AND key = 'api-token'",
    )
    .fetch_one(reader)
    .await
    .expect("the source plugin secret");
    (row.get("nonce"), row.get("ciphertext"))
}

async fn plugin_secret_any(reader: &AnyPool) -> (String, String) {
    let row = sqlx::query(
        "SELECT nonce, ciphertext FROM plugin_secrets \
          WHERE plugin_id = 'migration-blob' AND key = 'api-token'",
    )
    .fetch_one(reader)
    .await
    .expect("the destination plugin secret");
    (row.get("nonce"), row.get("ciphertext"))
}

// ---------------------------------------------------------------------------
// Isolated PostgreSQL database
// ---------------------------------------------------------------------------

struct IsolatedPostgres {
    name: String,
    base_url: String,
    admin: AnyPool,
}

impl IsolatedPostgres {
    async fn create(base_url: &str) -> Result<Self, String> {
        install_drivers();
        let admin = AnyPoolOptions::new()
            .max_connections(1)
            .connect(base_url)
            .await
            .map_err(|error| format!("cannot connect to the PostgreSQL test server: {error}"))?;
        let name = format!(
            "sepia_test_migration_{}",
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
        let mut last_error = None;
        for _ in 0..5 {
            let terminate = format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
                 WHERE datname = '{}' AND pid <> pg_backend_pid()",
                self.name
            );
            let _ = sqlx::query(&terminate).execute(&self.admin).await;
            match sqlx::query(&format!("DROP DATABASE IF EXISTS \"{}\"", self.name))
                .execute(&self.admin)
                .await
            {
                Ok(_) => {
                    last_error = None;
                    break;
                }
                Err(error) => {
                    last_error = Some(error);
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                }
            }
        }
        if let Some(error) = last_error {
            eprintln!(
                "cleanup: could not drop the temporary migration database {}: {error}",
                self.name
            );
        }
        self.admin.close().await;
    }
}

fn configured_postgres_server() -> Option<String> {
    let value = std::env::var(POSTGRES_URL).unwrap_or_default();
    let url = value.trim();
    if url.is_empty() {
        eprintln!(
            "SKIPPED {POSTGRES_URL}: not set, so the SQLite -> PostgreSQL migration test did not \
             run. Set it to a dedicated PostgreSQL test server URL (database name containing \
             \"test\") to exercise the importer."
        );
        return None;
    }
    let kind = DatabaseKind::from_url(url)
        .unwrap_or_else(|error| panic!("{POSTGRES_URL} is not a usable database URL: {error}"));
    assert_eq!(
        kind,
        DatabaseKind::Postgres,
        "{POSTGRES_URL} must use a postgres:// or postgresql:// URL"
    );
    let name =
        database_name(url).unwrap_or_else(|| panic!("{POSTGRES_URL} must include a database name"));
    assert!(
        name.to_ascii_lowercase().contains("test"),
        "{POSTGRES_URL} points at database {name:?}, which is not recognizably a dedicated test \
         database; refusing to create temporary databases on what may be a production server."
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
    let index = path
        .rfind('/')
        .unwrap_or_else(|| panic!("the test database URL must include a database path"));
    let mut url = format!("{}/{}", &path[..index], name);
    if let Some(query) = query {
        url.push('?');
        url.push_str(query);
    }
    url
}
