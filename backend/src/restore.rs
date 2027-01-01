//! Backup restore.
//!
//! Every archive carries a portable SQLite snapshot, whatever engine produced
//! it. Restoring replaces the application tables of the ACTIVE database from
//! that snapshot inside one transaction, so a restore is atomic on SQLite,
//! PostgreSQL and MySQL alike and works between any pair of them. The
//! destination keeps its own schema and bookkeeping tables (`_sqlx_migrations`,
//! `sepia_write_lock`); only application rows are replaced, and the keystore
//! marker is rewritten for the backup's master key in the same transaction.

use std::path::{Path, PathBuf};

use futures_util::TryStreamExt;
use sqlx::{
    Column, Connection, Row, SqliteConnection,
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqliteSynchronous},
};

use crate::{
    KeyStore,
    database::DatabaseKind,
    database_admin::TransitionRuntime,
    database_migration::ImportSummary,
    database_migration::{
        ColumnKind, IMPORT_TABLE_ORDER, SourceColumn, read_source_columns, reset_import_sequences,
    },
    db_settings,
    server::AppState,
    store::Store,
};

/// Tables a restore empties but never repopulates. Sessions are credentials
/// the backed-up machine issued; carrying them over would make cookies from
/// backup time valid again, so every restored gateway starts signed out.
const RESTORE_DROPPED_TABLES: &[&str] = &["sessions"];

/// Tables a restore neither clears nor repopulates: the site's own role and
/// its pairings describe THIS installation, not the backed-up one.
const RESTORE_KEPT_TABLES: &[&str] = &["site_replication", "replica_pairings"];

/// One source value in the representation of the SQLite column it lands in.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Int(i64),
    Text(String),
    Blob(Vec<u8>),
    Real(f64),
}

fn quote(kind: DatabaseKind, identifier: &str) -> String {
    match kind {
        DatabaseKind::MySql => format!("`{}`", identifier.replace('`', "``")),
        _ => format!("\"{}\"", identifier.replace('"', "\"\"")),
    }
}

/// `ORDER BY` on the integer primary key, so a copy is deterministic and
/// parent rows are inserted before the children that reference them.
fn order_clause(kind: DatabaseKind, columns: &[SourceColumn]) -> String {
    let mut keys: Vec<&SourceColumn> = columns
        .iter()
        .filter(|column| column.integer_primary_key > 0)
        .collect();
    keys.sort_by_key(|column| column.integer_primary_key);
    if keys.is_empty() {
        return String::new();
    }
    let list = keys
        .iter()
        .map(|column| quote(kind, &column.name))
        .collect::<Vec<_>>()
        .join(", ");
    format!(" ORDER BY {list}")
}

async fn open_snapshot(path: &Path) -> Result<SqliteConnection, String> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .read_only(true)
        .create_if_missing(false);
    SqliteConnection::connect_with(&options)
        .await
        .map_err(|_| "backup snapshot is not a readable SQLite database".to_string())
}

/// A text column as UTF-8. MySQL reports every TEXT column as a blob through
/// the Any driver; the schema keeps text in them, so there the bytes are read
/// and decoded.
fn text(row: &sqlx::any::AnyRow, index: usize) -> Result<Option<String>, sqlx::Error> {
    use sqlx_core::any::AnyTypeInfoKind;
    let kind = row
        .columns()
        .get(index)
        .map(|column| column.type_info().kind());
    if matches!(kind, Some(AnyTypeInfoKind::Blob)) {
        return row
            .try_get::<Option<Vec<u8>>, _>(index)?
            .map(|bytes| {
                String::from_utf8(bytes).map_err(|error| sqlx::Error::Decode(Box::new(error)))
            })
            .transpose();
    }
    row.try_get::<Option<String>, _>(index)
}

