//! Offline SQLite -> PostgreSQL import used by the migration command.
//!
//! The importer copies every application table from a completed SQLite
//! database into an already-migrated, empty PostgreSQL database. Rows are
//! streamed one at a time so large bodies are never collected into a Vec, and
//! the copy runs inside a single PostgreSQL transaction. Source files are
//! opened read-only; encrypted columns are copied as opaque text, never
//! decrypted.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use futures_util::TryStreamExt;
use serde::Serialize;
use sqlx::{
    Row,
    sqlite::{SqliteConnectOptions, SqliteConnection, SqlitePool, SqlitePoolOptions},
};

use crate::{
    database::{DatabaseKind, DatabaseTransaction},
    store::Store,
};

/// Application tables in parent-before-child order.
///
/// SQLite internal tables (`sqlite_sequence`, `sqlite_stat1`, ...),
/// `_sqlx_migrations` and the `sepia_write_lock` coordination table are
/// bookkeeping and are intentionally absent. PostgreSQL/MySQL create
/// `sepia_write_lock` with its row already present.
pub const IMPORT_TABLE_ORDER: &[&str] = &[
    "meta",
    "admins",
    "sessions",
    "keystore_metadata",
    "workspace_settings",
    "site_replication",
    "replica_pairings",
    "catalog_meta",
    "channel_groups",
    "model_metadata",
    "model_source_metadata",
    "model_groups",
    "proxy_pools",
    "proxy_subscriptions",
    "proxy_entries",
    "proxy_health",
    "providers",
    "provider_endpoints",
    "provider_keys",
    "provider_models",
    "provider_model_sync",
    "provider_monitor",
    "provider_monitor_checks",
    "model_fingerprint_runs",
    "routes",
    "route_candidates",
    "client_keys",
    "client_key_policies",
    "requests",
    "attempts",
    "request_bodies",
    "realtime_sessions",
    "realtime_events",
    "quota_usage",
    "quota_reservations",
    "quota_model_usage",
    "api_responses",
    "conversations",
    "conversation_items",
    "auxiliary_tasks",
    "users",
    "webauthn_credentials",
    "webauthn_challenges",
    "admin_totp",
    "plugins",
    "plugin_kv",
    "plugin_secrets",
    "ai_pool_services",
    "mcp_audit",
];

/// Tables derived from the request rows (`rollup.rs`). They are rebuilt from
/// the imported data and are never imported, like the SQLite bookkeeping.
pub(crate) const DERIVED_TABLES: &[&str] = &[
    "usage_hourly",
    "usage_hourly_dirty",
    "usage_rollup_meta",
    "traffic_hourly",
    "traffic_hourly_dirty",
];

/// Tables an older source database may predate. A destination always has them
/// Tables an older source database may predate. A destination always has them
/// after its own migrations, so a source without the table imports zero rows.
pub(crate) const OPTIONAL_TABLES: &[&str] = &[
    "site_replication",
    "replica_pairings",
    "admin_totp",
    "model_source_metadata",
    "provider_model_sync",
    "provider_monitor",
    "provider_monitor_checks",
    "model_fingerprint_runs",
];

/// `copy_table` inserts only the source columns. Omit an added column only
/// when PostgreSQL's implicit NULL or explicit default matches SQLite's
/// upgrade of an existing row. Never infer compatibility from a name alone.
const LEGACY_OMISSIONS: &[(&str, &str)] = &[
    // Nullable columns.
    ("client_keys", "client_key_nonce"),
    ("client_keys", "client_key_ciphertext"),
    ("requests", "priced"),
    ("requests", "privacy"),
    ("requests", "reasoning_effort"),
    ("client_keys", "deleting_at"),
    ("providers", "deleting_at"),
    // SQLite 0058/0059 and PostgreSQL 0022/0023 leave older rows NULL.
    ("attempts", "protocol"),
    ("replica_pairings", "replica_version"),
    ("replica_pairings", "sync_version"),
    ("site_replication", "last_contact_at"),
    ("site_replication", "primary_version"),
    // NOT NULL with matching defaults (PostgreSQL 0017 and 0019).
    ("requests", "origin_site"),
    ("site_replication", "backfill_through"),
    ("site_replication", "backfill_count"),
    ("requests", "backfill_hold"),
    // SQLite 0060 / PostgreSQL+MySQL 0024: traffic byte counters default 0.
    ("requests", "bytes_from_client"),
    ("requests", "bytes_to_client"),
    ("attempts", "bytes_to_upstream"),
    ("attempts", "bytes_from_upstream"),
];

/// SQLite INTEGER columns that are BOOLEAN in the PostgreSQL schema.
pub(crate) const BOOLEAN_COLUMNS: &[(&str, &str)] = &[
    ("providers", "enabled"),
    ("provider_model_sync", "enabled"),
    ("provider_monitor", "enabled"),
    ("provider_keys", "disabled"),
    ("routes", "is_default"),
    ("routes", "enabled"),
    ("routes", "list_members"),
    ("client_keys", "enabled"),
    ("client_keys", "mcp_enabled"),
    ("client_keys", "mcp_write"),
    ("quota_reservations", "model_bound"),
    ("api_responses", "background"),
    ("api_responses", "cancel_requested"),
    ("plugins", "enabled"),
    ("ai_pool_services", "enabled"),
    ("mcp_audit", "write"),
    ("mcp_audit", "ok"),
    ("proxy_pools", "enabled"),
    ("proxy_entries", "enabled"),
    ("proxy_subscriptions", "enabled"),
];

