//! Hourly usage rollup behind the windowed aggregates.
//!
//! Every windowed read (`/analytics`, `/usage`, `/usage/series`, key usage,
//! the activity grid) used to aggregate the raw request rows of its window,
//! so a console open on a busy gateway re-scanned hours of requests every
//! few seconds. The rollup keeps one row per hour, dimension and group
//! (`usage_hourly`):
//!
//! * A closed hour is aggregated exactly once. A request row never changes
//!   after it settles, so the hour stays correct until retention removes its
//!   rows. The one exception is a request that was still in flight when the
//!   hour was rolled: such hours are listed in `usage_hourly_dirty` and
//!   re-aggregated once no in-flight request remains inside them. A read
//!   whose rolled hours still contain a dirty hour uses the raw rows.
//! * The part hours at the two edges of a window (before the first full hour
//!   and from the last full hour, which includes the current hour) are read
//!   from the raw rows, so the newest requests are always exact.
//! * `usage_rollup_meta` names the coverage window: every whole hour in
//!   `[history_through, rolled_through)` is rolled. A read extends coverage
//!   forward by at most [`READ_ROLL_HOURS`] hours (each hour its own short
//!   write) and serves the rollup for that coverage; every hour outside it —
//!   older history not yet walked back, hours beyond the read's bound, and
//!   the part hours at both edges (which include the current hour) — is read
//!   raw with the same definition, so answers are exact either way. The
//!   background task (`Store::maintain_usage_rollup`) extends coverage in
//!   one-hour writes with pauses between them, so it never holds the
//!   database's write lock long enough to delay an inference write.
//!
//! Every number the rollup stores is an exact addend — counts, sums, the
//! count behind each average and the newest `created_at` — so summing hours
//! reproduces the raw aggregate exactly. `provider` rows aggregate upstream
//! attempts attributed to the hour of the request they belong to, so their
//! distinct request counts also sum across hours.
use std::collections::HashMap;

use chrono::{DateTime, Duration, TimeZone, Timelike, Utc};
use sqlx::Row;

use crate::Store;
use crate::database::{DatabaseKind, DatabaseTransaction};
use crate::settings::{
    BUDGET_DIAGNOSTIC_PREFIX, CUTOFF_FORMAT, NOT_IN_FLIGHT, SERVED_ATTEMPT, SERVED_MODEL,
    SERVED_PROVIDER, and_clause, bucket_key, int_sum,
};

/// Dimensions in `usage_hourly.dimension`. `total` is the ungrouped
/// analytics total; `provider` aggregates upstream attempts (the
/// `by_provider` sections) while `served_provider` groups requests by the
/// provider that actually served them (`usage?group_by=provider`).
pub(crate) const TOTAL: &str = "total";
pub(crate) const KEY: &str = "key";
pub(crate) const ROUTE: &str = "route";
pub(crate) const MODEL: &str = "model";
pub(crate) const UPSTREAM_MODEL: &str = "upstream_model";
pub(crate) const PROVIDER: &str = "provider";
pub(crate) const SERVED_PROVIDER_DIM: &str = "served_provider";
/// The usage `client` (User-Agent) dimension: non-cancelled terminal
/// requests grouped by the raw stored agent (`usage?group_by=client`).
pub(crate) const CLIENT: &str = "client";
/// The usage `route` dimension: non-cancelled terminal requests with a
/// route (`usage?group_by=route`), unlike `route` which counts every status
/// for `analytics.by_route`.
pub(crate) const ROUTE_USAGE: &str = "route_usage";
/// The key-scoped analytics totals/series dimension: every request of one
/// key, cancelled and in-flight included (the unfiltered totals contract).
pub(crate) const KEY_ALL: &str = "key_all";

const DIMENSIONS: [&str; 10] = [
    TOTAL,
    KEY,
    ROUTE,
    MODEL,
    UPSTREAM_MODEL,
    PROVIDER,
    SERVED_PROVIDER_DIM,
    CLIENT,
    ROUTE_USAGE,
    KEY_ALL,
];

/// Column order shared by the rollup INSERT and its reads: request measures,
/// `last_active`, then the attempt measures.
const REQUEST_COLUMNS: [&str; 18] = [
    "requests",
    "successful",
    "failed",
    "cancelled",
    "in_flight",
    "input_tokens",
    "output_tokens",
    "cached_tokens",
    "reasoning_tokens",
    "cost_micros",
    "latency_sum",
    "latency_count",
    "success_latency_sum",
    "success_latency_count",
    "first_byte_sum",
    "first_byte_count",
    "priced",
    "unpriced",
];
const ATTEMPT_COLUMNS: [&str; 5] = [
    "attempts",
    "attempt_requests",
    "attempt_success_requests",
    "successful_attempts",
    "attempt_latency_sum",
];

const ROLLED_THROUGH: &str = "rolled_through";
const HISTORY_THROUGH: &str = "history_through";
/// The dimension set the rollup rows were aggregated with. A missing or
/// older version resets the rollup once so the background task re-walks the
/// history with every current dimension (reads stay exact on the raw rows
/// meanwhile). Bumped to 2 when `client`, `route_usage` and `key_all` joined.
const DIMS_VERSION: &str = "dims_version";
const DIMS_VERSION_CURRENT: u32 = 2;
/// Hour key through which request details were pruned while the statistics
/// stayed (issue #34). Only ever advances; a full clear resets it.
pub(crate) const DETAILS_PRUNED_THROUGH: &str = "details_pruned_through";
/// The oldest request instant, frozen at the first details prune so `all`
/// windows and coverage keep their start after the rows are gone.
pub(crate) const FIRST_REQUEST_AT: &str = "first_request_at";
/// Hour key below which `stats_retention_days` trimmed the rollup. The
/// history walk never re-rolls below it; reads below it use the raw rows
/// (the details may outlive the statistics). A full clear resets it.
const STATS_PRUNED_THROUGH: &str = "stats_pruned_through";

/// Pause between two background steps, long enough for inference and
/// management writes to take the database's write lock in between.
const ROLLUP_STEP_PAUSE: std::time::Duration = std::time::Duration::from_millis(300);
/// How far one forward step reaches: each hour inside it is written in its
/// own transaction (`rollup_hours`). A step into the history rolls one hour
/// in one transaction, so a long history never holds the write lock over
/// several hours' aggregation.
const FORWARD_STEP: Duration = Duration::hours(6);
/// Grace before the background task writes anything: first-run setup,
/// logins and the console's first reads must not race it. A deferred
/// transaction that read before another writer committed is failed by
/// SQLite at once with SQLITE_BUSY — it never waits on `busy_timeout`.
const ROLLUP_START_DELAY: std::time::Duration = std::time::Duration::from_secs(60);
/// Closed hours a single read may aggregate before it serves; the rest of
/// the window is read raw until the background task has caught up.
const READ_ROLL_HOURS: Duration = Duration::hours(3);
/// How often the background task looks for hours that closed since its last pass.
const MAINTAIN_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);
/// How long a read waits for the rollup lock before it reads raw instead.
const ROLLUP_LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