/// Reads one row of a server-engine table in the SQLite column's shape.
/// Booleans are BOOLEAN on PostgreSQL and SMALLINT on MySQL; both land as
/// 0/1 INTEGER.
fn read_value(
    row: &sqlx::any::AnyRow,
    index: usize,
    table: &str,
    column: &SourceColumn,
    kind: DatabaseKind,
) -> Result<Option<Value>, String> {
    let fail = |error: sqlx::Error| {
        format!(
            "cannot read column \"{table}.{}\" from the source database: {error}",
            column.name
        )
    };
    Ok(match column.kind {
        ColumnKind::Integer => row
            .try_get::<Option<i64>, _>(index)
            .map_err(fail)?
            .map(Value::Int),
        ColumnKind::Boolean if kind == DatabaseKind::Postgres => row
            .try_get::<Option<bool>, _>(index)
            .map_err(fail)?
            .map(|value| Value::Int(i64::from(value))),
        ColumnKind::Boolean => row
            .try_get::<Option<i64>, _>(index)
            .map_err(fail)?
            .map(|value| Value::Int(i64::from(value != 0))),
        ColumnKind::Text => text(row, index).map_err(fail)?.map(Value::Text),
        ColumnKind::Blob => row
            .try_get::<Option<Vec<u8>>, _>(index)
            .map_err(fail)?
            .map(Value::Blob),
        ColumnKind::Real => row
            .try_get::<Option<f64>, _>(index)
            .map_err(fail)?
            .map(Value::Real),
    })
}

/// Builds the portable SQLite snapshot of `source` at `destination`.
///
/// Server engines are read inside one REPEATABLE READ transaction, so every
/// table reflects the same instant while the gateway keeps serving. The
/// snapshot is a fresh database carrying the shipped SQLite schema; rows are
/// streamed one at a time, so large bodies are never held in memory.
/// `include_bodies == false` leaves the snapshot's `request_bodies` empty.
pub async fn snapshot_from_store(
    source: &Store,
    destination: &Path,
    include_bodies: bool,
) -> Result<(), String> {
    crate::backup::snapshot::export_store(source, destination, include_bodies).await
}

pub(crate) async fn fill_from_store(
    source: &Store,
    destination: &crate::backup::snapshot::OwnedSnapshot,
    include_bodies: bool,
) -> Result<(), String> {
    destination.check_empty()?;
    let options = SqliteConnectOptions::new()
        .filename(destination.path())
        .create_if_missing(false)
        .journal_mode(SqliteJournalMode::Off)
        .synchronous(SqliteSynchronous::Off);
    let target = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|_| "snapshot database could not be opened".to_string())?;
    let outcome = export_rows(source, &target, include_bodies, destination).await;
    target.close().await;
    outcome
}

