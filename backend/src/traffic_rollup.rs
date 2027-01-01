//! Hourly traffic rollup behind the windowed traffic reads (`traffic.rs`).
//!
//! Mirrors `rollup.rs` for the four byte measures: closed hours are aggregated
//! once into `traffic_hourly` (dimensions `total`/`key`/`provider`, derived from
//! request/attempt rows), the partial edge hours of a window are read raw with
//! the same definition, and hours that still held in-flight requests when
//! rolled are recomputed once they settle (`traffic_hourly_dirty`). The
//! `system` dimension is NOT walked here — it is flushed from the process
//! meter (`Store::flush_system_traffic`) and read straight from the table.
//!
//! Watermarks live in `usage_rollup_meta` under `traffic_*` keys so the shared
//! clear/prune paths can reset them alongside the usage rollup.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use sqlx::Row;

use crate::Store;
use crate::database::{DatabaseKind, DatabaseTransaction};
use crate::rollup::{Bucket, floor_hour, hour_key, hour_of};
use crate::settings::{CUTOFF_FORMAT, bucket_key, int_sum};
use crate::traffic::{KEY, PROVIDER, SYSTEM, TOTAL, TrafficRow};

const ROLLED_THROUGH: &str = "traffic_rolled_through";
const HISTORY_THROUGH: &str = "traffic_history_through";
const STATS_PRUNED_THROUGH: &str = "traffic_stats_pruned_through";

const WALK: [&str; 3] = [TOTAL, KEY, PROVIDER];
/// Column order shared by the INSERT and the reads; maps to `Direction` order
/// (FromClient, ToClient, FromUpstream, ToUpstream).
const COLUMNS: [&str; 4] = [
    "bytes_from_client",
    "bytes_to_client",
    "bytes_from_upstream",
    "bytes_to_upstream",
];

const STEP_PAUSE: std::time::Duration = std::time::Duration::from_millis(300);
const FORWARD_STEP: Duration = Duration::hours(6);
const START_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
const READ_ROLL_HOURS: Duration = Duration::hours(3);
const MAINTAIN_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

fn ceil_hour(time: DateTime<Utc>) -> DateTime<Utc> {
    let floor = floor_hour(time);
    if floor < time {
        floor + Duration::hours(1)
    } else {
        floor
    }
}
fn bound(time: DateTime<Utc>) -> String {
    time.format(CUTOFF_FORMAT).to_string()
}
fn bound_upper(time: DateTime<Utc>) -> String {
    let rounded = if time.timestamp_subsec_nanos() > 0 {
        time + Duration::seconds(1)
    } else {
        time
    };
    bound(rounded)
}
fn parse_bound(value: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(value)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|_| format!("corrupt traffic rollup bound {value}"))
}
fn hour_of_key(key: &str) -> Result<DateTime<Utc>, String> {
    hour_of(key).ok_or_else(|| format!("corrupt traffic rollup hour {key}"))
}
fn hour_expr(kind: DatabaseKind, column: &str) -> String {
    bucket_key(kind, column, 3600)
}
fn cast_text(kind: DatabaseKind, expression: &str) -> String {
    match kind {
        DatabaseKind::MySql => format!("CAST({expression} AS CHAR)"),
        _ => format!("CAST({expression} AS TEXT)"),
    }
}
fn zero(kind: DatabaseKind) -> &'static str {
    match kind {
        DatabaseKind::Sqlite => "0",
        DatabaseKind::Postgres => "CAST(0 AS BIGINT)",
        DatabaseKind::MySql => "CAST(0 AS SIGNED)",
    }
}

fn dim_group(kind: DatabaseKind, dim: &str) -> String {
    match dim {
        TOTAL => "''".to_string(),
        KEY => format!("COALESCE({}, '')", cast_text(kind, "r.client_key_id")),
        PROVIDER => format!("COALESCE({}, '')", cast_text(kind, "a.provider_id")),
        other => unreachable!("unknown traffic dimension {other}"),
    }
}