/// One group of one dimension, as a [`Store::rollup_window`] read restricts
/// itself to it: the key panel reads its own key without touching the rows
/// of any other key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GroupFilter {
    pub dimension: &'static str,
    /// The group's id as the raw rows store it (an integer column).
    pub id: i64,
}

/// Bucket size of the rows a [`Store::rollup_window`] read returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Bucket {
    /// One row per group over the whole window.
    None,
    Hour,
    Day,
}

impl Bucket {
    pub(crate) fn seconds(self) -> Option<i64> {
        match self {
            Bucket::None => None,
            Bucket::Hour => Some(3600),
            Bucket::Day => Some(86400),
        }
    }

    /// The bucket a period window uses: hourly for spans ≤ 24 hours, daily
    /// otherwise — the `analytics.series` keys.
    pub(crate) fn of(bucket_seconds: i64) -> Self {
        if bucket_seconds == 3600 {
            Bucket::Hour
        } else {
            Bucket::Day
        }
    }
}

/// The rollup dimension behind a usage `group_by` name. `route` maps to
/// `route_usage` (non-cancelled terminal requests), never to the `route`
/// dimension that serves `analytics.by_route` and counts every status.
pub(crate) fn dimension(group_by: &str) -> Option<&'static str> {
    match group_by {
        "key" => Some(KEY),
        "model" => Some(MODEL),
        "upstream_model" => Some(UPSTREAM_MODEL),
        "provider" => Some(SERVED_PROVIDER_DIM),
        "client" => Some(CLIENT),
        "route" => Some(ROUTE_USAGE),
        _ => None,
    }
}

/// One aggregated group over a window (or over one bucket of it). The
/// measures are the exact addends the raw aggregates are rebuilt from.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct RollupRow {
    pub dimension: &'static str,
    /// The identity as text: `''` is the ungrouped total or a deleted id.
    pub group: String,
    /// The bucket key when the read was bucketed.
    pub time: Option<String>,
    pub requests: i64,
    pub successful: i64,
    pub failed: i64,
    pub cancelled: i64,
    pub in_flight: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cached_tokens: i64,
    pub reasoning_tokens: i64,
    pub cost_micros: i64,
    pub latency_sum: i64,
    pub latency_count: i64,
    pub success_latency_sum: i64,
    pub success_latency_count: i64,
    pub first_byte_sum: i64,
    pub first_byte_count: i64,
    pub priced: i64,
    pub unpriced: i64,
    pub last_active: Option<String>,
    pub attempts: i64,
    pub attempt_requests: i64,
    pub attempt_success_requests: i64,
    pub successful_attempts: i64,
    pub attempt_latency_sum: i64,
}

impl RollupRow {
    /// Adds another row of the same group (another hour or bucket).
    pub(crate) fn add(&mut self, other: &RollupRow) {
        macro_rules! add {
            ($target:expr, $source:expr, $($field:ident),*) => {
                $( $target.$field += $source.$field; )*
            };
        }
        add!(
            self,
            other,
            requests,
            successful,
            failed,
            cancelled,
            in_flight,
            input_tokens,
            output_tokens,
            cached_tokens,
            reasoning_tokens,
            cost_micros,
            latency_sum,
            latency_count,
            success_latency_sum,
            success_latency_count,
            first_byte_sum,
            first_byte_count,
            priced,
            unpriced,
            attempts,
            attempt_requests,
            attempt_success_requests,
            successful_attempts,
            attempt_latency_sum
        );
        if other
            .last_active
            .as_ref()
            .is_some_and(|other| self.last_active.as_ref().is_none_or(|mine| other > mine))
        {
            self.last_active.clone_from(&other.last_active);
        }
    }

    /// Mean of the terminal rows' latency; `0.0` when there is none, like
    /// the SQL `COALESCE(AVG(...), 0.0)` it replaces.
    pub(crate) fn latency_ms(&self) -> f64 {
        ratio(self.latency_sum, self.latency_count)
    }

    pub(crate) fn successful_latency_ms(&self) -> f64 {
        ratio(self.success_latency_sum, self.success_latency_count)
    }

    /// Mean first-byte time of the successful rows; `None` without any,
    /// like the SQL `AVG(...)` it replaces.
    pub(crate) fn avg_first_byte_ms(&self) -> Option<f64> {
        if self.first_byte_count > 0 {
            Some(self.first_byte_sum as f64 / self.first_byte_count as f64)
        } else {
            None
        }
    }

    fn read(
        row: &sqlx::any::AnyRow,
        dimension: &'static str,
        group: String,
        time: Option<String>,
    ) -> Result<Self, String> {
        let mut value = RollupRow {
            dimension,
            group,
            time,
            ..Default::default()
        };
        macro_rules! read {
            ($row:expr, $value:expr, $($field:ident),*) => {
                $( $value.$field = $row
                    .try_get::<i64, _>(stringify!($field))
                    .map_err(|error| format!("usage rollup row: {error}"))?; )*
            };
        }
        read!(
            row,
            value,
            requests,
            successful,
            failed,
            cancelled,
            in_flight,
            input_tokens,
            output_tokens,
            cached_tokens,
            reasoning_tokens,
            cost_micros,
            latency_sum,
            latency_count,
            success_latency_sum,
            success_latency_count,
            first_byte_sum,
            first_byte_count,
            priced,
            unpriced,
            attempts,
            attempt_requests,
            attempt_success_requests,
            successful_attempts,
            attempt_latency_sum
        );
        value.last_active = row
            .try_get::<Option<String>, _>("last_active")
            .map_err(|error| format!("usage rollup row: {error}"))?;
        Ok(value)
    }
}

fn ratio(sum: i64, count: i64) -> f64 {
    if count > 0 {
        sum as f64 / count as f64
    } else {
        0.0
    }
}

pub fn floor_hour(time: DateTime<Utc>) -> DateTime<Utc> {
    Utc.from_utc_datetime(&time.date_naive().and_hms_opt(time.hour(), 0, 0).unwrap())
}