async fn export_rows(
    source: &Store,
    target: &SqlitePool,
    include_bodies: bool,
    _destination: &crate::backup::snapshot::OwnedSnapshot,
) -> Result<(), String> {
    let kind = source.pool.kind();
    // Same entry point the gateway uses at startup, so the snapshot schema is
    // exactly the one a restore expects.
    crate::MIGRATIONS
        .run(target)
        .await
        .map_err(|_| "snapshot schema initialization failed".to_string())?;
    let mut layout = std::collections::BTreeMap::new();
    {
        let mut schema = target
            .acquire()
            .await
            .map_err(|_| "snapshot database could not be opened".to_string())?;
        for table in IMPORT_TABLE_ORDER {
            layout.insert(*table, read_source_columns(&mut schema, table).await?);
        }
    }
    let mut connection = source
        .pool
        .raw()
        .acquire()
        .await
        .map_err(|error| format!("cannot reach the source database: {error}"))?;
    if kind == DatabaseKind::MySql {
        // MySQL fixes a transaction's isolation before the transaction
        // starts; inside one, `SET TRANSACTION` is refused. Without SESSION
        // this sets the level of the next transaction on this connection
        // only, so the pooled connection keeps its READ COMMITTED default.
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .execute(&mut *connection)
            .await
            .map_err(|error| format!("cannot isolate the source snapshot: {error}"))?;
    }
    let mut snapshot = connection
        .begin()
        .await
        .map_err(|error| format!("cannot start the source read snapshot: {error}"))?;
    let outcome = async {
        #[cfg(test)]
        _destination.checkpoint("isolation")?;
        if kind == DatabaseKind::Postgres {
            // First statement of the transaction: every later read in it sees the
            // same committed state.
            sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
                .execute(&mut *snapshot)
                .await
                .map_err(|error| format!("cannot isolate the source snapshot: {error}"))?;
        }
        let mut write = target
            .acquire()
            .await
            .map_err(|_| "snapshot database could not be opened")?;
        sqlx::query("BEGIN")
            .execute(&mut *write)
            .await
            .map_err(|_| "snapshot write transaction failed")?;
        let copied = async {
            #[cfg(test)]
            _destination.checkpoint("export")?;
            for table in IMPORT_TABLE_ORDER {
                // An archive without request bodies never reads them (issue #28).
                if !include_bodies && *table == "request_bodies" {
                    continue;
                }
                let columns = &layout[table];
                // Each identifier is quoted for the database that reads it: the
                // source follows its own dialect, the snapshot is always SQLite.
                let source_columns = columns
                    .iter()
                    .map(|column| match (kind, column.kind) {
                        // MySQL's BOOLEAN is TINYINT, which the Any driver cannot
                        // read; integers and flags are read as plain integers.
                        (DatabaseKind::MySql, ColumnKind::Integer | ColumnKind::Boolean) => {
                            format!("CAST({} AS SIGNED)", quote(kind, &column.name))
                        }
                        _ => quote(kind, &column.name),
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let snapshot_columns = columns
                    .iter()
                    .map(|column| quote(DatabaseKind::Sqlite, &column.name))
                    .collect::<Vec<_>>()
                    .join(", ");
                let select_sql = format!(
                    "SELECT {source_columns} FROM {}{}",
                    quote(kind, table),
                    order_clause(kind, columns)
                );
                let insert_sql = format!(
                    "INSERT INTO {} ({snapshot_columns}) VALUES ({})",
                    quote(DatabaseKind::Sqlite, table),
                    vec!["?"; columns.len()].join(", ")
                );
                let mut rows = sqlx::query(&select_sql).fetch(&mut *snapshot);
                while let Some(row) = rows
                    .try_next()
                    .await
                    .map_err(|error| format!("cannot read table \"{table}\": {error}"))?
                {
                    let mut query = sqlx::query(&insert_sql);
                    for (index, column) in columns.iter().enumerate() {
                        query = match read_value(&row, index, table, column, kind)? {
                            Some(Value::Int(value)) => query.bind(value),
                            Some(Value::Text(value)) => query.bind(value),
                            Some(Value::Blob(value)) => query.bind(value),
                            Some(Value::Real(value)) => query.bind(value),
                            None => query.bind(Option::<i64>::None),
                        };
                    }
                    query.execute(&mut *write).await.map_err(|error| {
                        format!("cannot write snapshot row for table \"{table}\": {error}")
                    })?;
                }
            }
            #[cfg(test)]
            _destination.checkpoint("target commit")?;
            sqlx::query("COMMIT")
                .execute(&mut *write)
                .await
                .map_err(|_| "snapshot commit failed".to_string())
                .map(|_| ())
        }
        .await;
        if copied.is_err() {
            let _ = sqlx::query("ROLLBACK").execute(&mut *write).await;
        }
        copied
    }
    .await;
    let ended = snapshot.rollback().await;
    if ended.is_err() {
        connection.close_on_drop();
        return Err("cannot finish the source read snapshot".into());
    }
    outcome
}

/// Verifies that a decrypted snapshot can replace the rows of `target`.
/// Read-only: the destination is probed, never written.
pub async fn validate_restore_target(snapshot_path: &Path, target: &Store) -> Result<(), String> {
    let kind = target.pool.kind();
    let mut source = open_snapshot(snapshot_path).await?;
    let integrity: String = sqlx::query_scalar("PRAGMA integrity_check")
        .fetch_one(&mut source)
        .await
        .map_err(|_| "backup snapshot integrity check failed".to_string())?;
    if integrity != "ok" {
        return Err("backup snapshot failed its integrity check".into());
    }
    let administrators: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM admins")
        .fetch_one(&mut source)
        .await
        .map_err(|_| "backup snapshot has no administrator table".to_string())?;
    if administrators == 0 {
        return Err(
            "the backup was taken before this gateway had an administrator; it cannot be restored"
                .into(),
        );
    }
    let mut present = std::collections::BTreeSet::new();
    let tables: Vec<String> =
        sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .fetch_all(&mut source)
            .await
            .map_err(|_| "cannot list the backup snapshot's tables".to_string())?;
    for table in tables {
        present.insert(table);
    }
    for table in IMPORT_TABLE_ORDER {
        if !present.contains(*table) {
            // A snapshot taken by an older gateway predates a table the
            // destination has; it restores with that table empty.
            continue;
        }
        let columns = read_source_columns(&mut source, table).await?;
        let column_list = columns
            .iter()
            .map(|column| quote(kind, &column.name))
            .collect::<Vec<_>>()
            .join(", ");
        let probe = format!("SELECT {column_list} FROM {} LIMIT 0", quote(kind, table));
        sqlx::query(&probe)
            .execute(target.pool.raw())
            .await
            .map_err(|_| {
                format!(
                    "this gateway's database schema does not match the backup table \"{table}\"; update the gateway to the backup's version or newer"
                )
            })?;
    }
    Ok(())
}

/// Checks the snapshot and master key independently of the archive settings.
pub async fn restore_blockers(
    state: &AppState,
    snapshot: &Path,
    backup_master_key: [u8; 32],
) -> Option<String> {
    if let Err(message) = validate_restore_target(snapshot, &state.store).await {
        return Some(message);
    }
    match KeyStore::source(&state.data_directory) {
        Ok(crate::crypto::KeySource::Environment)
            if backup_master_key != state.keys.backup_master_key() =>
        {
            Some(
                "this gateway's master key is fixed by SEPIA_MASTER_KEY and differs from the backup's; \
                 start the gateway with the backup's key or without the variable"
                    .into(),
            )
        }
        Ok(_) => None,
        Err(message) => Some(message),
    }
}

async fn copy_table(
    source: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    target: &mut crate::database::DatabaseTransaction<'_>,
    table: &str,
    columns: &[SourceColumn],
    kind: DatabaseKind,
) -> Result<u64, String> {
    let column_list = columns
        .iter()
        .map(|column| quote(kind, &column.name))
        .collect::<Vec<_>>()
        .join(", ");
    let select_sql = format!(
        "SELECT {} FROM \"{}\"{}",
        columns
            .iter()
            .map(|column| quote(DatabaseKind::Sqlite, &column.name))
            .collect::<Vec<_>>()
            .join(", "),
        table,
        order_clause(DatabaseKind::Sqlite, columns)
    );
    let insert_sql = format!(
        "INSERT INTO {} ({column_list}) VALUES ({})",
        quote(kind, table),
        vec!["?"; columns.len()].join(", ")
    );
    let mut rows = sqlx::query(&select_sql).fetch(&mut **source);
    let mut copied = 0u64;
    while let Some(row) = rows
        .try_next()
        .await
        .map_err(|error| format!("cannot read backup table \"{table}\": {error}"))?
    {
        let mut query = sqlx::query(&insert_sql);
        for (index, column) in columns.iter().enumerate() {
            let fail = |error: sqlx::Error| {
                format!(
                    "cannot read backup column \"{table}.{}\": {error}",
                    column.name
                )
            };
            query = match column.kind {
                ColumnKind::Integer => {
                    query.bind(row.try_get::<Option<i64>, _>(index).map_err(fail)?)
                }
                ColumnKind::Boolean if kind == DatabaseKind::Postgres => query.bind(
                    row.try_get::<Option<i64>, _>(index)
                        .map_err(fail)?
                        .map(|value| value != 0),
                ),
                ColumnKind::Boolean => {
                    query.bind(row.try_get::<Option<i64>, _>(index).map_err(fail)?)
                }
                ColumnKind::Text => {
                    query.bind(row.try_get::<Option<String>, _>(index).map_err(fail)?)
                }
                ColumnKind::Blob => {
                    query.bind(row.try_get::<Option<Vec<u8>>, _>(index).map_err(fail)?)
                }
                ColumnKind::Real => query.bind(row.try_get::<Option<f64>, _>(index).map_err(fail)?),
            };
        }
        query.execute(&mut *target).await.map_err(|error| {
            format!(
                "cannot restore row {} into \"{table}\": {error}",
                copied + 1
            )
        })?;
        copied += 1;
    }
    Ok(copied)
}

/// Replaces every application table of `target` with the snapshot's rows.
///
/// The whole replacement — deleting the old rows, inserting the backup's,
/// rewriting the keystore marker for `marker_key` and restarting PostgreSQL
/// identity sequences — is one transaction on the destination. Any error
/// rolls it back and leaves the previous data untouched.
pub async fn replace_from_snapshot(
    snapshot_path: &Path,
    target: &Store,
    marker_key: &KeyStore,
    on_table: &mut (dyn FnMut(&str, usize, usize) + Send),
) -> Result<ImportSummary, String> {
    let kind = target.pool.kind();
    let mut source = open_snapshot(snapshot_path).await?;
    let read = source
        .begin()
        .await
        .map_err(|_| "cannot start the backup read transaction".to_string())?;
    let mut read = read;
    let mut schema = std::collections::BTreeMap::new();
    for table in IMPORT_TABLE_ORDER {
        let exists: Option<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table' AND name = ?")
                .bind(table)
                .fetch_optional(&mut *read)
                .await
                .map_err(|_| "cannot read the backup schema".to_string())?;
        if exists.is_some() {
            schema.insert(*table, read_source_columns(&mut read, table).await?);
        }
    }

    let transaction = target
        .pool
        .begin()
        .await
        .map_err(|error| format!("cannot start the restore transaction: {error}"))?;
    let mut transaction = transaction;
    let result = async {
        // Children before parents so foreign keys never see dangling rows.
        for table in IMPORT_TABLE_ORDER.iter().rev() {
            if RESTORE_KEPT_TABLES.contains(table) {
                continue;
            }
            sqlx::query(&format!("DELETE FROM {}", quote(kind, table)))
                .execute(&mut transaction)
                .await
                .map_err(|error| format!("cannot clear table \"{table}\": {error}"))?;
        }
        let mut tables = Vec::with_capacity(IMPORT_TABLE_ORDER.len());
        let mut total_rows = 0u64;
        for (index, table) in IMPORT_TABLE_ORDER.iter().enumerate() {
            let rows = match (schema.get(*table), RESTORE_DROPPED_TABLES.contains(table)) {
                (Some(columns), false) if !RESTORE_KEPT_TABLES.contains(table) => {
                    copy_table(&mut read, &mut transaction, table, columns, kind).await?
                }
                _ => 0,
            };
            total_rows += rows;
            tables.push(crate::database_migration::TableImport {
                table: (*table).to_string(),
                rows,
            });
            on_table(table, index + 1, IMPORT_TABLE_ORDER.len());
        }
        let (nonce, ciphertext) = marker_key
            .encrypt("sepia-key-check-v1")
            .map_err(|_| "cannot write the backup's key marker".to_string())?;
        let upsert = match kind {
            DatabaseKind::MySql => "INSERT INTO keystore_metadata (id, nonce, ciphertext) VALUES (1, ?, ?) ON DUPLICATE KEY UPDATE nonce = VALUES(nonce), ciphertext = VALUES(ciphertext)",
            _ => "INSERT INTO keystore_metadata (id, nonce, ciphertext) VALUES (1, ?, ?) ON CONFLICT (id) DO UPDATE SET nonce = excluded.nonce, ciphertext = excluded.ciphertext",
        };
        sqlx::query(upsert)
            .bind(nonce)
            .bind(ciphertext)
            .execute(&mut transaction)
            .await
            .map_err(|error| format!("cannot write the keystore marker: {error}"))?;
        // The usage rollup was built from the rows the restore replaced; the
        // next reads rebuild it from the restored requests.
        crate::rollup::clear_usage_rollup(&mut transaction).await?;
        crate::traffic_rollup::clear_traffic_rollup(&mut transaction).await?;
        if kind == DatabaseKind::Postgres {
            reset_import_sequences(&mut transaction).await?;
        }
        Ok(ImportSummary { tables, total_rows })
    }
    .await;
    let summary = match result {
        Ok(summary) => {
            transaction
                .commit()
                .await
                .map_err(|error| format!("cannot commit the restore: {error}"))?;
            summary
        }
        Err(message) => {
            let _ = transaction.rollback().await;
            let _ = read.rollback().await;
            return Err(message);
        }
    };
    let _ = read.rollback().await;
    Ok(summary)
}

// ---------------------------------------------------------------------------
// Restore record and the drained restore run
// ---------------------------------------------------------------------------

fn restore_path(directory: &Path) -> PathBuf {
    directory.join("restore-transition.json")
}

/// Progress of a restore. The record survives the restart that finishes it.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RestoreState {
    pub id: String,
    /// `decrypting`, `checking`, `draining`, `importing`, `starting`,
    /// `complete` or `failed`.
    pub phase: String,
    pub message: String,
    pub backup_id: String,
    pub started_at: i64,
    pub updated_at: i64,
    pub tables_done: usize,
    pub tables_total: usize,
}

pub fn read_restore_state(directory: &Path) -> Result<Option<RestoreState>, String> {
    let bytes = match std::fs::read(restore_path(directory)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("restore record is unreadable".into()),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| "restore record is invalid".into())
}

fn write_restore_state(directory: &Path, state: &RestoreState) -> Result<(), String> {
    db_settings::write_private_file(
        &restore_path(directory),
        &serde_json::to_vec(state).map_err(|_| "restore record encoding failed")?,
    )
}

/// Writes the `decrypting` record a restore starts from and returns it: the
/// console follows the restore through it from the decrypt on.
pub fn begin_restore(directory: &Path, backup_id: &str) -> Result<RestoreState, String> {
    let now = chrono::Utc::now().timestamp();
    let state = RestoreState {
        id: hex::encode(rand::random::<[u8; 16]>()),
        phase: "decrypting".into(),
        message: "decrypting the backup archive".into(),
        backup_id: backup_id.into(),
        started_at: now,
        updated_at: now,
        tables_done: 0,
        tables_total: 0,
    };
    write_restore_state(directory, &state)?;
    Ok(state)
}
fn set_phase(directory: &Path, state: &mut RestoreState, phase: &str, message: &str) {
    state.phase = phase.into();
    state.message = message.into();
    state.updated_at = chrono::Utc::now().timestamp();
    let _ = write_restore_state(directory, state);
}

/// Marks the restore that restarted this gateway as finished.
pub fn finish_restore(directory: &Path) -> Result<(), String> {
    if let Some(mut state) = read_restore_state(directory)?
        && state.phase == "starting"
    {
        set_phase(
            directory,
            &mut state,
            "complete",
            "the backup is now serving",
        );
    }
    Ok(())
}

/// Removes the decrypted snapshot of a restore when its owner returns,
/// whichever way.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Shared by preflight and the restore itself, before draining any requests.
pub(crate) async fn check_archive_for_restore(
    state: &AppState,
    snapshot: &Path,
    metadata: &crate::backup::ArchiveMetadata,
) -> Result<(), String> {
    if let Some(message) = restore_blockers(state, snapshot, metadata.master_key()).await {
        return Err(message);
    }
    crate::backup::check_retained_settings(state, metadata.master_key(), metadata.settings.as_ref())
}

/// Restores the archive at `archive` and returns the record it leaves: the
/// archive is decrypted, checked that this gateway can adopt it, then run
/// against a frozen gateway ([`run_restore`]). The caller has written the
/// record and holds the operation, which ends up with the restore or is
/// dropped with its failure. Every failure, the decrypt's and the checks'
/// included, ends in the record as `failed`, so the console following the
/// record sees the reason; no decrypted snapshot is left behind either way.
pub async fn restore_archive<R: TransitionRuntime>(
    state: AppState,
    runtime: R,
    mut record: RestoreState,
    archive: PathBuf,
    snapshot_path: PathBuf,
    recovery_password: &str,
    operation: R::Operation,
) -> RestoreState {
    let directory = state.data_directory.clone();
    let _snapshot_cleanup = RemoveOnDrop(snapshot_path.clone());
    let metadata =
        match crate::backup::decrypt_on_worker(&archive, &snapshot_path, recovery_password, None)
            .await
        {
            Ok(metadata) => metadata,
            Err(message) => {
                set_phase(&directory, &mut record, "failed", &message);
                return record;
            }
        };
    set_phase(
        &directory,
        &mut record,
        "checking",
        "checking that this gateway can restore the backup",
    );
    if let Err(message) = check_archive_for_restore(&state, &snapshot_path, &metadata).await {
        set_phase(&directory, &mut record, "failed", &message);
        return record;
    }
    set_phase(
        &directory,
        &mut record,
        "draining",
        "waiting for in-flight requests to finish",
    );
    run_restore(
        state,
        runtime,
        record,
        snapshot_path,
        metadata.master_key(),
        metadata.settings,
        operation,
    )
    .await
}

/// Runs a restore against a frozen gateway.
///
/// The caller has already validated the archive and written the `draining`
/// record. Admission freezes for the whole import; on any failure before the
/// commit the freeze lifts with the previous data intact, and on success the
/// gateway restarts so every in-memory cache is rebuilt from the backup.
pub async fn run_restore<R: TransitionRuntime>(
    state: AppState,
    runtime: R,
    mut record: RestoreState,
    snapshot_path: PathBuf,
    master_key: [u8; 32],
    settings: Option<crate::backup::ArchiveSettings>,
    _operation: R::Operation,
) -> RestoreState {
    let directory = state.data_directory.clone();
    let _snapshot_cleanup = RemoveOnDrop(snapshot_path.clone());
    let freeze = match runtime
        .enter(&state, std::time::Duration::from_secs(60))
        .await
    {
        Ok(freeze) => freeze,
        Err(_) => {
            set_phase(
                &directory,
                &mut record,
                "failed",
                "restore cancelled: in-flight requests did not finish in time",
            );
            return record;
        }
    };
    // An already admitted settings edit may have finished during the drain.
    // Recheck before staging a key or changing the database.
    if let Err(message) =
        crate::backup::check_retained_settings(&state, master_key, settings.as_ref())
    {
        set_phase(&directory, &mut record, "failed", &message);
        return record;
    }
    let marker_key = KeyStore::from_backup_master(master_key);
    let key_changes = master_key != state.keys.backup_master_key();
    // Stage the backup's key before the database commit: whichever step is
    // interrupted, startup reads the database marker to decide which key is
    // the right one. A failure here leaves the database untouched, so the
    // freeze lifts with its guard and the gateway keeps serving the previous
    // data.
    if key_changes && let Err(message) = crate::backup::stage_master_key(&directory, master_key) {
        set_phase(&directory, &mut record, "failed", &message);
        return record;
    }
    set_phase(
        &directory,
        &mut record,
        "importing",
        "copying the backup into the database",
    );
    let outcome = replace_from_snapshot(
        &snapshot_path,
        &state.store,
        &marker_key,
        &mut |_, done, total| {
            if record.tables_done != done {
                record.tables_done = done;
                record.tables_total = total;
                set_phase(
                    &directory,
                    &mut record,
                    "importing",
                    "copying the backup into the database",
                );
            }
        },
    )
    .await;
    let summary = match outcome {
        Ok(summary) => summary,
        Err(message) => {
            // The database is untouched, so the staged key must not be used.
            let _ = crate::backup::clear_staged_master_key(&directory);
            set_phase(&directory, &mut record, "failed", &message);
            return record;
        }
    };
    let key_note = if key_changes {
        match KeyStore::source(&directory).and_then(|source| KeyStore::install(&source, master_key))
        {
            Ok(()) => {
                let _ = crate::backup::clear_staged_master_key(&directory);
                String::new()
            }
            // The database already holds the backup; the staged key is
            // installed by the next start instead.
            Err(message) => {
                format!(" The backup's master key will be installed at startup: {message}")
            }
        }
    } else {
        let _ = crate::backup::clear_staged_master_key(&directory);
        String::new()
    };
    // Only settings carried by the archive replace the gateway's own files.
    let settings_note = match settings.as_ref() {
        Some(settings) => match crate::backup::apply_restore_settings(&directory, settings) {
            Ok(()) => String::new(),
            Err(message) => format!(" Backup settings could not be restored: {message}."),
        },
        None => String::new(),
    };
    record.tables_done = record.tables_total;
    set_phase(
        &directory,
        &mut record,
        "starting",
        &format!(
            "restored {} rows across {} tables; restarting the gateway{key_note}{settings_note}",
            summary.total_rows,
            summary.tables.len()
        ),
    );
    runtime.keep_closed(freeze);
    // The restart replaces or exits the process without unwinding this task,
    // so the decrypted snapshot is removed here rather than on drop.
    let _ = std::fs::remove_file(&snapshot_path);
    if let Err(message) = runtime.restart(&state).await {
        set_phase(
            &directory,
            &mut record,
            "failed",
            &format!(
                "the backup is restored but the gateway could not restart ({message}); restart it to finish"
            ),
        );
    }
    record
}