/// PostgreSQL tables whose `id` is a BIGINT identity column. Their sequences
/// must continue after the largest explicitly imported id.
pub(crate) const IDENTITY_TABLES: &[&str] = &[
    "providers",
    "provider_endpoints",
    "provider_keys",
    "routes",
    "route_candidates",
    "client_keys",
    "attempts",
    "users",
    "webauthn_credentials",
    "ai_pool_services",
    "model_groups",
    "mcp_audit",
    "proxy_pools",
    "proxy_entries",
    "proxy_subscriptions",
    "provider_monitor_checks",
    "model_fingerprint_runs",
    "replica_pairings",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableImport {
    pub table: String,
    pub rows: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportSummary {
    /// Counts in [`IMPORT_TABLE_ORDER`], including empty tables.
    pub tables: Vec<TableImport>,
    pub total_rows: u64,
}

impl ImportSummary {
    pub fn rows_for(&self, table: &str) -> Option<u64> {
        self.tables
            .iter()
            .find(|entry| entry.table == table)
            .map(|entry| entry.rows)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnKind {
    Integer,
    Boolean,
    Text,
    Blob,
    Real,
}

#[derive(Debug, Clone)]
pub(crate) struct SourceColumn {
    pub(crate) name: String,
    pub(crate) declared_type: String,
    pub(crate) kind: ColumnKind,
    pub(crate) integer_primary_key: i64,
}

type SourceSchema = BTreeMap<String, Vec<SourceColumn>>;

/// Import every application table from `source_path` into `target`.
///
/// The destination must be PostgreSQL and every application table must be
/// empty. The copy and identity-sequence restarts are atomic: any error rolls
/// the PostgreSQL transaction back. Later inserts therefore continue after the
/// explicitly imported ids.
///
/// The caller is expected to verify row counts, foreign-key validity and the
/// keystore marker (`Store::verify_keystore`) after this returns successfully.
pub async fn migrate_sqlite_to_postgres(
    source_path: &Path,
    target: &Store,
) -> Result<ImportSummary, String> {
    migrate_sqlite_to_postgres_with_progress(source_path, target, |_, _, _| {}).await
}

/// Offline CLI migration. Mirrors the console switch order: verify the source
/// key, run the read-only preflight, take the raw target instance lock, then
/// re-check that the target is still empty before creating or upgrading any
/// target schema. A target that is occupied or non-empty is refused without
/// changing its migration version, schema or rows.
pub async fn migrate_database_cli(
    source_path: &Path,
    target: &crate::db_settings::DatabaseConfig,
    directory: &Path,
    keys: &crate::KeyStore,
) -> Result<ImportSummary, String> {
    if target.kind != DatabaseKind::Postgres {
        return Err("migration destination must be PostgreSQL".into());
    }
    verify_source_key(source_path, keys).await?;
    let preflight = crate::db_settings::preflight(target, directory, keys, "migrate").await?;
    if !preflight.empty {
        return Err("migration target database must be empty".into());
    }
    let _lock = crate::db_settings::acquire_migration_lock_raw(target).await?;
    let info = crate::db_settings::test_connection(target, directory).await?;
    if !info["empty"].as_bool().unwrap_or(false) {
        return Err("migration target database is not empty".into());
    }
    let url = crate::db_settings::resolve_url(target, directory)?;
    let store = Store::connect_url(&url).await?;
    let summary = migrate_sqlite_to_postgres(source_path, &store).await?;
    store.verify_keystore(keys).await?;
    Ok(summary)
}

/// Progress-aware migration used by the settings switch. Callback indices are
/// one-based and emitted after each table has been copied in the same atomic
/// import transaction.
pub async fn migrate_sqlite_to_postgres_with_progress<F>(
    source_path: &Path,
    target: &Store,
    on_table: F,
) -> Result<ImportSummary, String>
where
    F: FnMut(&str, usize, usize) + Send,
{
    if target.pool.kind() != DatabaseKind::Postgres {
        return Err("SQLite import requires a PostgreSQL destination database".into());
    }
    let source = open_source(source_path).await?;
    let result = run_import(&source, target, on_table).await;
    source.close().await;
    result
}

/// CLI and console source preflight. Check schema, marker and SQLite integrity
/// on one read-only snapshot. Only fixed diagnostics and identifiers from
/// shipped migrations may reach the caller.
pub async fn verify_source_key(path: &Path, keys: &crate::KeyStore) -> Result<(), String> {
    let source = open_source(path)
        .await
        .map_err(|_| "source database could not be opened")?;
    let result = async {
        let mut snapshot = source
            .begin()
            .await
            .map_err(|_| "cannot read SQLite source")?;
        let schema = check_source_tables(&mut snapshot).await?;
        let marker: (String, String) =
            sqlx::query_as("SELECT nonce, ciphertext FROM keystore_metadata WHERE id = 1")
                .fetch_one(&mut *snapshot)
                .await
                .map_err(|_| "source keystore marker unavailable")?;
        match keys.decrypt(&marker.0, &marker.1) {
            Ok(value) if &*value == "sepia-key-check-v1" => Ok(()),
            _ => Err("master key cannot decrypt source credentials".to_string()),
        }?;
        check_sqlite_integrity(&mut snapshot)
            .await
            .map_err(|_| "source database integrity check failed")?;
        check_sqlite_foreign_keys(&mut snapshot, &schema)
            .await
            .map_err(|_| "source database foreign-key check failed".to_string())
    }
    .await;
    source.close().await;
    result
}

async fn open_source(path: &Path) -> Result<SqlitePool, String> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| format!("cannot open SQLite source database: {error}"))
}

async fn run_import<F>(
    source: &SqlitePool,
    target: &Store,
    on_table: F,
) -> Result<ImportSummary, String>
where
    F: FnMut(&str, usize, usize) + Send,
{
    // One pooled connection and one read transaction: integrity, schema and
    // data all observe the same SQLite snapshot even while a stray writer is
    // attached.
    let mut snapshot = source
        .begin()
        .await
        .map_err(|error| format!("cannot start the SQLite read snapshot: {error}"))?;
    // Force the deferred transaction's snapshot before integrity_check so the
    // integrity, schema and row reads all use the same database version.
    let _: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sqlite_master")
        .fetch_one(&mut *snapshot)
        .await
        .map_err(|error| format!("cannot open the SQLite read snapshot: {error}"))?;

    let schema = verify_source_integrity(&mut snapshot).await?;
    validate_schema(&schema, target).await?;

    let mut transaction = target
        .pool
        .begin()
        .await
        .map_err(|error| format!("cannot start PostgreSQL import transaction: {error}"))?;
    if let Err(error) = ensure_destination_empty(&mut transaction).await {
        let _ = transaction.rollback().await;
        return Err(error);
    }
    let summary = match copy_tables(&mut snapshot, &schema, &mut transaction, on_table).await {
        Ok(summary) => summary,
        Err(error) => {
            let _ = transaction.rollback().await;
            return Err(error);
        }
    };
    if let Err(error) = reset_import_sequences(&mut transaction).await {
        let _ = transaction.rollback().await;
        return Err(error);
    }
    transaction
        .commit()
        .await
        .map_err(|error| format!("cannot commit PostgreSQL import transaction: {error}"))?;
    let _ = snapshot.rollback().await;
    Ok(summary)
}

const UPGRADE_SOURCE: &str = "Back up SQLite, upgrade a copy with this Sepia version, then stop \
    Sepia and retry with the copy and an empty PostgreSQL database.";

// Child table, child column, parent table, parent column.
type ForeignKey = (String, String, String, String);

struct ReferenceSchema {
    columns: SourceSchema,
    foreign_keys: BTreeSet<ForeignKey>,
}

/// Derive the expected layout from the shipped migrations, never by running
/// them on the source. Only the immutable reference layout is cached.
async fn reference_schema() -> Result<&'static ReferenceSchema, String> {
    use sqlx::Connection;

    static SCHEMA: tokio::sync::OnceCell<ReferenceSchema> = tokio::sync::OnceCell::const_new();
    const UNAVAILABLE: &str = "cannot load the SQLite reference schema";
    SCHEMA
        .get_or_try_init(|| async {
            let mut db = SqliteConnection::connect("sqlite::memory:")
                .await
                .map_err(|_| UNAVAILABLE)?;
            crate::MIGRATIONS
                .run_direct(&mut db)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let mut schema = SourceSchema::new();
            for &table in IMPORT_TABLE_ORDER {
                let columns = read_source_columns(&mut db, table)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                if columns.is_empty() {
                    return Err(UNAVAILABLE.to_string());
                }
                schema.insert(table.to_string(), columns);
            }
            Ok(ReferenceSchema {
                columns: schema,
                foreign_keys: single_column_foreign_keys(&mut db).await?,
            })
        })
        .await
}

async fn check_source_tables(source: &mut SqliteConnection) -> Result<SourceSchema, String> {
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&mut *source)
            .await
            .map_err(|_| "cannot list SQLite source tables")?;
    let has = |name: &str| tables.iter().any(|table| table == name);
    for table in IMPORT_TABLE_ORDER {
        if !has(table) && !is_optional_table(table) {
            return Err(format!(
                "SQLite source is missing table \"{table}\". {UPGRADE_SOURCE}"
            ));
        }
    }

    // PostgreSQL 0011 already ran on an empty target. SQLite 0046 would
    // insert only absent settings, and only if there is a monitor to copy.
    if has("provider_monitor") {
        let unverified = || {
            format!(
                "Cannot verify SQLite migration 0046 (provider_monitor settings). {UPGRADE_SOURCE}"
            )
        };
        let would_insert: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM provider_monitor) AND \
             (SELECT COUNT(DISTINCT key) FROM workspace_settings WHERE key IN (\
             'provider_monitor_interval_seconds', 'provider_monitor_timeout_seconds', \
             'provider_monitor_failure_threshold', 'provider_monitor_recovery_threshold')) < 4",
        )
        .fetch_one(&mut *source)
        .await
        .map_err(|_| unverified())?;
        if would_insert && (!has("_sqlx_migrations") || !monitor_settings_migrated(source).await) {
            return Err(unverified());
        }
    }

    let reference = reference_schema().await?;
    let mut schema = SourceSchema::new();
    for table in &tables {
        if table.starts_with("sqlite_")
            || table == "_sqlx_migrations"
            || table == "sepia_write_lock"
            || DERIVED_TABLES.contains(&table.as_str())
        {
            continue;
        }
        // Never forward source-supplied identifiers, type text or driver errors.
        let Some((table, expected)) = reference.columns.get_key_value(table) else {
            return Err(format!("Unexpected SQLite source table. {UPGRADE_SOURCE}"));
        };
        let incompatible =
            || format!("Incompatible SQLite columns in \"{table}\". {UPGRADE_SOURCE}");
        let columns = read_source_columns(source, table)
            .await
            .map_err(|_| incompatible())?;
        let mut missing: BTreeMap<_, _> = expected
            .iter()
            .map(|column| (column.name.as_str(), column.kind))
            .collect();
        for column in &columns {
            // The Boolean conversion is selected by name, so also check the
            // underlying SQLite affinity, even when the table has no rows.
            if missing.remove(column.name.as_str()) != Some(column.kind)
                || (column.kind == ColumnKind::Boolean
                    && !matches!(
                        classify_declared_type(&column.declared_type),
                        Ok(ColumnKind::Integer)
                    ))
            {
                return Err(incompatible());
            }
        }
        for name in missing.keys() {
            check_legacy_omission(table, name)
                .map_err(|_| format!("SQLite source lacks {table}.{name}. {UPGRADE_SOURCE}"))?;
        }
        if columns.is_empty() || schema.insert(table.clone(), columns).is_some() {
            return Err(incompatible());
        }
    }
    Ok(schema)
}