/// The four byte sums. `provider` aggregates attempt rows (upstream bytes);
/// `total`/`key` aggregate request rows (client bytes) plus a per-request sum
/// of ALL attempt bytes (upstream bytes, failed legs included). No status
/// filter: bytes that moved are counted regardless of the request outcome.
fn measures(kind: DatabaseKind, dim: &str) -> String {
    let sum = |expression: &str| int_sum(kind, expression);
    if dim == PROVIDER {
        format!(
            "{} AS bytes_from_client, {} AS bytes_to_client, {} AS bytes_from_upstream, {} AS bytes_to_upstream",
            zero(kind),
            zero(kind),
            sum("a.bytes_from_upstream"),
            sum("a.bytes_to_upstream"),
        )
    } else {
        let from_up = "(SELECT COALESCE(SUM(a.bytes_from_upstream), 0) FROM attempts a WHERE a.request_id = r.id)";
        let to_up = "(SELECT COALESCE(SUM(a.bytes_to_upstream), 0) FROM attempts a WHERE a.request_id = r.id)";
        format!(
            "{} AS bytes_from_client, {} AS bytes_to_client, {} AS bytes_from_upstream, {} AS bytes_to_upstream",
            sum("r.bytes_from_client"),
            sum("r.bytes_to_client"),
            sum(from_up),
            sum(to_up),
        )
    }
}

fn select_body(kind: DatabaseKind, dim: &str, bucket: Option<i64>, hour: bool) -> String {
    let group = dim_group(kind, dim);
    let source = if dim == PROVIDER {
        "FROM attempts a JOIN requests r ON r.id = a.request_id"
    } else {
        "FROM requests r"
    };
    let mut select = Vec::new();
    let mut group_by = Vec::new();
    let mut group_aliases = Vec::new();
    if hour {
        let hour_key = hour_expr(kind, "r.created_at");
        select.push(format!("{hour_key} AS hour"));
        group_by.push(hour_key);
        group_aliases.push("hour".to_string());
    }
    select.push(format!("{group} AS group_value"));
    if dim != TOTAL {
        group_by.push(group);
        group_aliases.push("group_value".to_string());
    }
    if let Some(seconds) = bucket {
        let time = bucket_key(kind, "r.created_at", seconds);
        select.push(format!("{time} AS time"));
        group_by.push(time);
        group_aliases.push("time".to_string());
    }
    let group_by = if kind == DatabaseKind::MySql {
        group_aliases
    } else {
        group_by
    };
    select.push(measures(kind, dim));
    let group_by = if group_by.is_empty() {
        String::new()
    } else {
        format!(" GROUP BY {}", group_by.join(", "))
    };
    format!(
        "SELECT {} {source} WHERE r.created_at >= ? AND r.created_at < ?{group_by}",
        select.join(", "),
    )
}

fn insert_sql(kind: DatabaseKind, dim: &str) -> String {
    let columns = COLUMNS.join(", ");
    let body = select_body(kind, dim, None, true);
    format!(
        "INSERT INTO traffic_hourly (hour, dimension, group_value, {columns}) SELECT hour, ?, group_value, {columns} FROM ({body}) AS traffic_source"
    )
}