fn ceil_hour(time: DateTime<Utc>) -> DateTime<Utc> {
    let floor = floor_hour(time);
    if floor < time {
        floor + Duration::hours(1)
    } else {
        floor
    }
}

/// The rollup's hour key: exactly the hourly bucket key `analytics.series` uses.
pub fn hour_key(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:00:00Z").to_string()
}

/// The whole hour a request's `created_at` falls in, for the hours a history
/// rewrite touched.
pub(crate) fn hour_of(created_at: &str) -> Option<DateTime<Utc>> {
    parse_bound(created_at).ok().map(floor_hour)
}

fn hour_of_key(key: &str) -> Result<DateTime<Utc>, String> {
    let corrupt = || format!("corrupt usage rollup hour {key}");
    // `YYYY-MM-DDTHH:00:00Z`
    let bytes = key.as_bytes();
    let field = |range: std::ops::Range<usize>| -> Result<i32, String> {
        std::str::from_utf8(&bytes[range])
            .ok()
            .and_then(|text| text.parse().ok())
            .ok_or_else(corrupt)
    };
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || &bytes[13..] != b":00:00Z"
    {
        return Err(corrupt());
    }
    let hour = Utc
        .with_ymd_and_hms(
            field(0..4)?,
            field(5..7)? as u32,
            field(8..10)? as u32,
            field(11..13)? as u32,
            0,
            0,
        )
        .single()
        .ok_or_else(corrupt)?;
    Ok(hour)
}

/// A whole-second bound in the shape `requests.created_at` uses.
fn bound(time: DateTime<Utc>) -> String {
    time.format(CUTOFF_FORMAT).to_string()
}

/// An upper bound: `requests.created_at` carries fractional seconds that sort
/// after a same-second whole cutoff, so an unrounded instant would drop every
/// row written in its own second (the window contract's `cutoff`).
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
        .map_err(|_| format!("corrupt usage rollup bound {value}"))
}

/// `SUBSTR(column, 1, 13) || ':00:00Z'` in each dialect's concatenation.
fn hour_expr(kind: DatabaseKind, column: &str) -> String {
    bucket_key(kind, column, 3600)
}

fn cast_text(kind: DatabaseKind, expression: &str) -> String {
    match kind {
        DatabaseKind::MySql => format!("CAST({expression} AS CHAR)"),
        DatabaseKind::Sqlite | DatabaseKind::Postgres => {
            format!("CAST({expression} AS TEXT)")
        }
    }
}

fn zero(kind: DatabaseKind) -> &'static str {
    match kind {
        DatabaseKind::Sqlite => "0",
        DatabaseKind::Postgres => "CAST(0 AS BIGINT)",
        DatabaseKind::MySql => "CAST(0 AS SIGNED)",
    }
}

/// Identity expression of one dimension; `''` when there is no id.
fn dim_group(kind: DatabaseKind, dim: &str) -> String {
    match dim {
        TOTAL => "''".to_string(),
        KEY => format!("COALESCE({}, '')", cast_text(kind, "r.client_key_id")),
        ROUTE => "r.route".to_string(),
        MODEL => format!("COALESCE(NULLIF(r.model, ''), {SERVED_MODEL})"),
        UPSTREAM_MODEL => format!("COALESCE({SERVED_MODEL}, '')"),
        SERVED_PROVIDER_DIM => format!("COALESCE({}, '')", cast_text(kind, SERVED_PROVIDER)),
        PROVIDER => format!("COALESCE({}, '')", cast_text(kind, "a.provider_id")),
        CLIENT => "COALESCE(r.user_agent, '')".to_string(),
        ROUTE_USAGE => "r.route".to_string(),
        KEY_ALL => format!("COALESCE({}, '')", cast_text(kind, "r.client_key_id")),
        other => unreachable!("unknown usage rollup dimension {other}"),
    }
}

/// The raw column one dimension's group is the text of (`KEY`'s group is
/// `CAST(r.client_key_id AS TEXT)`), which a single-group read filters on
/// its own integer value; every other dimension has no single-group read.
fn group_column(dim: &str) -> &'static str {
    match dim {
        KEY | KEY_ALL => "r.client_key_id",
        other => unreachable!("no single-group read of usage rollup dimension {other}"),
    }
}

/// Row filter of one dimension, exactly the filter its raw aggregate uses.
fn dim_filter(dim: &str) -> String {
    match dim {
        TOTAL => String::new(),
        KEY => format!("r.status != 'cancelled' AND {NOT_IN_FLIGHT}"),
        // `analytics.by_route` counts every status; only `usage?group_by=route`
        // filters cancelled and in-flight rows, and that one reads raw.
        ROUTE => "r.route IS NOT NULL AND r.route != ''".to_string(),
        MODEL => format!(
            "r.status = 'success' AND COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') != ''"
        ),
        UPSTREAM_MODEL => format!("r.status = 'success' AND COALESCE({SERVED_MODEL}, '') != ''"),
        SERVED_PROVIDER_DIM => format!("r.status = 'success' AND {SERVED_ATTEMPT}"),
        PROVIDER => format!(
            "(a.provider_id IS NOT NULL OR COALESCE(a.error, '') NOT LIKE '{BUDGET_DIAGNOSTIC_PREFIX}%') AND r.status != 'cancelled' AND {NOT_IN_FLIGHT}"
        ),
        CLIENT => format!("r.status != 'cancelled' AND {NOT_IN_FLIGHT}"),
        ROUTE_USAGE => format!(
            "r.route IS NOT NULL AND r.route != '' AND r.status != 'cancelled' AND {NOT_IN_FLIGHT}"
        ),
        // The key-scoped analytics totals count every status, cancelled and
        // in-flight included — no filter, like `total`.
        KEY_ALL => String::new(),
        other => unreachable!("unknown usage rollup dimension {other}"),
    }
}