async fn monitor_settings_migrated(source: &mut SqliteConnection) -> bool {
    let Some(step) = crate::MIGRATIONS.iter().find(|m| m.version == 46) else {
        return false;
    };
    // Later versions don't prove this data-only migration ran. A verified
    // upgrade, even on an empty table, must not be replayed on newer rows.
    sqlx::query_scalar::<_, bool>(
        "SELECT success = 1 AND checksum = ? FROM _sqlx_migrations WHERE version = ? LIMIT 2",
    )
    .bind(step.checksum.as_ref())
    .bind(step.version)
    .fetch_all(source)
    .await
    .is_ok_and(|matches| matches == [true])
}

async fn verify_source_integrity(source: &mut SqliteConnection) -> Result<SourceSchema, String> {
    // Recheck on the actual import snapshot, including for direct callers.
    let schema = check_source_tables(source).await?;
    check_sqlite_integrity(source).await?;
    check_sqlite_foreign_keys(source, &schema).await?;
    Ok(schema)
}

async fn check_sqlite_integrity(source: &mut SqliteConnection) -> Result<(), String> {
    let check: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(source)
        .await
        .map_err(|error| format!("cannot run SQLite integrity_check: {error}"))?;
    if check.len() != 1 || !check[0].eq_ignore_ascii_case("ok") {
        let detail = check.into_iter().take(5).collect::<Vec<_>>().join("; ");
        return Err(format!("SQLite integrity_check failed: {detail}"));
    }
    Ok(())
}

// All shipped relationships name one parent column. A component of a
// composite source FK is not equivalent: a NULL sibling can exempt the row.
async fn single_column_foreign_keys(
    source: &mut SqliteConnection,
) -> Result<BTreeSet<ForeignKey>, String> {
    sqlx::query_as::<_, ForeignKey>(
        r#"SELECT m.name, fk."from", fk."table", fk."to"
           FROM sqlite_master AS m CROSS JOIN pragma_foreign_key_list(m.name) AS fk
           WHERE m.type = 'table'
           GROUP BY m.name, fk.id HAVING COUNT(*) = 1 AND fk."to" IS NOT NULL"#,
    )
    .fetch(source)
    .try_collect()
    .await
    .map_err(|_| "cannot read SQLite foreign keys".to_string())
}