async fn rollup_range(
    transaction: &mut DatabaseTransaction<'_>,
    kind: DatabaseKind,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<(), String> {
    let from_key = hour_key(from);
    let to_key = hour_key(to);
    let from = bound(from);
    let to = bound(to);
    for dim in WALK {
        sqlx::query("DELETE FROM traffic_hourly WHERE dimension = ? AND hour >= ? AND hour < ?")
            .bind(dim)
            .bind(&from_key)
            .bind(&to_key)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
        sqlx::query(&insert_sql(kind, dim))
            .bind(dim)
            .bind(&from)
            .bind(&to)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
    }
    let open: Vec<String> = sqlx::query(&format!(
        "SELECT DISTINCT {} AS hour FROM requests r WHERE r.status IN ('pending', 'routing') AND r.created_at >= ? AND r.created_at < ? ORDER BY hour",
        hour_expr(kind, "r.created_at")
    ))
    .bind(&from)
    .bind(&to)
    .fetch_all(&mut *transaction)
    .await
    .map_err(|error| error.to_string())?
    .into_iter()
    .map(|row| row.get::<String, _>("hour"))
    .collect();
    sqlx::query("DELETE FROM traffic_hourly_dirty WHERE hour >= ? AND hour < ?")
        .bind(&from_key)
        .bind(&to_key)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
    remember_dirty(transaction, kind, open).await
}

pub(crate) async fn remember_dirty(
    transaction: &mut DatabaseTransaction<'_>,
    kind: DatabaseKind,
    hours: impl IntoIterator<Item = String>,
) -> Result<(), String> {
    let remember = match kind {
        DatabaseKind::MySql => "INSERT IGNORE INTO traffic_hourly_dirty (hour) VALUES (?)",
        _ => "INSERT INTO traffic_hourly_dirty (hour) VALUES (?) ON CONFLICT (hour) DO NOTHING",
    };
    for key in hours {
        sqlx::query(remember)
            .bind(&key)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn in_flight(
    transaction: &mut DatabaseTransaction<'_>,
    from: &str,
    to: &str,
) -> Result<bool, String> {
    sqlx::query(
        "SELECT 1 FROM requests WHERE status IN ('pending', 'routing') AND created_at >= ? AND created_at < ? LIMIT 1",
    )
    .bind(from)
    .bind(to)
    .fetch_optional(&mut *transaction)
    .await
    .map(|row| row.is_some())
    .map_err(|error| error.to_string())
}

async fn set_meta(
    transaction: &mut DatabaseTransaction<'_>,
    kind: DatabaseKind,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let upsert = match kind {
        DatabaseKind::MySql => {
            "INSERT INTO usage_rollup_meta (key, value) VALUES (?, ?) ON DUPLICATE KEY UPDATE value = VALUES(value)"
        }
        _ => {
            "INSERT INTO usage_rollup_meta (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value"
        }
    };
    sqlx::query(upsert)
        .bind(key)
        .bind(value)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn read_row(
    row: &sqlx::any::AnyRow,
    dimension: &'static str,
    group: String,
    time: Option<String>,
) -> Result<TrafficRow, String> {
    let mut bytes = [0u64; 4];
    for (index, column) in COLUMNS.iter().enumerate() {
        bytes[index] = row
            .try_get::<i64, _>(*column)
            .map_err(|error| format!("traffic rollup row: {error}"))?
            .max(0) as u64;
    }
    Ok(TrafficRow {
        dimension,
        group,
        time,
        bytes,
    })
}

impl Store {
    async fn traffic_meta(&self, key: &str) -> Result<Option<String>, String> {
        self.rollup_meta(key).await
    }
    async fn set_traffic_meta(&self, key: &str, value: &str) -> Result<(), String> {
        let kind = self.pool.kind();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        set_meta(&mut transaction, kind, key, value).await?;
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }

    async fn traffic_rollup_hours(
        &self,
        kind: DatabaseKind,
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<(), String> {
        let mut cursor = from;
        while cursor < to {
            let piece = (cursor + Duration::hours(1)).min(to);
            let mut transaction = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|error| error.to_string())?;
            rollup_range(&mut transaction, kind, cursor, piece).await?;
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
            cursor = piece;
        }
        Ok(())
    }

    async fn ensure_traffic_rolled(
        &self,
        first: DateTime<Utc>,
        last: DateTime<Utc>,
    ) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
        let now = floor_hour(Utc::now());
        let last = last.min(now);
        if first >= last {
            return Ok((first, first));
        }
        let Ok(_serial) = tokio::time::timeout(LOCK_WAIT, self.rollup_lock.lock()).await else {
            return Ok((first, first));
        };
        let kind = self.pool.kind();
        let current = hour_key(now);
        let history_stored = self.traffic_meta(HISTORY_THROUGH).await?;
        let rolled_at = hour_of_key(
            &self
                .traffic_meta(ROLLED_THROUGH)
                .await?
                .or_else(|| history_stored.clone())
                .unwrap_or_else(|| current.clone()),
        )?;
        if rolled_at < last {
            let end = last.min(rolled_at + READ_ROLL_HOURS);
            self.traffic_rollup_hours(kind, rolled_at, end).await?;
            self.set_traffic_meta(ROLLED_THROUGH, &hour_key(end))
                .await?;
        }
        let after = hour_of_key(
            &self
                .traffic_meta(ROLLED_THROUGH)
                .await?
                .or_else(|| history_stored.clone())
                .unwrap_or_else(|| hour_key(rolled_at)),
        )?;
        let history = hour_of_key(&history_stored.unwrap_or_else(|| hour_key(after)))?;
        let start = first.max(history);
        let end = last.min(after);
        if start >= end {
            return Ok((first, first));
        }
        let coverage_from = hour_key(start);
        let coverage_to = hour_key(end);
        let dirty: Vec<String> = sqlx::query(
            "SELECT hour FROM traffic_hourly_dirty WHERE hour >= ? AND hour < ? ORDER BY hour LIMIT 64",
        )
        .bind(&coverage_from)
        .bind(&coverage_to)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|row| row.get::<String, _>("hour"))
        .collect();
        if dirty.is_empty() {
            return Ok((start, end));
        }
        for key in dirty {
            let start = hour_of_key(&key)?;
            let mut transaction = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|error| error.to_string())?;
            if in_flight(
                &mut transaction,
                &bound(start),
                &bound(start + Duration::hours(1)),
            )
            .await?
            {
                transaction
                    .rollback()
                    .await
                    .map_err(|error| error.to_string())?;
                continue;
            }
            rollup_range(&mut transaction, kind, start, start + Duration::hours(1)).await?;
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
        }
        let remaining =
            sqlx::query("SELECT 1 FROM traffic_hourly_dirty WHERE hour >= ? AND hour < ? LIMIT 1")
                .bind(&coverage_from)
                .bind(&coverage_to)
                .fetch_optional(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
        if remaining.is_some() {
            return Ok((first, first));
        }
        Ok((start, end))
    }

    /// Windowed traffic rows for `dimensions` over `[from, to)`, one row per
    /// group (Bucket::None) or per bucket. Business dimensions read the rollup
    /// for the covered hours and raw rows for the edges; `system` reads the
    /// flushed table directly (no raw edge, no walk).
    pub(crate) async fn traffic_window(
        &self,
        dimensions: &[&'static str],
        from: Option<&str>,
        to: Option<&str>,
        bucket: Bucket,
    ) -> Result<Vec<TrafficRow>, String> {
        let kind = self.pool.kind();
        let now = Utc::now();
        let to = match to {
            Some(to) => parse_bound(to)?,
            None => now,
        };
        let from = match from {
            Some(from) => parse_bound(from)?,
            None => match sqlx::query_scalar::<_, Option<String>>(
                "SELECT MIN(created_at) FROM requests",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(|error| error.to_string())?
            {
                Some(first) => parse_bound(&first)?,
                None => match sqlx::query_scalar::<_, Option<String>>(
                    "SELECT MIN(hour) FROM traffic_hourly",
                )
                .fetch_one(&self.pool)
                .await
                .map_err(|error| error.to_string())?
                {
                    Some(hour) => hour_of_key(&hour)?,
                    None => return Ok(Vec::new()),
                },
            },
        };
        if from >= to {
            return Ok(Vec::new());
        }
        let seconds = bucket.seconds();
        let mut rows: Vec<TrafficRow> = Vec::new();

        // System-only reads: the flushed table is the whole answer.
        if dimensions.iter().all(|dim| *dim == SYSTEM) {
            let from_key = hour_key(floor_hour(from));
            let to_key = hour_key(ceil_hour(to.min(now)));
            let mut select = vec!["group_value".to_string()];
            let mut group = vec!["group_value".to_string()];
            if let Some(seconds) = seconds {
                let time = bucket_key(kind, "hour", seconds);
                select.push(format!("{time} AS time"));
                group.push(time);
            }
            for column in COLUMNS {
                select.push(format!("{} AS {column}", int_sum(kind, column)));
            }
            let sql = format!(
                "SELECT {} FROM traffic_hourly WHERE dimension = ? AND hour >= ? AND hour < ? GROUP BY {}",
                select.join(", "),
                group.join(", "),
            );
            let stored = sqlx::query(&sql)
                .bind(SYSTEM)
                .bind(&from_key)
                .bind(&to_key)
                .fetch_all(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
            for row in stored {
                let group = row.get::<String, _>("group_value");
                let time = if seconds.is_some() {
                    Some(row.get::<String, _>("time"))
                } else {
                    None
                };
                rows.push(read_row(&row, SYSTEM, group, time)?);
            }
            return Ok(rows);
        }

        let interior_from = ceil_hour(from);
        let interior_to = floor_hour(to.min(now));
        let (rolled_from, rolled_to) = if interior_from < interior_to {
            let (start, end) = self
                .ensure_traffic_rolled(interior_from, interior_to)
                .await?;
            let start = start.clamp(interior_from, interior_to);
            (start, end.clamp(start, interior_to))
        } else {
            (from, from)
        };
        if rolled_from < rolled_to {
            let from_key = hour_key(rolled_from);
            let to_key = hour_key(rolled_to);
            let placeholders = dimensions
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(", ");
            let mut group = vec!["dimension".to_string(), "group_value".to_string()];
            let mut select = group.clone();
            if let Some(seconds) = seconds {
                let time = bucket_key(kind, "hour", seconds);
                select.push(format!("{time} AS time"));
                group.push(time);
            }
            for column in COLUMNS {
                select.push(format!("{} AS {column}", int_sum(kind, column)));
            }
            let sql = format!(
                "SELECT {} FROM traffic_hourly WHERE dimension IN ({placeholders}) AND hour >= ? AND hour < ? GROUP BY {}",
                select.join(", "),
                group.join(", "),
            );
            let mut query = sqlx::query(&sql);
            for dim in dimensions {
                query = query.bind(dim);
            }
            let stored = query
                .bind(&from_key)
                .bind(&to_key)
                .fetch_all(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
            for row in stored {
                let name = row.get::<String, _>("dimension");
                let dimension = dimensions
                    .iter()
                    .copied()
                    .find(|dim| *dim == name)
                    .ok_or_else(|| format!("unknown traffic dimension {name}"))?;
                let group = row.get::<String, _>("group_value");
                let time = if seconds.is_some() {
                    Some(row.get::<String, _>("time"))
                } else {
                    None
                };
                rows.push(read_row(&row, dimension, group, time)?);
            }
        }
        for (edge_from, edge_to) in [(from, rolled_from), (rolled_to, to)] {
            if edge_from >= edge_to {
                continue;
            }
            for dim in dimensions {
                if *dim == SYSTEM {
                    continue;
                }
                let sql = select_body(kind, dim, seconds, false);
                let stored = sqlx::query(&sql)
                    .bind(bound(edge_from))
                    .bind(bound_upper(edge_to))
                    .fetch_all(&self.pool)
                    .await
                    .map_err(|error| error.to_string())?;
                for row in stored {
                    let group = row.get::<String, _>("group_value");
                    let time = if seconds.is_some() {
                        Some(row.get::<String, _>("time"))
                    } else {
                        None
                    };
                    rows.push(read_row(&row, dim, group, time)?);
                }
            }
        }
        let mut merged: Vec<TrafficRow> = Vec::new();
        let mut index: HashMap<(&'static str, String, Option<String>), usize> = HashMap::new();
        for row in rows {
            let key = (row.dimension, row.group.clone(), row.time.clone());
            match index.entry(key) {
                std::collections::hash_map::Entry::Occupied(slot) => merged[*slot.get()].add(&row),
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(merged.len());
                    merged.push(row);
                }
            }
        }
        Ok(merged)
    }

    /// One background pass; `true` when it aggregated something.
    pub async fn maintain_traffic_rollup_step(&self) -> Result<bool, String> {
        let _serial = self.rollup_lock.lock().await;
        let kind = self.pool.kind();
        let current = floor_hour(Utc::now());
        let history_stored = self.traffic_meta(HISTORY_THROUGH).await?;
        let rolled_at = hour_of_key(
            &self
                .traffic_meta(ROLLED_THROUGH)
                .await?
                .or_else(|| history_stored.clone())
                .unwrap_or_else(|| hour_key(current)),
        )?;
        if rolled_at < current {
            let to = (rolled_at + FORWARD_STEP).min(current);
            self.traffic_rollup_hours(kind, rolled_at, to).await?;
            self.set_traffic_meta(ROLLED_THROUGH, &hour_key(to)).await?;
            return Ok(true);
        }
        let first =
            match sqlx::query_scalar::<_, Option<String>>("SELECT MIN(created_at) FROM requests")
                .fetch_one(&self.pool)
                .await
                .map_err(|error| error.to_string())?
            {
                Some(first) => parse_bound(&first).map(floor_hour)?,
                None => return Ok(false),
            };
        let first = match self.traffic_meta(STATS_PRUNED_THROUGH).await? {
            Some(floor) => first.max(hour_of_key(&floor)?),
            None => first,
        };
        let first_walk = history_stored.is_none();
        let history_at = hour_of_key(&history_stored.unwrap_or_else(|| hour_key(rolled_at)))?;
        if history_at <= first {
            return Ok(false);
        }
        let to = history_at;
        let from = history_at - Duration::hours(1);
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        rollup_range(&mut transaction, kind, from, to).await?;
        set_meta(&mut transaction, kind, HISTORY_THROUGH, &hour_key(from)).await?;
        if first_walk {
            set_meta(&mut transaction, kind, ROLLED_THROUGH, &hour_key(to)).await?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    pub async fn maintain_traffic_rollup(&self) {
        tokio::time::sleep(START_DELAY).await;
        loop {
            match self.maintain_traffic_rollup_step().await {
                Ok(true) => tokio::time::sleep(STEP_PAUSE).await,
                Ok(false) => tokio::time::sleep(MAINTAIN_PAUSE).await,
                Err(error) => {
                    eprintln!("traffic rollup maintenance: {error}");
                    tokio::time::sleep(MAINTAIN_PAUSE).await;
                }
            }
        }
    }

    /// Adds the meter's system delta to the current hour's `system` row.
    pub async fn flush_system_traffic(&self, bytes: [u64; 4]) -> Result<(), String> {
        if bytes.iter().all(|value| *value == 0) {
            return Ok(());
        }
        let kind = self.pool.kind();
        let hour = hour_key(floor_hour(Utc::now()));
        let sql = match kind {
            DatabaseKind::MySql => {
                "INSERT INTO traffic_hourly (hour, dimension, group_value, bytes_from_client, bytes_to_client, bytes_from_upstream, bytes_to_upstream) VALUES (?, ?, '', ?, ?, ?, ?) ON DUPLICATE KEY UPDATE bytes_from_client = bytes_from_client + VALUES(bytes_from_client), bytes_to_client = bytes_to_client + VALUES(bytes_to_client), bytes_from_upstream = bytes_from_upstream + VALUES(bytes_from_upstream), bytes_to_upstream = bytes_to_upstream + VALUES(bytes_to_upstream)"
            }
            _ => {
                "INSERT INTO traffic_hourly (hour, dimension, group_value, bytes_from_client, bytes_to_client, bytes_from_upstream, bytes_to_upstream) VALUES (?, ?, '', ?, ?, ?, ?) ON CONFLICT (dimension, hour, group_value) DO UPDATE SET bytes_from_client = bytes_from_client + excluded.bytes_from_client, bytes_to_client = bytes_to_client + excluded.bytes_to_client, bytes_from_upstream = bytes_from_upstream + excluded.bytes_from_upstream, bytes_to_upstream = bytes_to_upstream + excluded.bytes_to_upstream"
            }
        };
        let mut query = sqlx::query(sql).bind(&hour).bind(SYSTEM);
        for value in bytes {
            query = query.bind(value as i64);
        }
        query
            .execute(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Marks hours for re-aggregation after a history rewrite (key/channel
    /// removal, replica backfill). Callers pass `hour_key` strings.
    pub(crate) async fn remember_traffic_dirty_hours(
        &self,
        hours: impl IntoIterator<Item = String>,
    ) -> Result<(), String> {
        let kind = self.pool.kind();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        remember_dirty(&mut transaction, kind, hours).await?;
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn reset_traffic_rollup(&self) -> Result<(), String> {
        let _serial = self.rollup_lock.lock().await;
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        clear_traffic_rollup(&mut transaction).await?;
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }

    pub(crate) async fn prune_traffic_rollup(&self, cutoff: DateTime<Utc>) -> Result<(), String> {
        let _serial = self.rollup_lock.lock().await;
        let kind = self.pool.kind();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        let boundary = floor_hour(cutoff);
        let stored_floor = sqlx::query("SELECT value FROM usage_rollup_meta WHERE key = ?")
            .bind(STATS_PRUNED_THROUGH)
            .fetch_optional(&mut transaction)
            .await
            .map_err(|error| error.to_string())?
            .map(|row| row.get::<String, _>("value"));
        let floor = match stored_floor {
            Some(floor) => hour_of_key(&floor)?.max(boundary),
            None => boundary,
        };
        let floor_key = hour_key(floor);
        for table in ["traffic_hourly", "traffic_hourly_dirty"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE hour < ?"))
                .bind(&floor_key)
                .execute(&mut transaction)
                .await
                .map_err(|error| error.to_string())?;
        }
        set_meta(&mut transaction, kind, STATS_PRUNED_THROUGH, &floor_key).await?;
        let history = sqlx::query("SELECT value FROM usage_rollup_meta WHERE key = ?")
            .bind(HISTORY_THROUGH)
            .fetch_optional(&mut transaction)
            .await
            .map_err(|error| error.to_string())?
            .map(|row| row.get::<String, _>("value"));
        if let Some(history) = history
            && hour_of_key(&history)? <= floor
        {
            set_meta(&mut transaction, kind, HISTORY_THROUGH, &floor_key).await?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }
}

/// Empties the traffic rollup inside a transaction that clears/replaces the
/// request rows; the `traffic_*` watermarks go with them.
pub(crate) async fn clear_traffic_rollup(
    transaction: &mut DatabaseTransaction<'_>,
) -> Result<(), String> {
    for table in ["traffic_hourly", "traffic_hourly_dirty"] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
    }
    sqlx::query("DELETE FROM usage_rollup_meta WHERE key IN (?, ?, ?)")
        .bind(ROLLED_THROUGH)
        .bind(HISTORY_THROUGH)
        .bind(STATS_PRUNED_THROUGH)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}
