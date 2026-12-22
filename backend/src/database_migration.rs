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

/// Tables an older source database may predate. A destination always has them
/// after its own migrations, so a source without the table imports zero rows.
pub(crate) const OPTIONAL_TABLES: &[&str] = &[
    "admin_totp",
    "model_source_metadata",
    "provider_model_sync",
    "provider_monitor",
    "provider_monitor_checks",
    "model_fingerprint_runs",
];

/// Destination columns added after older source databases were created. They
/// are nullable, so an old source imports NULL for them instead of failing the
/// schema preflight.
const ADDED_NULLABLE_COLUMNS: &[(&str, &str)] = &[
    ("client_keys", "client_key_nonce"),
    ("client_keys", "client_key_ciphertext"),
    ("requests", "priced"),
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

/// Checks the original key before any target data is written.
pub async fn verify_source_key(path: &Path, keys: &crate::KeyStore) -> Result<(), String> {
    let source = open_source(path).await?;
    let result = async {
        let marker: (String, String) =
            sqlx::query_as("SELECT nonce, ciphertext FROM keystore_metadata WHERE id = 1")
                .fetch_one(&source)
                .await
                .map_err(|_| "source keystore marker unavailable")?;
        match keys.decrypt(&marker.0, &marker.1) {
            Ok(value) if &*value == "sepia-key-check-v1" => Ok(()),
            _ => Err("master key cannot decrypt source credentials".to_string()),
        }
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

    verify_source_integrity(&mut snapshot).await?;
    let schema = validate_schema(&mut snapshot, target).await?;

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
    if let Err(error) = reset_identity_sequences(&mut transaction).await {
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

async fn verify_source_integrity(source: &mut SqliteConnection) -> Result<(), String> {
    let check: Vec<String> = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_all(&mut *source)
        .await
        .map_err(|error| format!("cannot run SQLite integrity_check: {error}"))?;
    if check.len() != 1 || check[0] != "ok" {
        let detail = check.into_iter().take(5).collect::<Vec<_>>().join("; ");
        return Err(format!("SQLite integrity_check failed: {detail}"));
    }

    let violations: Option<String> =
        sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check LIMIT 1")
            .fetch_optional(&mut *source)
            .await
            .map_err(|error| format!("cannot run SQLite foreign_key_check: {error}"))?;
    if let Some(table) = violations {
        return Err(format!(
            "SQLite foreign_key_check failed (first offending table: {table})"
        ));
    }
    Ok(())
}

async fn validate_schema(
    source: &mut SqliteConnection,
    target: &Store,
) -> Result<BTreeMap<String, Vec<SourceColumn>>, String> {
    let mut issues = Vec::new();
    let expected: BTreeSet<&str> = IMPORT_TABLE_ORDER.iter().copied().collect();

    let source_tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&mut *source)
            .await
            .map_err(|error| format!("cannot list SQLite source tables: {error}"))?;

    let mut present = BTreeSet::new();
    for table in source_tables {
        if table.starts_with("sqlite_")
            || table == "_sqlx_migrations"
            || table == "sepia_write_lock"
        {
            continue;
        }
        if !expected.contains(table.as_str()) {
            issues.push(format!("source has unexpected table \"{table}\""));
            continue;
        }
        if !present.insert(table.clone()) {
            issues.push(format!("source lists table \"{table}\" more than once"));
        }
    }
    for table in IMPORT_TABLE_ORDER {
        if !present.contains(*table) && !is_optional_table(table) {
            issues.push(format!("source is missing table \"{table}\""));
        }
    }

    let target_columns = read_target_columns(target).await?;

    let mut schema = BTreeMap::new();
    for table in IMPORT_TABLE_ORDER {
        if !present.contains(*table) {
            continue;
        }
        let columns = read_source_columns(source, table).await?;
        if columns.is_empty() {
            issues.push(format!("source table \"{table}\" has no columns"));
            continue;
        }
        if let Some(column) = columns.iter().find(|column| {
            column.kind == ColumnKind::Boolean
                && !matches!(
                    classify_declared_type(&column.declared_type),
                    Ok(ColumnKind::Integer)
                )
        }) {
            issues.push(format!(
                "source column \"{table}.{}\" must be SQLite INTEGER for a PostgreSQL BOOLEAN",
                column.name
            ));
        }
        schema.insert(table.to_string(), columns);
    }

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
            if is_added_nullable_column(table, extra) {
                continue;
            }
            issues.push(format!(
                "destination table \"{table}\" has extra column \"{extra}\" with no source data"
            ));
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
        Ok(schema)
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
    schema: &BTreeMap<String, Vec<SourceColumn>>,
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
pub(crate) async fn reset_identity_sequences(
    transaction: &mut DatabaseTransaction<'_>,
) -> Result<(), String> {
    for table in IDENTITY_TABLES {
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
        .bind(*table)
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

fn is_added_nullable_column(table: &str, column: &str) -> bool {
    ADDED_NULLABLE_COLUMNS
        .iter()
        .any(|(known_table, known_column)| *known_table == table && *known_column == column)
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