async fn check_sqlite_foreign_keys(
    source: &mut SqliteConnection,
    schema: &SourceSchema,
) -> Result<(), String> {
    let violation =
        |table: &str| format!("SQLite foreign_key_check failed (first offending table: {table})");
    let violations: Option<String> =
        sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check LIMIT 1")
            .fetch_optional(&mut *source)
            .await
            .map_err(|_| "cannot run SQLite foreign_key_check")?;
    if let Some(table) = violations {
        return Err(violation(&table));
    }

    // SQLite checks only declared FKs. Probe just the missing relationships,
    // once per affected table, using only identifiers from shipped migrations.
    let reference = reference_schema().await?;
    let declared = single_column_foreign_keys(source).await?;
    let mut probes = BTreeMap::<&str, Vec<String>>::new();
    for (table, column, parent, key) in reference.foreign_keys.difference(&declared) {
        let Some(columns) = schema.get(table) else {
            continue; // An absent optional table has no rows to import.
        };
        if !columns.iter().any(|c| c.name == *column) {
            continue; // Already validated as a legacy omission.
        }
        let column = quote_identifier(column);
        probes.entry(table).or_default().push(format!(
            "(c.{column} IS NOT NULL AND NOT EXISTS \
             (SELECT 1 FROM {} AS p WHERE p.{} = c.{column} COLLATE BINARY))",
            quote_identifier(parent),
            quote_identifier(key)
        ));
    }
    for (table, conditions) in probes {
        let sql = format!(
            "SELECT 1 FROM {} AS c WHERE {} LIMIT 1",
            quote_identifier(table),
            conditions.join(" OR ")
        );
        if sqlx::query(&sql)
            .fetch_optional(&mut *source)
            .await
            .map_err(|_| "cannot verify SQLite foreign keys")?
            .is_some()
        {
            return Err(violation(table));
        }
    }
    Ok(())
}

async fn validate_schema(schema: &SourceSchema, target: &Store) -> Result<(), String> {
    let mut issues = Vec::new();
    let expected: BTreeSet<&str> = IMPORT_TABLE_ORDER.iter().copied().collect();
    let target_columns = read_target_columns(target).await?;

    for table in IMPORT_TABLE_ORDER {
        let Some(columns) = schema.get(*table) else {
            continue;
        };
        let Some(target_table) = target_columns.get(*table) else {
            issues.push(format!("destination is missing table \"{table}\""));
            continue;
        };
        let source_names: BTreeSet<&str> =
            columns.iter().map(|column| column.name.as_str()).collect();
        let target_names: BTreeSet<&str> = target_table.keys().map(String::as_str).collect();
        for missing in source_names.difference(&target_names) {
            issues.push(format!(
                "destination table \"{table}\" is missing column \"{missing}\""
            ));
        }
        for extra in target_names.difference(&source_names) {
            if let Err(issue) = check_legacy_omission(table, extra) {
                issues.push(issue);
            }
        }
        for column in columns {
            let Some(target_type) = target_table.get(&column.name) else {
                continue;
            };
            let accepted = match column.kind {
                ColumnKind::Integer => &["bigint", "integer"][..],
                ColumnKind::Boolean => &["boolean"][..],
                ColumnKind::Text => &["text", "character varying"][..],
                ColumnKind::Blob => &["bytea"][..],
                ColumnKind::Real => &["double precision", "real"][..],
            };
            if !accepted.contains(&base_data_type(target_type)) {
                issues.push(format!(
                    "column \"{table}.{}\" maps to PostgreSQL type \"{target_type}\", expected one of {accepted:?}",
                    column.name
                ));
            }
        }
    }

    // The destination's BOOLEAN columns must be exactly the columns whose
    // SQLite values this importer converts from 0/1.
    let expected_booleans: BTreeSet<(&str, &str)> = BOOLEAN_COLUMNS.iter().copied().collect();
    for (table, columns) in &target_columns {
        if !expected.contains(table.as_str()) {
            continue;
        }
        for (column, data_type) in columns {
            if base_data_type(data_type) == "boolean"
                && !expected_booleans.contains(&(table.as_str(), column.as_str()))
            {
                issues.push(format!(
                    "destination BOOLEAN column \"{table}.{column}\" has no importer conversion"
                ));
            }
        }
    }
    for (table, column) in BOOLEAN_COLUMNS {
        match target_columns
            .get(*table)
            .and_then(|columns| columns.get(*column))
        {
            Some(data_type) if base_data_type(data_type) == "boolean" => {}
            Some(data_type) => issues.push(format!(
                "destination column \"{table}.{column}\" is \"{data_type}\", expected \"boolean\""
            )),
            None => issues.push(format!(
                "destination is missing BOOLEAN column \"{table}.{column}\""
            )),
        }
    }

    if issues.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "schema mismatch between SQLite source and PostgreSQL destination:\n- {}",
            issues.join("\n- ")
        ))
    }
}

pub(crate) async fn read_source_columns(
    source: &mut SqliteConnection,
    table: &str,
) -> Result<Vec<SourceColumn>, String> {
    let sql = format!("PRAGMA table_info({})", quote_identifier(table));
    let rows = sqlx::query(&sql)
        .fetch_all(&mut *source)
        .await
        .map_err(|error| format!("cannot read SQLite schema for table \"{table}\": {error}"))?;
    let mut columns = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row
            .try_get(1)
            .map_err(|error| format!("cannot read column name for table \"{table}\": {error}"))?;
        let declared: String = row
            .try_get(2)
            .map_err(|error| format!("cannot read type of \"{table}.{name}\": {error}"))?;
        let integer_primary_key: i64 = row
            .try_get(5)
            .map_err(|error| format!("cannot read primary key of \"{table}.{name}\": {error}"))?;
        let declared_kind = classify_declared_type(&declared)
            .map_err(|error| format!("unsupported SQLite type for \"{table}.{name}\": {error}"))?;
        let kind = if is_boolean_column(table, &name) {
            ColumnKind::Boolean
        } else {
            declared_kind
        };
        columns.push(SourceColumn {
            name,
            declared_type: declared,
            kind,
            integer_primary_key,
        });
    }
    Ok(columns)
}

pub(crate) fn classify_declared_type(declared: &str) -> Result<ColumnKind, String> {
    let normalized = declared.trim().to_ascii_uppercase();
    if normalized.contains("INT") {
        return Ok(ColumnKind::Integer);
    }
    if normalized.contains("CHAR") || normalized.contains("TEXT") || normalized.contains("CLOB") {
        return Ok(ColumnKind::Text);
    }
    if normalized.contains("BLOB") || normalized.is_empty() {
        return Ok(ColumnKind::Blob);
    }
    if normalized.contains("REAL") || normalized.contains("FLOA") || normalized.contains("DOUB") {
        return Ok(ColumnKind::Real);
    }
    Err(format!("\"{declared}\""))
}