/// The measures in [`REQUEST_COLUMNS`], `last_active`, [`ATTEMPT_COLUMNS`]
/// order. Request dimensions aggregate the request rows; `provider`
/// aggregates the attempt rows and leaves the request measures at zero.
fn measures(kind: DatabaseKind, attempts: bool) -> String {
    let sum = |expression: &str| int_sum(kind, expression);
    let zeros = |columns: &[&str]| {
        columns
            .iter()
            .map(|column| format!("{} AS {column}", zero(kind)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let success = "CASE WHEN r.status = 'success' THEN 1 ELSE 0 END";
    let priced = crate::quota::PRICED_EXISTS;
    let request = format!(
        "COUNT(*) AS requests, {success} AS successful, {failed} AS failed, {cancelled} AS cancelled, {in_flight} AS in_flight, \
         {input_tokens} AS input_tokens, {output_tokens} AS output_tokens, {cached_tokens} AS cached_tokens, \
         {reasoning_tokens} AS reasoning_tokens, {cost_micros} AS cost_micros, {latency_sum} AS latency_sum, \
         {latency_count} AS latency_count, {success_latency_sum} AS success_latency_sum, \
         {success_latency_count} AS success_latency_count, {first_byte_sum} AS first_byte_sum, \
         {first_byte_count} AS first_byte_count, {priced} AS priced, {unpriced} AS unpriced, MAX(r.created_at) AS last_active",
        success = sum(success),
        failed = sum(
            "CASE WHEN r.status NOT IN ('success', 'cancelled', 'pending', 'routing') THEN 1 ELSE 0 END"
        ),
        cancelled = sum("CASE WHEN r.status = 'cancelled' THEN 1 ELSE 0 END"),
        in_flight = sum("CASE WHEN r.status IN ('pending', 'routing') THEN 1 ELSE 0 END"),
        input_tokens = sum("r.input_tokens"),
        output_tokens = sum("r.output_tokens"),
        cached_tokens = sum("r.cached_tokens"),
        reasoning_tokens = sum("r.reasoning_tokens"),
        cost_micros = sum("r.cost_micros"),
        latency_sum = sum(&format!(
            "CASE WHEN {NOT_IN_FLIGHT} THEN r.latency_ms ELSE 0 END"
        )),
        latency_count = sum(&format!("CASE WHEN {NOT_IN_FLIGHT} THEN 1 ELSE 0 END")),
        success_latency_sum = sum("CASE WHEN r.status = 'success' THEN r.latency_ms ELSE 0 END"),
        success_latency_count = sum(success),
        first_byte_sum =
            sum("CASE WHEN r.status = 'success' THEN COALESCE(r.first_byte_ms, 0) ELSE 0 END"),
        first_byte_count =
            sum("CASE WHEN r.status = 'success' AND r.first_byte_ms IS NOT NULL THEN 1 ELSE 0 END"),
        priced = sum(&format!("CASE WHEN {priced} THEN 1 ELSE 0 END")),
        unpriced = sum(&format!("CASE WHEN NOT ({priced}) THEN 1 ELSE 0 END")),
    );
    let attempt = format!(
        "COUNT(*) AS attempts, COUNT(DISTINCT a.request_id) AS attempt_requests, \
         COUNT(DISTINCT CASE WHEN a.status = 'success' THEN a.request_id END) AS attempt_success_requests, \
         {successful_attempts} AS successful_attempts, {attempt_latency_sum} AS attempt_latency_sum",
        successful_attempts = sum("CASE WHEN a.status = 'success' THEN 1 ELSE 0 END"),
        attempt_latency_sum = sum("a.latency_ms"),
    );
    if attempts {
        format!(
            "{}, NULL AS last_active, {attempt}",
            zeros(&REQUEST_COLUMNS)
        )
    } else {
        format!("{request}, {}", zeros(&ATTEMPT_COLUMNS))
    }
}

/// `group_value [, time], measures FROM … WHERE created_at in [?, ?) GROUP BY`
/// (or `hour, group_value, …` for the rollup's INSERT) — the one aggregate
/// definition both the rollup write and the raw edge read use, so they can
/// never drift apart. Every non-aggregate column in the SELECT list is in
/// the GROUP BY. `group_filter` narrows the raw read to one group of `dim`
/// (the bound follows the two window bounds); the rollup write passes none.
fn select_body(
    kind: DatabaseKind,
    dim: &str,
    bucket: Option<i64>,
    hour: bool,
    group_filter: Option<GroupFilter>,
) -> String {
    let group = dim_group(kind, dim);
    let source = if dim == PROVIDER {
        "FROM attempts a JOIN requests r ON r.id = a.request_id"
    } else {
        "FROM requests r"
    };
    let mut select = Vec::new();
    let mut group_by = Vec::new();
    // MySQL's ONLY_FULL_GROUP_BY cannot equate a GROUP BY expression with
    // the identical SELECT expression once it holds a subquery (the model
    // dimensions resolve the serving attempt): it accepts the output alias,
    // which resolves to that one expression.
    let mut group_aliases = Vec::new();
    if hour {
        let hour_key = hour_expr(kind, "r.created_at");
        select.push(format!("{hour_key} AS hour"));
        group_by.push(hour_key);
        group_aliases.push("hour".to_string());
    }
    select.push(format!("{group} AS group_value"));
    // The total's group is a constant: PostgreSQL refuses one in GROUP BY,
    // and every engine accepts it in the SELECT list of an aggregate.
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
    select.push(measures(kind, dim == PROVIDER));
    let filter = dim_filter(dim);
    let mut filters = Vec::new();
    if !filter.is_empty() {
        filters.push(filter);
    }
    if group_filter.is_some() {
        filters.push(format!("{} = ?", group_column(dim)));
    }
    let group_by = if group_by.is_empty() {
        String::new()
    } else {
        format!(" GROUP BY {}", group_by.join(", "))
    };
    format!(
        "SELECT {} {source} WHERE r.created_at >= ? AND r.created_at < ?{}{group_by}",
        select.join(", "),
        and_clause(&filters),
    )
}

fn insert_sql(kind: DatabaseKind, dim: &str) -> String {
    let columns = REQUEST_COLUMNS
        .iter()
        .copied()
        .chain(std::iter::once("last_active"))
        .chain(ATTEMPT_COLUMNS.iter().copied())
        .collect::<Vec<_>>()
        .join(", ");
    let body = select_body(kind, dim, None, true, None);
    format!(
        "INSERT INTO usage_hourly (hour, dimension, group_value, {columns}) SELECT hour, ?, group_value, {columns} FROM ({body}) AS rollup_source"
    )
}

/// Re-aggregates `[from, to)` inside `transaction` and remembers the hours of
/// the range that still hold in-flight requests (`usage_hourly_dirty`), so
/// whoever rolls an hour — a read or the background task — leaves it marked
/// for re-aggregation once those requests finish.
async fn rollup_range(
    transaction: &mut DatabaseTransaction<'_>,
    kind: DatabaseKind,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<(), String> {
    // The hour keys order like time, so `DELETE` compares keys while the
    // row queries below compare `created_at` against `CUTOFF_FORMAT` bounds
    // (both callers pass whole hours).
    let from_key = hour_key(from);
    let to_key = hour_key(to);
    let from = bound(from);
    let to = bound(to);
    for dim in DIMENSIONS {
        // One DELETE per dimension so it uses the primary key's leading
        // columns (`dimension, hour`); a `WHERE hour …` alone would scan the
        // whole rollup on every piece.
        sqlx::query("DELETE FROM usage_hourly WHERE dimension = ? AND hour >= ? AND hour < ?")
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
    // Replace the markers atomically with the aggregates. Only hours
    // still holding in-flight requests need another refresh after commit.
    sqlx::query("DELETE FROM usage_hourly_dirty WHERE hour >= ? AND hour < ?")
        .bind(&from_key)
        .bind(&to_key)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
    remember_dirty_hours(transaction, kind, open).await
}

/// Marks hours affected by in-flight requests, backfills or history
/// rewrites for re-aggregation. Callers pass hours in `hour_key` form.
pub(crate) async fn remember_dirty_hours(
    transaction: &mut DatabaseTransaction<'_>,
    kind: DatabaseKind,
    hours: impl IntoIterator<Item = String>,
) -> Result<(), String> {
    let remember = match kind {
        DatabaseKind::MySql => "INSERT IGNORE INTO usage_hourly_dirty (hour) VALUES (?)",
        _ => "INSERT INTO usage_hourly_dirty (hour) VALUES (?) ON CONFLICT (hour) DO NOTHING",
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

impl Store {
    pub(crate) async fn rollup_meta(&self, key: &str) -> Result<Option<String>, String> {
        let row = sqlx::query("SELECT value FROM usage_rollup_meta WHERE key = ?")
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        Ok(row.map(|row| row.get::<String, _>("value")))
    }

    /// One-time upgrade to the current dimension set: a rollup built with
    /// fewer dimensions cannot serve the new ones, so its rows, dirty markers
    /// and watermarks are cleared once and the background task re-walks the
    /// history. Until it catches up, reads fall back to the raw rows — exact,
    /// only slower. Callers hold `rollup_lock`.
    async fn ensure_dims_current(&self, kind: DatabaseKind) -> Result<(), String> {
        let current = self
            .rollup_meta(DIMS_VERSION)
            .await?
            .and_then(|value| value.parse::<u32>().ok());
        if current.is_some_and(|version| version >= DIMS_VERSION_CURRENT) {
            return Ok(());
        }
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        clear_usage_rollup(&mut transaction).await?;
        set_meta(
            &mut transaction,
            kind,
            DIMS_VERSION,
            &DIMS_VERSION_CURRENT.to_string(),
        )
        .await?;
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }

    /// Extends the maintained coverage forward by up to [`READ_ROLL_HOURS`]
    /// closed hours inside `[first, last)` and returns the ROLLED range
    /// (`[history_through, rolled_through)`) intersected with `[first, last)`;
    /// the caller reads everything else raw. The coverage only ever spans
    /// hours that were rolled in full (each hour in its own short write):
    /// `rolled_through` advances only after an hour's write committed.
    /// Repair dirty hours inside the intersection. If any remain, return
    /// an empty rolled range so this read uses the raw rows throughout.
    pub(crate) async fn ensure_rolled(
        &self,
        first: DateTime<Utc>,
        last: DateTime<Utc>,
    ) -> Result<(DateTime<Utc>, DateTime<Utc>), String> {
        let now = floor_hour(Utc::now());
        let last = last.min(now);
        if first >= last {
            return Ok((first, first));
        }
        // The background task may be holding the lock for one of its short
        // writes: a read never waits for it and reads the raw rows instead.
        let Ok(_serial) = tokio::time::timeout(ROLLUP_LOCK_WAIT, self.rollup_lock.lock()).await
        else {
            return Ok((first, first));
        };
        let kind = self.pool.kind();
        self.ensure_dims_current(kind).await?;
        let current = hour_key(now);
        // Without a forward watermark the history walk's is where rolling
        // resumes: an hour above it is not rolled yet and must not be read
        // from the rollup. (The watermark pair used to start without one, so
        // every hour closed after the walk began was read as empty.)
        let history_stored = self.rollup_meta(HISTORY_THROUGH).await?;
        let rolled_at = hour_of_key(
            &self
                .rollup_meta(ROLLED_THROUGH)
                .await?
                .or_else(|| history_stored.clone())
                .unwrap_or_else(|| current.clone()),
        )?;
        if rolled_at < last {
            let end = last.min(rolled_at + READ_ROLL_HOURS);
            self.rollup_hours(kind, rolled_at, end).await?;
            self.set_meta(ROLLED_THROUGH, &hour_key(end)).await?;
        }
        let after = hour_of_key(
            &self
                .rollup_meta(ROLLED_THROUGH)
                .await?
                .or_else(|| history_stored.clone())
                .unwrap_or_else(|| hour_key(rolled_at)),
        )?;
        let history = hour_of_key(&history_stored.unwrap_or_else(|| hour_key(after)))?;
        // Only hours this read would actually use can spend its repair budget.
        let start = first.max(history);
        let end = last.min(after);
        if start >= end {
            return Ok((first, first));
        }
        let coverage_from = hour_key(start);
        let coverage_to = hour_key(end);
        let dirty: Vec<String> = sqlx::query(
            "SELECT hour FROM usage_hourly_dirty WHERE hour >= ? AND hour < ? ORDER BY hour LIMIT 64",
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
        // An in-flight hour may already contain newly settled requests.
        // The repair limit can also leave settled hours untouched.
        let remaining =
            sqlx::query("SELECT 1 FROM usage_hourly_dirty WHERE hour >= ? AND hour < ? LIMIT 1")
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

    /// Aggregates the whole hours in `[from, to)`, one transaction per hour,
    /// with no pause: used by a read for at most `READ_ROLL_HOURS` hours.
    async fn rollup_hours(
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

    async fn set_meta(&self, key: &str, value: &str) -> Result<(), String> {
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

    /// The rows of `dimensions` over `[from, to)` (bounds in the window
    /// contract's whole-second shape; `from` absent means the whole history),
    /// one row per group, or per bucket of a group when `bucket` is set.
    /// `group` keeps only one group of one of `dimensions`, from the rollup
    /// and the raw edges alike (`None`: every group).
    pub(crate) async fn rollup_window(
        &self,
        dimensions: &[&'static str],
        from: Option<&str>,
        to: Option<&str>,
        bucket: Bucket,
        group: Option<GroupFilter>,
    ) -> Result<Vec<RollupRow>, String> {
        let kind = self.pool.kind();
        let now = Utc::now();
        let to = match to {
            Some(to) => parse_bound(to)?,
            None => now,
        };
        let from = match from {
            Some(from) => parse_bound(from)?,
            None => match self.rollup_meta(FIRST_REQUEST_AT).await? {
                // A details prune freezes the oldest instant in the meta so
                // the `all` window keeps its start after the rows are gone.
                // Floor it to its hour: that first hour's details are pruned,
                // so the whole hour must read from the rollup, not from the
                // emptied raw leading edge.
                Some(first) => floor_hour(parse_bound(&first)?),
                None => match sqlx::query_scalar::<_, Option<String>>(
                    "SELECT MIN(created_at) FROM requests",
                )
                .fetch_one(&self.pool)
                .await
                .map_err(|error| error.to_string())?
                {
                    Some(first) => parse_bound(&first)?,
                    None => return Ok(Vec::new()),
                },
            },
        };
        if from >= to {
            return Ok(Vec::new());
        }
        // The rollup serves the full hours it has ([`Self::ensure_rolled`]);
        // everything else of the window — the part hours at both edges,
        // which cover everything still open, and any hours the background
        // task has not aggregated yet — is read raw with the same
        // definition, so the answer is exact either way.
        let interior_from = ceil_hour(from);
        let interior_to = floor_hour(to.min(now));
        let seconds = bucket.seconds();
        let mut rows: Vec<RollupRow> = Vec::new();
        let (rolled_from, rolled_to) = if interior_from < interior_to {
            // The rollup may cover only part of the requested full hours.
            let (start, end) = self.ensure_rolled(interior_from, interior_to).await?;
            let start = start.clamp(interior_from, interior_to);
            (start, end.clamp(start, interior_to))
        } else {
            // No full hour fits. The floored end can precede 'from', so
            // leave the entire [from, to) window to a single raw query.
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
            // The rollup stores the id as text, unlike the raw rows.
            let group_filter = group;
            let mut group = vec!["dimension".to_string(), "group_value".to_string()];
            let mut select = group.clone();
            if let Some(seconds) = seconds {
                let time = bucket_key(kind, "hour", seconds);
                select.push(format!("{time} AS time"));
                group.push(time);
            }
            for column in REQUEST_COLUMNS.iter().chain(ATTEMPT_COLUMNS.iter()) {
                select.push(format!("{} AS {column}", int_sum(kind, column)));
            }
            select.push("MAX(last_active) AS last_active".to_string());
            let select = select.join(", ");
            let group = group.join(", ");
            let only_group = group_filter
                .map(|_| " AND (dimension != ? OR group_value = ?)")
                .unwrap_or_default();
            let sql = format!(
                "SELECT {select} FROM usage_hourly WHERE dimension IN ({placeholders}) AND hour >= ? AND hour < ?{only_group} GROUP BY {group}"
            );
            let mut query = sqlx::query(&sql);
            for dim in dimensions {
                query = query.bind(dim);
            }
            let query = query.bind(&from_key).bind(&to_key);
            let query = match group_filter {
                Some(group) => query.bind(group.dimension).bind(group.id.to_string()),
                None => query,
            };
            let stored = query
                .fetch_all(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
            for row in stored {
                let name = row.get::<String, _>("dimension");
                let dimension = dimensions
                    .iter()
                    .copied()
                    .find(|dim| *dim == name)
                    .ok_or_else(|| format!("unknown usage rollup dimension {name}"))?;
                let group = row.get::<String, _>("group_value");
                let time = if seconds.is_some() {
                    Some(row.get::<String, _>("time"))
                } else {
                    None
                };
                rows.push(RollupRow::read(&row, dimension, group, time)?);
            }
        }
        // The raw parts around the rolled range never overlap it.
        for (edge_from, edge_to) in [(from, rolled_from), (rolled_to, to)] {
            if edge_from >= edge_to {
                continue;
            }
            for dim in dimensions {
                let group_filter = group.filter(|group| group.dimension == *dim);
                let sql = select_body(kind, dim, seconds, false, group_filter);
                let mut query = sqlx::query(&sql)
                    .bind(bound(edge_from))
                    .bind(bound_upper(edge_to));
                if let Some(group_filter) = group_filter {
                    query = query.bind(group_filter.id);
                }
                let stored = query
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
                    rows.push(RollupRow::read(&row, dim, group, time)?);
                }
            }
        }
        // Hours (and both edges) of one group add up to the group's window.
        let mut merged: Vec<RollupRow> = Vec::new();
        let mut index: HashMap<(&'static str, String, Option<String>), usize> = HashMap::new();
        for row in rows {
            let key = (row.dimension, row.group.clone(), row.time.clone());
            let slot = index.entry(key);
            match slot {
                std::collections::hash_map::Entry::Occupied(slot) => {
                    merged[*slot.get()].add(&row);
                }
                std::collections::hash_map::Entry::Vacant(slot) => {
                    slot.insert(merged.len());
                    merged.push(row);
                }
            }
        }
        Ok(merged)
    }

    /// Forgets the rollup: the request rows it was built from are gone.
    pub(crate) async fn reset_usage_rollup(&self) -> Result<(), String> {
        let _serial = self.rollup_lock.lock().await;
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        clear_usage_rollup(&mut transaction).await?;
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }

    /// Trims the rolled statistics below `cutoff` (`stats_retention_days`),
    /// independent of the request details: the rows below the floor may still
    /// exist, and reads below the advanced watermark serve them raw. The floor
    /// only advances, and the history walk never re-rolls below it.
    pub(crate) async fn prune_usage_rollup(&self, cutoff: DateTime<Utc>) -> Result<(), String> {
        let _serial = self.rollup_lock.lock().await;
        let kind = self.pool.kind();
        self.ensure_dims_current(kind).await?;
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
        for table in ["usage_hourly", "usage_hourly_dirty"] {
            sqlx::query(&format!("DELETE FROM {table} WHERE hour < ?"))
                .bind(&floor_key)
                .execute(&mut transaction)
                .await
                .map_err(|error| error.to_string())?;
        }
        set_meta(&mut transaction, kind, STATS_PRUNED_THROUGH, &floor_key).await?;
        // Reads below the floor must use the raw rows: advance the history
        // watermark to it when the walk had already reached that far. A walk
        // still above the floor keeps its watermark (the hours between are
        // not rolled yet) and stops at the floor on its way down.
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

    /// Extends the rolled coverage over every hour that holds requests below
    /// the history watermark, before the request details below `cutoff_hour`
    /// are pruned, so every pruned hour is already aggregated and the
    /// statistics survive the deletion (issue #34). One hour per write with
    /// the background pause between steps; empty hours need no row (the raw
    /// rows and the rollup both read empty for them), so a sparse old history
    /// does not pay for the hours between its requests. The watermark then
    /// drops to the lowest rolled hour so reads serve the pruned hours from
    /// the rollup. The cutoff's own hour is rolled too while it is already
    /// closed: a prune only removes its rows before the cutoff, and the roll
    /// keeps them. The open current hour is never rolled here; the keep-stats
    /// clear keeps its details.
    pub(crate) async fn roll_history_down_to(
        &self,
        cutoff_hour: DateTime<Utc>,
    ) -> Result<(), String> {
        let _serial = self.rollup_lock.lock().await;
        let kind = self.pool.kind();
        // Upgrade first: a later read must not reset the coverage this builds.
        self.ensure_dims_current(kind).await?;
        let history = match self.rollup_meta(HISTORY_THROUGH).await? {
            Some(key) => hour_of_key(&key)?,
            None => floor_hour(Utc::now()),
        };
        let hours: Vec<String> = sqlx::query(&format!(
            "SELECT DISTINCT {} AS hour FROM requests r WHERE r.created_at < ? ORDER BY hour",
            hour_expr(kind, "r.created_at")
        ))
        .bind(bound(history))
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|row| row.get::<String, _>("hour"))
        .collect();
        let mut lowest: Option<DateTime<Utc>> = None;
        for key in hours {
            let hour = hour_of_key(&key)?;
            let mut transaction = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|error| error.to_string())?;
            rollup_range(&mut transaction, kind, hour, hour + Duration::hours(1)).await?;
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
            lowest.get_or_insert(hour);
            tokio::time::sleep(ROLLUP_STEP_PAUSE).await;
        }
        if let Some(lowest) = lowest.filter(|lowest| *lowest < history) {
            let mut transaction = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|error| error.to_string())?;
            set_meta(&mut transaction, kind, HISTORY_THROUGH, &hour_key(lowest)).await?;
            // Without a forward watermark the coverage ends where the walk
            // began; the hours above it were rolled forward already.
            let rolled = sqlx::query("SELECT value FROM usage_rollup_meta WHERE key = ?")
                .bind(ROLLED_THROUGH)
                .fetch_optional(&mut transaction)
                .await
                .map_err(|error| error.to_string())?;
            if rolled.is_none() {
                set_meta(&mut transaction, kind, ROLLED_THROUGH, &hour_key(history)).await?;
            }
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
        }
        let now = floor_hour(Utc::now());
        if cutoff_hour < now {
            self.rollup_hours(kind, cutoff_hour, cutoff_hour + Duration::hours(1))
                .await?;
        }
        Ok(())
    }

    /// Discloses a details prune: the hour through which details were deleted
    /// (only ever advances) and, on the first prune, the oldest request instant
    /// frozen so `all` windows and coverage keep their start after the rows go.
    pub(crate) async fn record_details_pruned(
        &self,
        through: DateTime<Utc>,
        first_request_at: Option<&str>,
    ) -> Result<(), String> {
        let kind = self.pool.kind();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        let stored = sqlx::query("SELECT value FROM usage_rollup_meta WHERE key = ?")
            .bind(DETAILS_PRUNED_THROUGH)
            .fetch_optional(&mut transaction)
            .await
            .map_err(|error| error.to_string())?
            .map(|row| row.get::<String, _>("value"));
        let advance = match stored {
            Some(stored) => hour_of_key(&stored)? < through,
            None => true,
        };
        if advance {
            set_meta(
                &mut transaction,
                kind,
                DETAILS_PRUNED_THROUGH,
                &hour_key(through),
            )
            .await?;
        }
        if let Some(first) = first_request_at {
            let frozen = sqlx::query("SELECT value FROM usage_rollup_meta WHERE key = ?")
                .bind(FIRST_REQUEST_AT)
                .fetch_optional(&mut transaction)
                .await
                .map_err(|error| error.to_string())?;
            if frozen.is_none() {
                set_meta(&mut transaction, kind, FIRST_REQUEST_AT, first).await?;
            }
        }
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())
    }

    /// One background pass (see [`Self::maintain_usage_rollup`]): `true`
    /// when it aggregated something and the next pass should follow at once.
    pub async fn maintain_usage_rollup_step(&self) -> Result<bool, String> {
        let _serial = self.rollup_lock.lock().await;
        let kind = self.pool.kind();
        self.ensure_dims_current(kind).await?;
        let current = floor_hour(Utc::now());
        // A gateway that ran the history walk before the forward watermark
        // existed resumes rolling from where the walk reached.
        let history_stored = self.rollup_meta(HISTORY_THROUGH).await?;
        let rolled_at = hour_of_key(
            &self
                .rollup_meta(ROLLED_THROUGH)
                .await?
                .or_else(|| history_stored.clone())
                .unwrap_or_else(|| hour_key(current)),
        )?;
        // Closed hours the reads did not maintain themselves: one forward
        // step of short per-hour writes.
        if rolled_at < current {
            let to = (rolled_at + FORWARD_STEP).min(current);
            self.rollup_hours(kind, rolled_at, to).await?;
            self.set_meta(ROLLED_THROUGH, &hour_key(to)).await?;
            return Ok(true);
        }
        // History below `history_through`. The walk never re-rolls below the
        // stats-retention floor: those hours were trimmed on purpose and the
        // raw rows (still retained longer) serve reads below the watermark.
        let first =
            match sqlx::query_scalar::<_, Option<String>>("SELECT MIN(created_at) FROM requests")
                .fetch_one(&self.pool)
                .await
                .map_err(|error| error.to_string())?
            {
                Some(first) => parse_bound(&first).map(floor_hour)?,
                None => return Ok(false),
            };
        let first = match self.rollup_meta(STATS_PRUNED_THROUGH).await? {
            Some(floor) => first.max(hour_of_key(&floor)?),
            None => first,
        };
        // The walk starts at the hour it began: from there the closed hours
        // are rolled forward.
        let first_walk = history_stored.is_none();
        let history_at = hour_of_key(&history_stored.unwrap_or_else(|| hour_key(rolled_at)))?;
        if history_at <= first {
            return Ok(false);
        }
        // The newest hour not yet walked, alone: its rows and the watermark
        // below it commit together, and the step ends with the pause before
        // the next hour starts. `history_at` and `first` are both hour
        // floors, so the hour never reaches below `first`.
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

    /// Re-aggregates the closed hours in `hours` that lie inside the rolled
    /// coverage, after history rows of one group were rewritten in place (a
    /// key or channel removal detaches its rows): the rollup keeps each
    /// hour's rows until something rolls the hour again.
    pub(crate) async fn refresh_rollup_hours(
        &self,
        hours: &std::collections::BTreeSet<DateTime<Utc>>,
    ) -> Result<(), String> {
        if hours.is_empty() {
            return Ok(());
        }
        // Each detach batch persisted its hours, so a read can repair them
        // if the background task holds the lock too long.
        let Ok(_serial) = tokio::time::timeout(ROLLUP_LOCK_WAIT, self.rollup_lock.lock()).await
        else {
            return Ok(());
        };
        let after = match self.rollup_meta(ROLLED_THROUGH).await? {
            Some(key) => hour_of_key(&key)?,
            None => return Ok(()),
        };
        let history = match self.rollup_meta(HISTORY_THROUGH).await? {
            Some(key) => hour_of_key(&key)?,
            None => return Ok(()),
        };
        if history >= after {
            return Ok(());
        }
        let kind = self.pool.kind();
        for hour in hours {
            if *hour < history || *hour + Duration::hours(1) > after {
                continue;
            }
            let mut transaction = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|error| error.to_string())?;
            rollup_range(&mut transaction, kind, *hour, *hour + Duration::hours(1)).await?;
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Aggregates in the background, one short write at a time with a pause
    /// between two steps: the history below `history_through` (until the
    /// first request, so no read pays for it), one hour per step, and the
    /// closed hours since `rolled_through` (so a read after a quiet period
    /// finds them rolled).
    /// Starts after [`ROLLUP_START_DELAY`] so first-run setup and the first
    /// logins never race its writes. Runs until the process stops; a failing
    /// step is logged and retried on the next pass.
    pub async fn maintain_usage_rollup(&self) {
        tokio::time::sleep(ROLLUP_START_DELAY).await;
        loop {
            match self.maintain_usage_rollup_step().await {
                Ok(true) => {
                    // Let inference writes through before the next step.
                    tokio::time::sleep(ROLLUP_STEP_PAUSE).await;
                }
                Ok(false) => tokio::time::sleep(MAINTAIN_PAUSE).await,
                Err(error) => {
                    eprintln!("usage rollup maintenance: {error}");
                    tokio::time::sleep(MAINTAIN_PAUSE).await;
                }
            }
        }
    }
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

/// Empties the rollup tables inside a transaction that replaces or clears the
/// request rows. The watermarks and the prune disclosures go with them (the
/// details are gone or came back); `dims_version` stays so the upgrade does
/// not run again.
pub(crate) async fn clear_usage_rollup(
    transaction: &mut DatabaseTransaction<'_>,
) -> Result<(), String> {
    for table in ["usage_hourly", "usage_hourly_dirty"] {
        sqlx::query(&format!("DELETE FROM {table}"))
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
    }
    sqlx::query("DELETE FROM usage_rollup_meta WHERE key != ?")
        .bind(DIMS_VERSION)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[cfg(test)]
mod detach_tests {
    use super::*;

    async fn rolled_request() -> (tempfile::TempDir, Store, DateTime<Utc>) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("detach.db"))
            .await
            .unwrap();
        let hour = floor_hour(Utc::now()) - Duration::hours(2);
        sqlx::query("INSERT INTO client_keys (id, token_hash, name, models, token_limit, max_amount_micros, rpm, tpm) VALUES (11, '', 'client', '[]', 0, 0, 0, 0)")
            .execute(&store.pool).await.unwrap();
        sqlx::query("INSERT INTO providers (id, name, protocol, endpoint) VALUES (22, 'channel', 'openai', '')")
            .execute(&store.pool).await.unwrap();
        sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES ('r', 11, 'openai', 'm', 'success', ?)")
            .bind(bound(hour)).execute(&store.pool).await.unwrap();
        sqlx::query("INSERT INTO attempts (request_id, provider_id, model, status, created_at) VALUES ('r', 22, 'm', 'success', ?)")
            .bind(bound(hour)).execute(&store.pool).await.unwrap();
        while store.maintain_usage_rollup_step().await.unwrap() {}
        (directory, store, hour)
    }

    async fn assert_groups(
        store: &Store,
        hour: DateTime<Utc>,
        dimensions: &[&'static str],
        expected: &str,
    ) {
        let rows = store
            .rollup_window(
                dimensions,
                Some(&bound(hour)),
                Some(&bound(hour + Duration::hours(1))),
                Bucket::None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(rows.len(), dimensions.len());
        for dimension in dimensions {
            let row = rows.iter().find(|row| row.dimension == *dimension).unwrap();
            assert_eq!(row.group, expected, "{dimension}");
        }
    }

    #[tokio::test]
    async fn detach_key_survives_a_rollup_lock_timeout() {
        let (_directory, store, hour) = rolled_request().await;
        assert_groups(&store, hour, &[KEY], "11").await;
        let lock = store.rollup_lock.lock().await;
        assert!(store.delete_client_key(11).await.unwrap());
        drop(lock);
        assert_groups(&store, hour, &[KEY], "").await;
    }

    #[tokio::test]
    async fn detach_provider_survives_a_rollup_lock_timeout() {
        let (_directory, store, hour) = rolled_request().await;
        let dimensions = &[PROVIDER, SERVED_PROVIDER_DIM];
        assert_groups(&store, hour, dimensions, "22").await;
        let lock = store.rollup_lock.lock().await;
        assert!(store.delete_provider(22).await.unwrap());
        drop(lock);
        assert_groups(&store, hour, dimensions, "").await;
    }

    #[tokio::test]
    async fn detach_refresh_only_clears_settled_hours() {
        let (_directory, store, hour) = rolled_request().await;
        let dirty = || async {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM usage_hourly_dirty WHERE hour = ?")
                .bind(hour_key(hour))
                .fetch_one(&store.pool)
                .await
                .unwrap()
        };
        assert!(store.delete_client_key(11).await.unwrap());
        assert_eq!(dirty().await, 0);
        sqlx::query("INSERT INTO requests (id, protocol, model, status, created_at) VALUES ('open', 'openai', 'm', 'pending', ?)")
            .bind(bound(hour)).execute(&store.pool).await.unwrap();
        assert!(store.delete_provider(22).await.unwrap());
        assert_eq!(dirty().await, 1);
        store
            .finish_request("open", "success", 1, 1, 1)
            .await
            .unwrap();
        assert_groups(&store, hour, &[PROVIDER, SERVED_PROVIDER_DIM], "").await;
        assert_eq!(dirty().await, 0);
    }
}