async fn read_target_columns(
    target: &Store,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, String> {
    let rows = sqlx::query(
        "SELECT c.relname::text AS table_name, \
                a.attname::text AS column_name, \
                format_type(a.atttypid, a.atttypmod)::text AS data_type \
           FROM pg_catalog.pg_class c \
           JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
           JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid \
          WHERE n.nspname = current_schema() \
            AND c.relkind IN ('r', 'p') \
            AND a.attnum > 0 \
            AND NOT a.attisdropped \
          ORDER BY c.relname, a.attnum",
    )
    .fetch_all(&target.pool)
    .await
    .map_err(|error| format!("cannot read PostgreSQL destination schema: {error}"))?;

    let mut tables: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for row in rows {
        let table: String = row
            .try_get("table_name")
            .map_err(|error| format!("cannot read destination table name: {error}"))?;
        let column: String = row
            .try_get("column_name")
            .map_err(|error| format!("cannot read destination column name: {error}"))?;
        let data_type: String = row
            .try_get("data_type")
            .map_err(|error| format!("cannot read destination column type: {error}"))?;
        tables.entry(table).or_default().insert(column, data_type);
    }
    Ok(tables)
}

async fn ensure_destination_empty(transaction: &mut DatabaseTransaction<'_>) -> Result<(), String> {
    for table in IMPORT_TABLE_ORDER {
        let sql = format!("SELECT 1 FROM {} LIMIT 1", quote_identifier(table));
        let existing = sqlx::query(&sql)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|error| format!("cannot check destination table \"{table}\": {error}"))?;
        if existing.is_some() {
            return Err(format!(
                "PostgreSQL destination table \"{table}\" is not empty; import requires an empty database"
            ));
        }
    }
    Ok(())
}

async fn copy_tables<F>(
    source: &mut SqliteConnection,
    schema: &SourceSchema,
    transaction: &mut DatabaseTransaction<'_>,
    mut on_table: F,
) -> Result<ImportSummary, String>
where
    F: FnMut(&str, usize, usize) + Send,
{
    let mut tables = Vec::with_capacity(IMPORT_TABLE_ORDER.len());
    let mut total_rows = 0u64;
    for table in IMPORT_TABLE_ORDER {
        let rows = match schema.get(*table) {
            Some(columns) => copy_table(&mut *source, table, columns, transaction).await?,
            // A source that predates the table has nothing to copy; the
            // destination's own migrations already created it empty.
            None if is_optional_table(table) => 0,
            None => {
                return Err(format!(
                    "source schema for table \"{table}\" is unavailable"
                ));
            }
        };
        total_rows += rows;
        tables.push(TableImport {
            table: (*table).to_string(),
            rows,
        });
        on_table(table, tables.len(), IMPORT_TABLE_ORDER.len());
    }
    Ok(ImportSummary { tables, total_rows })
}

async fn copy_table(
    source: &mut SqliteConnection,
    table: &str,
    columns: &[SourceColumn],
    transaction: &mut DatabaseTransaction<'_>,
) -> Result<u64, String> {
    let column_list = columns
        .iter()
        .map(|column| quote_identifier(&column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let placeholders = vec!["?"; columns.len()].join(", ");
    let select_sql = format!(
        "SELECT {column_list} FROM {}{}",
        quote_identifier(table),
        primary_key_order(columns)
    );
    let insert_sql = format!(
        "INSERT INTO {} ({column_list}) VALUES ({placeholders})",
        quote_identifier(table)
    );

    let mut rows = sqlx::query(&select_sql).fetch(&mut *source);
    let mut copied = 0u64;
    while let Some(row) = rows
        .try_next()
        .await
        .map_err(|error| format!("cannot read rows from SQLite table \"{table}\": {error}"))?
    {
        let mut query = sqlx::query(&insert_sql);
        for (index, column) in columns.iter().enumerate() {
            query = match column.kind {
                ColumnKind::Integer => {
                    let value: Option<i64> = row.try_get(index).map_err(|error| {
                        format!(
                            "cannot read SQLite column \"{table}.{}\": {error}",
                            column.name
                        )
                    })?;
                    query.bind(value)
                }
                ColumnKind::Boolean => {
                    let value: Option<i64> = row.try_get(index).map_err(|error| {
                        format!(
                            "cannot read SQLite column \"{table}.{}\": {error}",
                            column.name
                        )
                    })?;
                    query.bind(value.map(|value| value != 0))
                }
                ColumnKind::Text => {
                    let value: Option<String> = row.try_get(index).map_err(|error| {
                        format!(
                            "cannot read SQLite column \"{table}.{}\": {error}",
                            column.name
                        )
                    })?;
                    query.bind(value)
                }
                ColumnKind::Blob => {
                    let value: Option<Vec<u8>> = row.try_get(index).map_err(|error| {
                        format!(
                            "cannot read SQLite column \"{table}.{}\": {error}",
                            column.name
                        )
                    })?;
                    query.bind(value)
                }
                ColumnKind::Real => {
                    let value: Option<f64> = row.try_get(index).map_err(|error| {
                        format!(
                            "cannot read SQLite column \"{table}.{}\": {error}",
                            column.name
                        )
                    })?;
                    query.bind(value)
                }
            };
        }
        query.execute(&mut *transaction).await.map_err(|error| {
            format!(
                "cannot import row {} into PostgreSQL table \"{table}\": {error}",
                copied + 1
            )
        })?;
        copied += 1;
    }
    Ok(copied)
}

fn primary_key_order(columns: &[SourceColumn]) -> String {
    let mut primary_keys: Vec<&SourceColumn> = columns
        .iter()
        .filter(|column| column.integer_primary_key > 0)
        .collect();
    primary_keys.sort_by_key(|column| column.integer_primary_key);
    if primary_keys.is_empty() {
        return String::new();
    }
    let list = primary_keys
        .iter()
        .map(|column| quote_identifier(&column.name))
        .collect::<Vec<_>>()
        .join(", ");
    format!(" ORDER BY {list}")
}

/// Advance every identity sequence in the same transaction as the import.
/// `ALTER SEQUENCE ... RESTART` is transactional, unlike `setval`, so a
/// failure here rolls the imported rows back with the sequence changes.
fn import_identity_tables() -> impl Iterator<Item = &'static str> {
    // Only full imports replace realtime events. Replica sync keeps them local.
    IDENTITY_TABLES.iter().copied().chain(["realtime_events"])
}

#[test]
fn only_full_imports_reset_the_realtime_sequence() {
    assert!(!IDENTITY_TABLES.contains(&"realtime_events"));
    assert!(import_identity_tables().any(|table| table == "realtime_events"));
}

pub(crate) async fn reset_import_sequences(
    transaction: &mut DatabaseTransaction<'_>,
) -> Result<(), String> {
    reset_sequences_for_tables(transaction, import_identity_tables()).await
}

pub(crate) async fn reset_identity_sequences(
    transaction: &mut DatabaseTransaction<'_>,
) -> Result<(), String> {
    reset_sequences_for_tables(transaction, IDENTITY_TABLES.iter().copied()).await
}

async fn reset_sequences_for_tables(
    transaction: &mut DatabaseTransaction<'_>,
    tables: impl Iterator<Item = &'static str>,
) -> Result<(), String> {
    for table in tables {
        let max_sql = format!(
            "SELECT MAX({}) FROM {}",
            quote_identifier("id"),
            quote_identifier(table)
        );
        let max_id: Option<i64> = sqlx::query_scalar(&max_sql)
            .fetch_one(&mut *transaction)
            .await
            .map_err(|error| format!("cannot read maximum id from table \"{table}\": {error}"))?;
        let sequence = sqlx::query(
            "SELECT n.nspname::text AS schema_name, c.relname::text AS sequence_name \
               FROM pg_catalog.pg_class c \
               JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
              WHERE c.oid = pg_get_serial_sequence(?, ?)::regclass",
        )
        .bind(table)
        .bind("id")
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|error| {
            format!("cannot resolve identity sequence for table \"{table}\": {error}")
        })?
        .ok_or_else(|| {
            format!("PostgreSQL table \"{table}\" has no identity sequence on column \"id\"")
        })?;
        let schema: String = sequence.try_get("schema_name").map_err(|error| {
            format!("cannot read sequence schema for table \"{table}\": {error}")
        })?;
        let sequence_name: String = sequence
            .try_get("sequence_name")
            .map_err(|error| format!("cannot read sequence name for table \"{table}\": {error}"))?;
        // Next identity value: max + 1, or 1 when the imported table is empty.
        let restart = max_id.map(|max_id| max_id.saturating_add(1)).unwrap_or(1);
        let sql = format!(
            "ALTER SEQUENCE {}.{} RESTART WITH {restart}",
            quote_identifier(&schema),
            quote_identifier(&sequence_name)
        );
        sqlx::query(&sql)
            .execute(&mut *transaction)
            .await
            .map_err(|error| {
                format!(
                    "cannot restart sequence \"{schema}.{sequence_name}\" for table \"{table}\": {error}"
                )
            })?;
    }
    Ok(())
}

pub(crate) fn is_boolean_column(table: &str, column: &str) -> bool {
    BOOLEAN_COLUMNS
        .iter()
        .any(|(known_table, known_column)| *known_table == table && *known_column == column)
}

pub(crate) fn is_optional_table(table: &str) -> bool {
    OPTIONAL_TABLES.contains(&table)
}

fn check_legacy_omission(table: &str, column: &str) -> Result<(), String> {
    if LEGACY_OMISSIONS.contains(&(table, column)) {
        return Ok(());
    }
    Err(format!(
        "destination table \"{table}\" has extra column \"{column}\" with no source data; \
         the SQLite source may be outdated. {UPGRADE_SOURCE}"
    ))
}

#[cfg(test)]
mod migration_preflight_legacy {
    use super::*;
    use sqlx::{Connection, migrate::Migrate};

    async fn historical_source(version: i64) -> SqliteConnection {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        migrate_through(&mut db, version).await;
        db
    }

    async fn migrate_through(db: &mut SqliteConnection, version: i64) {
        db.ensure_migrations_table().await.unwrap();
        for step in crate::MIGRATIONS
            .iter()
            .take_while(|m| m.version <= version)
        {
            db.apply(step).await.unwrap();
        }
    }

    async fn add_monitors(db: &mut SqliteConnection) {
        sqlx::raw_sql(
            "INSERT INTO providers (id, name, protocol, endpoint) VALUES \
             (2, 'second', 'openai', 'https://second.invalid'), \
             (1, 'first', 'openai', 'https://first.invalid'); \
             INSERT INTO provider_monitor (provider_id, enabled, interval_seconds, timeout_seconds, \
                 failure_threshold, recovery_threshold) VALUES (2, 1, 90, 15, 4, 5), (1, 1, 20, 7, 2, 3)",
        )
        .execute(db)
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn sources_before_attempt_protocol_and_site_presence_remain_compatible() {
        for version in [57, 58, 59] {
            let mut db = historical_source(version).await;
            let schema = verify_source_integrity(&mut db).await.unwrap();
            for (table, name, introduced) in [
                ("attempts", "protocol", 58),
                ("replica_pairings", "replica_version", 59),
                ("replica_pairings", "sync_version", 59),
                ("site_replication", "last_contact_at", 59),
                ("site_replication", "primary_version", 59),
            ] {
                assert_eq!(
                    schema[table].iter().any(|column| column.name == name),
                    version >= introduced,
                    "SQLite {version}: {table}.{name}"
                );
            }
        }
    }

    async fn marked_source_0052(path: &Path) -> (SqliteConnection, crate::KeyStore) {
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true);
        let mut db = SqliteConnection::connect_with(&options).await.unwrap();
        migrate_through(&mut db, 52).await;
        let keys = crate::KeyStore::testing();
        let (nonce, ciphertext) = keys.encrypt("sepia-key-check-v1").unwrap();
        sqlx::query("INSERT INTO keystore_metadata VALUES (1, ?, ?)")
            .bind(nonce)
            .bind(ciphertext)
            .execute(&mut db)
            .await
            .unwrap();
        (db, keys)
    }

    #[tokio::test]
    async fn cli_rejects_orphan_attempt_before_target_preflight() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.db");
        let (mut db, keys) = marked_source_0052(&path).await;
        let target = crate::db_settings::DatabaseConfig {
            kind: DatabaseKind::Postgres,
            url: String::new(),
        };
        // A healthy 0052 source reaches target URL validation, never a connection.
        let control = migrate_database_cli(&path, &target, directory.path(), &keys)
            .await
            .unwrap_err();
        assert_eq!(control, "database URL is empty or malformed");

        sqlx::raw_sql(
            "PRAGMA foreign_keys = OFF; \
             INSERT INTO attempts (request_id, model, status, created_at) \
             VALUES ('missing-request', 'test', 'failed', '2026-01-01 00:00:00'); \
             PRAGMA foreign_keys = ON;",
        )
        .execute(&mut db)
        .await
        .unwrap();
        let before = std::fs::read(&path).unwrap();
        let source = open_source(&path).await.unwrap();
        let unused = Store::connect(&directory.path().join("unused.db"))
            .await
            .unwrap();
        let recheck = run_import(&source, &unused, |_, _, _| panic!("copy started"))
            .await
            .unwrap_err();
        assert_eq!(
            recheck,
            "SQLite foreign_key_check failed (first offending table: attempts)"
        );
        let error = migrate_database_cli(&path, &target, directory.path(), &keys)
            .await
            .unwrap_err();
        assert_eq!(error, "source database foreign-key check failed");
        assert_eq!(verify_source_key(&path, &keys).await.unwrap_err(), error);
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[tokio::test]
    async fn missing_attempt_fk_cannot_hide_an_orphan_from_preflight_or_import() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.db");
        let (mut db, keys) = marked_source_0052(&path).await;
        let target = crate::db_settings::DatabaseConfig {
            kind: DatabaseKind::Postgres,
            url: String::new(),
        };
        // Rebuild the empty 0052 table without just this relationship. Keep
        // the original columns, types and the separate FK to providers.
        let ddl: String =
            sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE name = 'attempts'")
                .fetch_one(&mut db)
                .await
                .unwrap();
        let rebuilt = ddl.replace(" REFERENCES requests(id) ON DELETE CASCADE", "");
        assert!(ddl != rebuilt);
        sqlx::query("DROP TABLE attempts")
            .execute(&mut db)
            .await
            .unwrap();
        sqlx::query(&rebuilt).execute(&mut db).await.unwrap();
        sqlx::raw_sql(
            "INSERT INTO requests (id, protocol, model, status, created_at) \
             VALUES ('present', 'test', 'test', 'failed', '2026-01-01 00:00:00'); \
             INSERT INTO attempts (request_id, model, status, created_at) \
             VALUES ('present', 'test', 'failed', '2026-01-01 00:00:00');",
        )
        .execute(&mut db)
        .await
        .unwrap();
        // A missing declaration alone does not invalidate matching data.
        let control = migrate_database_cli(&path, &target, directory.path(), &keys)
            .await
            .unwrap_err();
        assert_eq!(control, "database URL is empty or malformed");

        sqlx::query(
            "INSERT INTO attempts (request_id, model, status, created_at) \
             VALUES ('missing-request', 'test', 'failed', '2026-01-01 00:00:00')",
        )
        .execute(&mut db)
        .await
        .unwrap();
        assert!(
            sqlx::query("PRAGMA foreign_key_check")
                .fetch_optional(&mut db)
                .await
                .unwrap()
                .is_none()
        );
        let before = std::fs::read(&path).unwrap();
        let cli = migrate_database_cli(&path, &target, directory.path(), &keys)
            .await
            .unwrap_err();
        let shared = verify_source_key(&path, &keys).await;
        let source = open_source(&path).await.unwrap();
        let unused = Store::connect(&directory.path().join("unused.db"))
            .await
            .unwrap();
        let import = run_import(&source, &unused, |_, _, _| panic!("copy started"))
            .await
            .unwrap_err();
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let expected = "source database foreign-key check failed";
        assert_eq!(
            (cli.as_str(), shared, import.as_str()),
            (
                expected,
                Err(expected.to_string()),
                "SQLite foreign_key_check failed (first offending table: attempts)"
            )
        );
    }

    #[tokio::test]
    async fn a_different_parent_does_not_cover_a_nullable_reference() {
        let mut db = historical_source(43).await;
        sqlx::raw_sql(
            "ALTER TABLE mcp_audit DROP COLUMN client_key_id; \
             ALTER TABLE mcp_audit ADD COLUMN client_key_id INTEGER REFERENCES providers(id); \
             INSERT INTO providers (id, name, protocol, endpoint) VALUES (1, 'test', 'test', ''); \
             INSERT INTO mcp_audit (key_name, tool, ok, created_at) \
             VALUES ('test', 'test', 1, '2026-01-01 00:00:00');",
        )
        .execute(&mut db)
        .await
        .unwrap();
        verify_source_integrity(&mut db).await.unwrap(); // NULL is valid.
        sqlx::query("UPDATE mcp_audit SET client_key_id = 1")
            .execute(&mut db)
            .await
            .unwrap();
        assert_eq!(
            verify_source_integrity(&mut db).await.unwrap_err(),
            "SQLite foreign_key_check failed (first offending table: mcp_audit)"
        );
    }

    #[tokio::test]
    async fn cli_and_import_snapshot_reject_a_missing_required_column() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("source.db");
        let (mut db, keys) = marked_source_0052(&path).await;
        let before = std::fs::read(&path).unwrap();
        verify_source_key(&path, &keys).await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), before);

        // Schema drift after a successful preflight must also stop run_import
        // on its own snapshot, before it tries to read the PostgreSQL catalog.
        sqlx::query("ALTER TABLE mcp_audit DROP COLUMN client_key_id")
            .execute(&mut db)
            .await
            .unwrap();
        let source = open_source(&path).await.unwrap();
        let unused = Store::connect(&directory.path().join("unused.db"))
            .await
            .unwrap();
        let recheck = run_import(&source, &unused, |_, _, _| panic!("copy started"))
            .await
            .unwrap_err();
        // An empty URL fails locally if the CLI reaches target preflight.
        let target = crate::db_settings::DatabaseConfig {
            kind: DatabaseKind::Postgres,
            url: String::new(),
        };
        let error = migrate_database_cli(&path, &target, directory.path(), &keys)
            .await
            .unwrap_err();
        assert!(error.contains("mcp_audit.client_key_id"), "{error}");
        assert!(error.contains("upgrade a copy") && error.chars().count() <= 200);
        assert_eq!(recheck, error);
    }

    #[tokio::test]
    async fn empty_monitor_tables_still_require_compatible_declared_types() {
        let mut db = historical_source(44).await;
        for (column, declared) in [
            ("enabled", "BOOLEAN"),
            ("enabled", "TEXT"),
            ("interval_seconds", "TEXT"),
            ("interval_seconds", "arbitrary_source_type"),
        ] {
            let mut tx = db.begin().await.unwrap();
            sqlx::raw_sql(&format!(
                "ALTER TABLE provider_monitor DROP COLUMN {column}; \
                 ALTER TABLE provider_monitor ADD COLUMN {column} {declared}"
            ))
            .execute(&mut *tx)
            .await
            .unwrap();
            let error = check_source_tables(&mut tx).await.unwrap_err();
            assert!(error.contains("provider_monitor") && error.contains("upgrade a copy"));
            assert!(!error.contains("arbitrary_source_type") && error.chars().count() <= 200);
            tx.rollback().await.unwrap();
        }
    }

    #[tokio::test]
    async fn source_preflight_keeps_table_exemptions_and_compatible_affinities() {
        let mut db = historical_source(52).await;
        sqlx::raw_sql(
            "CREATE TABLE sepia_write_lock (id INTEGER); \
             ALTER TABLE provider_monitor DROP COLUMN enabled; \
             ALTER TABLE provider_monitor ADD COLUMN enabled BIGINT; \
             ALTER TABLE meta DROP COLUMN value; ALTER TABLE meta ADD COLUMN value VARCHAR(50)",
        )
        .execute(&mut db)
        .await
        .unwrap();
        check_source_tables(&mut db).await.unwrap();
        sqlx::query("CREATE TABLE arbitrary_source_table (id INTEGER)")
            .execute(&mut db)
            .await
            .unwrap();
        let error = check_source_tables(&mut db).await.unwrap_err();
        assert!(error.contains("upgrade a copy") && !error.contains("arbitrary_source_table"));
    }

    #[tokio::test]
    async fn missing_required_table_has_upgrade_guidance() {
        let mut db = historical_source(42).await;
        let error = verify_source_integrity(&mut db).await.unwrap_err();
        assert!(error.contains("realtime_sessions"), "{error}");
        assert!(error.contains("upgrade a copy"), "{error}");
    }

    #[tokio::test]
    async fn preserves_settings_after_0046_even_when_globals_are_absent() {
        verify_source_integrity(&mut historical_source(43).await)
            .await
            .unwrap(); // No provider_monitor table yet.
        for version in [46, 47, 51, 52] {
            let mut db = historical_source(version).await;
            add_monitors(&mut db).await; // Created after 0046 ran on an empty table.
            sqlx::query(
                "INSERT INTO workspace_settings VALUES ('provider_monitor_interval_seconds', '42')",
            )
            .execute(&mut db)
            .await
            .unwrap();
            verify_source_integrity(&mut db).await.unwrap();
            let values: Vec<String> = sqlx::query_scalar("SELECT value FROM workspace_settings")
                .fetch_all(&mut db)
                .await
                .unwrap();
            assert_eq!(values, ["42"]);
        }
    }

    #[tokio::test]
    async fn missing_or_invalid_0046_history_cannot_be_inferred_from_later_migrations() {
        let mut db = historical_source(47).await;
        add_monitors(&mut db).await;
        for statement in [
            "UPDATE _sqlx_migrations SET success = 0 WHERE version = 46",
            "UPDATE _sqlx_migrations SET success = 1, checksum = X'00' WHERE version = 46",
            "DELETE FROM _sqlx_migrations WHERE version = 46",
            "DROP TABLE _sqlx_migrations",
        ] {
            sqlx::query(statement).execute(&mut db).await.unwrap();
            let error = verify_source_integrity(&mut db).await.unwrap_err();
            assert!(error.contains("0046"), "{error}");
        }
        // With every key present INSERT OR IGNORE would change nothing.
        sqlx::query(
            "INSERT INTO workspace_settings VALUES ('provider_monitor_interval_seconds', '42'), \
             ('provider_monitor_timeout_seconds', '12'), ('provider_monitor_failure_threshold', '6')",
        )
        .execute(&mut db)
        .await
        .unwrap();
        assert!(verify_source_integrity(&mut db).await.is_err());
        sqlx::query(
            "INSERT INTO workspace_settings VALUES ('provider_monitor_recovery_threshold', '7')",
        )
        .execute(&mut db)
        .await
        .unwrap();
        verify_source_integrity(&mut db).await.unwrap();
    }

    #[tokio::test]
    async fn refuses_to_skip_0046_monitor_settings_conversion() {
        for version in [44, 45] {
            let mut db = historical_source(version).await;
            verify_source_integrity(&mut db).await.unwrap(); // No monitor to convert.
            add_monitors(&mut db).await;
            let error = verify_source_integrity(&mut db).await.unwrap_err();
            for detail in ["0046", "Back up SQLite", "upgrade a copy"] {
                assert!(error.contains(detail), "{error}");
            }
            assert!(error.chars().count() <= 200, "{error}");
            let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM workspace_settings")
                .fetch_one(&mut db)
                .await
                .unwrap();
            assert_eq!(count, 0, "preflight must not upgrade the source");
            // A normal upgrade takes the lowest provider id, not its sibling's 90s.
            crate::MIGRATIONS.run(&mut db).await.unwrap();
            let interval: String = sqlx::query_scalar(
                "SELECT value FROM workspace_settings WHERE key = 'provider_monitor_interval_seconds'",
            )
            .fetch_one(&mut db)
            .await
            .unwrap();
            assert_eq!(interval, "20");
            verify_source_integrity(&mut db).await.unwrap();
        }
    }
}

#[test]
fn migration_preflight_supports_non_nullable_legacy_defaults() {
    // The INSERT omits these columns to use PostgreSQL's defaults, not NULL.
    for (table, column) in [
        ("requests", "backfill_hold"),
        ("requests", "origin_site"),
        ("site_replication", "backfill_through"),
        ("site_replication", "backfill_count"),
    ] {
        check_legacy_omission(table, column).unwrap();
    }
}

#[test]
fn migration_preflight_accepts_only_known_legacy_omissions() {
    for (table, column) in [
        ("client_keys", "client_key_nonce"),
        ("client_keys", "client_key_ciphertext"),
        ("requests", "priced"),
        ("client_keys", "deleting_at"),
        ("providers", "deleting_at"),
        ("requests", "privacy"),
        ("requests", "reasoning_effort"),
    ] {
        check_legacy_omission(table, column).unwrap();
    }
    for (table, column) in [
        ("requests", "deleting_at"),
        ("providers", "backfill_hold"),
        ("requests", "id"),
        ("requests", "unknown_column"),
        ("mcp_audit", "client_key_id"),
    ] {
        let error = check_legacy_omission(table, column).unwrap_err();
        assert!(error.contains(table) && error.contains(column));
        assert!(error.contains("upgrade a copy"));
    }
}

#[tokio::test]
async fn migration_preflight_copy_omits_missing_columns_and_preserves_present_values() {
    use sqlx::Connection;

    crate::database::install_drivers();
    let mut source = SqliteConnection::connect("sqlite::memory:").await.unwrap();
    let pool = sqlx::any::AnyPoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    let target = crate::database::DatabasePool::new(pool, DatabaseKind::Sqlite);
    // Exercise the actual INSERT with a synthetic subset of PostgreSQL's
    // defaults on in-memory SQLite. A present column must not be discarded.
    sqlx::query("CREATE TABLE requests (id TEXT PRIMARY KEY, origin_site TEXT NOT NULL)")
        .execute(&mut source)
        .await
        .unwrap();
    sqlx::query("INSERT INTO requests VALUES ('legacy', 'replica')")
        .execute(&mut source)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE requests (id TEXT PRIMARY KEY, origin_site TEXT NOT NULL DEFAULT '', \
         backfill_hold INTEGER NOT NULL DEFAULT 0, privacy TEXT)",
    )
    .execute(&target)
    .await
    .unwrap();
    let columns = read_source_columns(&mut source, "requests").await.unwrap();
    let mut tx = target.begin().await.unwrap();
    let copied = copy_table(&mut source, "requests", &columns, &mut tx)
        .await
        .unwrap();
    assert_eq!(copied, 1);
    let row = sqlx::query("SELECT origin_site, backfill_hold, privacy FROM requests")
        .fetch_one(&mut tx)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>(0), "replica");
    assert_eq!(row.get::<i64, _>(1), 0);
    assert_eq!(row.get::<Option<String>, _>(2), None);
}

/// `format_type` appends modifiers (`character varying(255)`); compare the
/// base type only.
fn base_data_type(data_type: &str) -> &str {
    data_type.split('(').next().unwrap_or(data_type).trim()
}

fn quote_identifier(identifier: &str) -> String {
    let escaped = identifier.replace('"', "\"\"");
    format!("\"{escaped}\"")
}
