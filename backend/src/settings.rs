use crate::Store;
use crate::database::DatabaseKind;
use chrono::{DateTime, Datelike, Duration, NaiveDate, TimeZone, Utc};
use serde_json::Value;
use sqlx::Row;
/// (key, inclusive maximum); minimum is always 1. `max_attempts` is validated
/// separately because 0 is legal there (unlimited retries).
const NUMERIC_SETTINGS: &[(&str, u64)] = &[
    ("connect_timeout_seconds", 60),
    ("first_byte_timeout_seconds", 600),
    ("stream_idle_timeout_seconds", 600),
    ("retry_after_cap_seconds", 60),
];
/// Analytics/usage periods share one window contract: `[from, to)` UTC
/// boundaries in the SAME `CUTOFF_FORMAT` shape `requests.created_at` uses, so
/// the SQL predicates are plain lexicographic comparisons against bound
/// values. `bucket_seconds` is the bucket size shared by both `analytics.series`
/// and `usage/series` (hourly for spans ≤ 24 hours, daily otherwise);
/// `previous` is the immediately preceding comparison window — the equal
/// length span for sliding/custom windows, the same calendar segment before
/// it for calendar periods (`today` compares against yesterday, not against
/// the elapsed hours so far). `all` has neither bounds nor a previous window.
pub(crate) struct PeriodWindow {
    pub from: Option<String>,
    pub to: Option<String>,
    pub previous: Option<(String, String)>,
    pub bucket_seconds: i64,
}
fn cutoff(time: DateTime<Utc>) -> String {
    // Round UP to the next whole second: `begin_request` writes fractional
    // RFC3339 (`…31.123+00:00`), which sorts AFTER a same-second whole
    // cutoff; a truncated `to` bound would drop every fresh row.
    let rounded = if time.timestamp_subsec_nanos() > 0 {
        time + Duration::seconds(1)
    } else {
        time
    };
    rounded.format(CUTOFF_FORMAT).to_string()
}
/// Lower (`>=`) bounds truncate to the whole second instead: flooring keeps
/// every fractional row of the bound's own second inside the window, and a
/// sub-second custom span never collapses to `from == to` (an empty window).
/// Adjacent windows share the same floored instant, so no gap or overlap.
fn cutoff_floor(time: DateTime<Utc>) -> String {
    time.format(CUTOFF_FORMAT).to_string()
}
/// UTC midnight of `time`'s day.
fn day_start(time: DateTime<Utc>) -> DateTime<Utc> {
    Utc.from_utc_datetime(&time.date_naive().and_hms_opt(0, 0, 0).unwrap())
}
/// The first day of `time`'s month.
fn month_start(date: NaiveDate) -> NaiveDate {
    NaiveDate::from_ymd_opt(date.year(), date.month(), 1).unwrap()
}
/// The first day of the month before `date`'s month.
fn previous_month_start(date: NaiveDate) -> NaiveDate {
    if date.month() == 1 {
        NaiveDate::from_ymd_opt(date.year() - 1, 12, 1).unwrap()
    } else {
        NaiveDate::from_ymd_opt(date.year(), date.month() - 1, 1).unwrap()
    }
}
fn at_midnight(date: NaiveDate) -> DateTime<Utc> {
    Utc.from_utc_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
}
/// Sliding window ending now, with the preceding equal-length comparison span.
fn sliding(now: DateTime<Utc>, span: Duration, bucket_seconds: i64) -> PeriodWindow {
    let from = now - span;
    PeriodWindow {
        from: Some(cutoff_floor(from)),
        to: Some(cutoff(now)),
        previous: Some((cutoff_floor(from - span), cutoff_floor(from))),
        bucket_seconds,
    }
}
/// Bounded calendar/custom window `[from, to)` with an explicit comparison span.
fn bounded(
    from: DateTime<Utc>,
    to: DateTime<Utc>,
    previous: Option<(DateTime<Utc>, DateTime<Utc>)>,
) -> PeriodWindow {
    let hourly = to - from <= Duration::hours(24);
    PeriodWindow {
        from: Some(cutoff_floor(from)),
        to: Some(cutoff(to)),
        previous: previous.map(|(a, b)| (cutoff_floor(a), cutoff_floor(b))),
        bucket_seconds: if hourly { 3600 } else { 86400 },
    }
}
pub(crate) fn period_window(
    period: &str,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<PeriodWindow, String> {
    let now = Utc::now();
    if period == "custom" {
        let (from, to) = match (from, to) {
            (Some(from), Some(to)) => (from, to),
            _ => return Err("custom period requires from and to".into()),
        };
        let parse = |raw: &str| {
            DateTime::parse_from_rfc3339(raw)
                .map(|time| time.with_timezone(&Utc))
                .map_err(|_| "from and to must be ISO 8601 timestamps".to_string())
        };
        let from = parse(from)?;
        let to = parse(to)?;
        if to <= from {
            return Err("to must be after from".into());
        }
        let span = to - from;
        if span > Duration::days(366) {
            return Err("custom period span must not exceed 366 days".into());
        }
        return Ok(bounded(from, to, Some((from - span, from))));
    }
    if from.is_some() || to.is_some() {
        return Err("from and to require period=custom".into());
    }
    let today = day_start(now);
    match period {
        "24 hours" => Ok(sliding(now, Duration::hours(24), 3600)),
        "7 days" => Ok(sliding(now, Duration::days(7), 86400)),
        "30 days" => Ok(sliding(now, Duration::days(30), 86400)),
        "90 days" => Ok(sliding(now, Duration::days(90), 86400)),
        "today" => Ok(bounded(
            today,
            now,
            Some((today - Duration::days(1), today)),
        )),
        "yesterday" => Ok(bounded(
            today - Duration::days(1),
            today,
            Some((today - Duration::days(2), today - Duration::days(1))),
        )),
        "this week" => {
            // Weeks start on Monday (UTC, like every bucket key).
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            Ok(bounded(
                monday,
                now,
                Some((monday - Duration::days(7), monday)),
            ))
        }
        "last week" => {
            let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
            Ok(bounded(
                monday - Duration::days(7),
                monday,
                Some((monday - Duration::days(14), monday - Duration::days(7))),
            ))
        }
        "this month" => {
            let first = at_midnight(month_start(now.date_naive()));
            Ok(bounded(
                first,
                now,
                Some((at_midnight(previous_month_start(now.date_naive())), first)),
            ))
        }
        "last month" => {
            let first = month_start(now.date_naive());
            let previous = previous_month_start(now.date_naive());
            Ok(bounded(
                at_midnight(previous),
                at_midnight(first),
                Some((
                    at_midnight(previous_month_start(previous)),
                    at_midnight(previous),
                )),
            ))
        }
        "all" => Ok(PeriodWindow {
            from: None,
            to: None,
            previous: None,
            bucket_seconds: 86400,
        }),
        _ => Err("unsupported analytics period".into()),
    }
}
/// Time predicates over one `created_at`-shaped column, with the bound values
/// in bind order. Both bounds use `CUTOFF_FORMAT` strings (see `PeriodWindow`).
fn window_predicates(window: &PeriodWindow, column: &str) -> (Vec<String>, Vec<String>) {
    let mut predicates = Vec::new();
    let mut binds = Vec::new();
    if let Some(from) = &window.from {
        predicates.push(format!("{column} >= ?"));
        binds.push(from.clone());
    }
    if let Some(to) = &window.to {
        predicates.push(format!("{column} < ?"));
        binds.push(to.clone());
    }
    (predicates, binds)
}
/// `WHERE` clause for a predicate list (empty when unbounded/unfiltered).
fn where_clause(predicates: &[String]) -> String {
    if predicates.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", predicates.join(" AND "))
    }
}
/// ` AND …` continuation appended after an existing `WHERE` condition.
fn and_clause(predicates: &[String]) -> String {
    if predicates.is_empty() {
        String::new()
    } else {
        format!(" AND {}", predicates.join(" AND "))
    }
}
/// Fixed predicates first, then the window/key predicates, in bind order.
fn concat_predicates(fixed: &[&str], rest: &[String]) -> Vec<String> {
    fixed
        .iter()
        .map(|predicate| predicate.to_string())
        .chain(rest.iter().cloned())
        .collect()
}
/// Binds the window/key values in order. Cutoffs bind as `CUTOFF_FORMAT`
/// text; numeric ids MUST bind as integers — SQLite applies column affinity
/// to the column side only, so a TEXT bind against `client_key_id INTEGER`
/// would compare `3 = '3'` as false and silently zero every key filter.
fn bind_strings<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>>,
    values: &'q [String],
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>> {
    for value in values {
        match value.parse::<i64>() {
            Ok(number) => query = query.bind(number),
            Err(_) => query = query.bind(value),
        }
    }
    query
}
/// Portable hour/day bucket key for an RFC3339 `created_at` TEXT column.
/// chrono's `to_rfc3339` always starts with `YYYY-MM-DDTHH:MM:SS`, so a
/// prefix plus a fixed suffix yields EXACTLY the keys `strftime` produced
/// (`%Y-%m-%dT%H:00:00Z` / `%Y-%m-%dT00:00:00Z`) without any per-driver
/// date parsing. `||` is concatenation on SQLite and PostgreSQL; MySQL needs
/// `CONCAT` (`||` is logical OR there unless PIPES_AS_CONCAT is set).
fn bucket_key(kind: DatabaseKind, column: &str, bucket_seconds: i64) -> String {
    let (prefix_len, suffix) = if bucket_seconds == 3600 {
        (13, ":00:00Z")
    } else {
        (10, "T00:00:00Z")
    };
    match kind {
        DatabaseKind::MySql => format!("CONCAT(SUBSTR({column}, 1, {prefix_len}), '{suffix}')"),
        DatabaseKind::Sqlite | DatabaseKind::Postgres => {
            format!("SUBSTR({column}, 1, {prefix_len}) || '{suffix}'")
        }
    }
}
/// `SUM(...)` aggregate guaranteed to decode as `i64`. MySQL widens integer
/// sums to DECIMAL and PostgreSQL sums a `BIGINT` column to NUMERIC; sqlx's
/// Any driver cannot decode either binary format into `i64`, so non-SQLite
/// dialects pin the result back to an integer. SQLite's sum stays untouched.
fn int_sum(kind: DatabaseKind, expression: &str) -> String {
    match kind {
        DatabaseKind::Sqlite => format!("COALESCE(SUM({expression}), 0)"),
        DatabaseKind::Postgres => format!("CAST(COALESCE(SUM({expression}), 0) AS BIGINT)"),
        DatabaseKind::MySql => format!("CAST(COALESCE(SUM({expression}), 0) AS SIGNED)"),
    }
}
/// `AVG(...)` aggregate guaranteed to decode as `f64`. PostgreSQL averages
/// integers into NUMERIC and MySQL into DECIMAL; sqlx's Any driver cannot
/// decode either into `f64`, so non-SQLite dialects cast to a double.
fn avg_f64(kind: DatabaseKind, expression: &str) -> String {
    match kind {
        DatabaseKind::Sqlite => format!("AVG({expression})"),
        DatabaseKind::Postgres => format!("CAST(AVG({expression}) AS DOUBLE PRECISION)"),
        DatabaseKind::MySql => format!("CAST(AVG({expression}) AS DOUBLE)"),
    }
}
/// The `window` echo every period-scoped response carries so the console reads
/// the actual boundaries instead of re-deriving them from the period string.
fn window_json(window: &PeriodWindow) -> serde_json::Value {
    serde_json::json!({
        "from": window.from,
        "to": window.to,
        "bucket_seconds": window.bucket_seconds,
    })
}
/// The serving attempt's provider/model, resolved once per request row.
pub(crate) const SERVED_PROVIDER: &str = "(SELECT a.provider_id FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
pub(crate) const SERVED_MODEL: &str = "(SELECT a.model FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
/// Whether the request reached a serving upstream attempt. A hard-deleted
/// provider keeps its attempt row but clears `provider_id`, so `SERVED_PROVIDER`
/// alone cannot tell deleted-channel history from a request that never selected
/// a channel (or one that only carries a request-level diagnostic).
pub(crate) const SERVED_ATTEMPT: &str = "EXISTS (SELECT 1 FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming'))";
/// The request-level row written when the configured attempt budget stops the
/// walk has a NULL provider on purpose: it is a budget diagnostic, not a real
/// channel attempt, even though both now share the NULL `provider_id` group.
/// Real attempt errors start with the failing stage or upstream status, never
/// with this message.
pub(crate) const BUDGET_DIAGNOSTIC_PREFIX: &str = "attempt budget exhausted";
/// In-flight requests (`pending`/`routing`) carry zero accounting and a
/// `streaming` attempt placeholder. Usage, provider health and the live lanes
/// exclude them entirely (`NOT_IN_FLIGHT`); analytics totals keep counting
/// them as arrivals (a live card is a real request), but their zero latency
/// never enters a mean and they stay unpriced until the terminal outcome.
pub(crate) const NOT_IN_FLIGHT: &str = "r.status NOT IN ('pending', 'routing')";
/// `requests.created_at` is stored as chrono RFC3339 (`…T…+00:00`). Window
/// cutoffs must use the SAME shape: `datetime('now', ?)` yields a
/// space-separated string, and `'T' > ' '` makes every same-day row compare
/// greater than ANY such cutoff — a 60-second window would silently admit the
/// whole UTC day. With matching formats the lexicographic order IS the time
/// order.
pub(crate) const CUTOFF_FORMAT: &str = "%Y-%m-%dT%H:%M:%S+00:00";
/// Identity expression, row filter and label key for one usage dimension.
/// Grouping is by identity, never by display name: `client_keys.name` has no
/// unique constraint, so two keys named alike stay two billing subjects.
pub(crate) fn usage_group(group_by: &str) -> Result<(String, String, &'static str), String> {
    match group_by {
        "key" => Ok((
            "r.client_key_id".to_string(),
            format!("r.status != 'cancelled' AND {NOT_IN_FLIGHT}"),
            "key",
        )),
        "route" => Ok((
            "r.route".to_string(),
            format!(
                "r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND r.route IS NOT NULL AND r.route != ''"
            ),
            "route",
        )),
        // `SERVED_PROVIDER` is NULL both for a provider that was hard-deleted
        // (the attempt row survives with its provider_id cleared) and for a
        // request with no serving attempt. Require the real serving attempt so
        // deleted-channel history stays in the NULL "(deleted provider)" group
        // while never-selected / diagnostic-only requests stay out.
        "provider" => Ok((
            SERVED_PROVIDER.to_string(),
            format!("r.status = 'success' AND {SERVED_ATTEMPT}"),
            "provider",
        )),
        "model" => Ok((
            format!("COALESCE(NULLIF(r.model, ''), {SERVED_MODEL})"),
            format!(
                "r.status = 'success' AND COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') != ''"
            ),
            "model",
        )),
        // The upstream name actually served (after rewriting/failover), never
        // the client-requested alias. Failed requests have no serving attempt
        // and stay out of this dimension, like `model`/`provider`.
        "upstream_model" => Ok((
            SERVED_MODEL.to_string(),
            format!("r.status = 'success' AND COALESCE({SERVED_MODEL}, '') != ''"),
            "upstream_model",
        )),
        "client" => Ok((
            "COALESCE(r.user_agent, '')".to_string(),
            format!("r.status != 'cancelled' AND {NOT_IN_FLIGHT}"),
            "client",
        )),
        _ => Err("group_by must be key, route, provider, model, upstream_model or client".into()),
    }
}
impl Store {
    pub(crate) async fn normalization_settings(
        tx: &mut crate::database::DatabaseTransaction<'_>,
    ) -> Result<std::collections::HashMap<String, Value>, String> {
        let rows = sqlx::query("SELECT key, value FROM workspace_settings WHERE key IN (?, ?, ?)")
            .bind(crate::normalize::PREFIXES_KEY)
            .bind(crate::normalize::SUFFIXES_KEY)
            .bind(crate::normalize::MAPPINGS_KEY)
            .fetch_all(tx)
            .await
            .map_err(|e| e.to_string())?;
        let mut settings = std::collections::HashMap::new();
        for row in rows {
            settings.insert(
                row.get::<String, _>("key"),
                serde_json::from_str::<Value>(row.get("value")).map_err(|e| e.to_string())?,
            );
        }
        Ok(settings)
    }

    pub async fn set_setting(&self, key: &str, value: &Value) -> Result<(), String> {
        self.set_settings_batch(&std::collections::HashMap::from([(
            key.to_string(),
            value.clone(),
        )]))
        .await
    }
    /// Validates and writes a whole settings PATCH under one write lock.
    /// Cross-key normalization rules use the latest committed values, merged
    /// with the entire batch; intermediate single-key states never escape.
    pub async fn set_settings_batch(
        &self,
        entries: &std::collections::HashMap<String, Value>,
    ) -> Result<(), String> {
        for (key, value) in entries {
            Self::validate_setting(key, value)?;
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        if entries
            .keys()
            .any(|key| crate::normalize::is_normalize_key(key))
        {
            let mut merged = Self::normalization_settings(&mut tx).await?;
            for (key, value) in entries {
                if crate::normalize::is_normalize_key(key) {
                    merged.insert(key.clone(), value.clone());
                }
            }
            crate::normalize::validate(&crate::normalize::rules_from_settings(&merged)?)?;
        }
        for (key, value) in entries {
            sqlx::query("INSERT INTO workspace_settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value")
                .bind(key)
                .bind(value.to_string())
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Per-key value contract shared by `set_setting` and `set_settings_batch`.
    /// Cross-key normalization is checked by `set_settings_batch` after taking
    /// the transaction's write lock and merging the final candidate set.
    fn validate_setting(key: &str, value: &Value) -> Result<(), String> {
        if ![
            "connect_timeout_seconds",
            "first_byte_timeout_seconds",
            "stream_idle_timeout_seconds",
            "max_attempts",
            "retry_after_cap_seconds",
            "provider_monitor_interval_seconds",
            "provider_monitor_timeout_seconds",
            "provider_monitor_failure_threshold",
            "provider_monitor_recovery_threshold",
            "provider_monitor_exempt_status_codes",
            "privacy_enabled",
            "privacy_action",
            "privacy_restore",
            "privacy_kinds",
            "privacy_allowlist",
            "privacy_custom_rules",
            "log_bodies",
            "retry_empty_stream",
            "anthropic_fake_stream",
            "normalize_text_tool_calls",
            "body_retention_days",
            "model_normalize_router_prefixes",
            "model_normalize_functional_suffixes",
            "model_normalize_explicit_mappings",
            "ai_pool_enabled",
            "mcp_server_enabled",
            "proxy_pool_enabled",
            "require_totp_for_key_copy",
            "sing_box_path",
            "workspace_name",
            "gateway_deployment",
            "gateway_protocol",
            "gateway_host",
            "gateway_port",
        ]
        .contains(&key)
        {
            return Err("unsupported workspace setting".into());
        }
        crate::privacy::validate_setting(key, value)?;
        // Range contract shared with snapshot::bounded_seconds so a persisted
        // value can never disagree with what the runtime would accept.
        if let Some((_, max)) = NUMERIC_SETTINGS.iter().find(|(name, _)| *name == key) {
            match value.as_u64() {
                Some(number) if (1..=*max).contains(&number) => {}
                _ => return Err(format!("{key} must be an integer between 1 and {max}")),
            }
        }
        // 0 = unlimited: the failover loop walks every candidate in rounds
        // until one succeeds. Range contract shared with snapshot.rs.
        if key == "max_attempts" {
            match value.as_u64() {
                Some(number) if number <= 64 => {}
                _ => {
                    return Err(
                        "max_attempts must be an integer between 0 and 64 (0 = unlimited)".into(),
                    );
                }
            }
        }
        // Retention also allows 0: keep forever.
        if key == "body_retention_days" {
            match value.as_u64() {
                Some(number) if number <= 3650 => {}
                _ => return Err("body_retention_days must be an integer between 0 and 3650".into()),
            }
        }
        let monitor_range = match key {
            "provider_monitor_interval_seconds" => Some((5, 86_400)),
            "provider_monitor_timeout_seconds" => Some((1, 120)),
            "provider_monitor_failure_threshold" | "provider_monitor_recovery_threshold" => {
                Some((1, 10))
            }
            _ => None,
        };
        if let Some((minimum, maximum)) = monitor_range {
            match value.as_u64() {
                Some(number) if (minimum..=maximum).contains(&number) => {}
                _ => {
                    return Err(format!(
                        "{key} must be an integer between {minimum} and {maximum}"
                    ));
                }
            }
        }
        if key == "provider_monitor_exempt_status_codes" {
            let Some(codes) = value.as_array() else {
                return Err("provider_monitor_exempt_status_codes must be an array".into());
            };
            if codes.iter().any(|code| {
                !code
                    .as_u64()
                    .is_some_and(|number| (100..=599).contains(&number))
            }) {
                return Err(
                    "provider_monitor_exempt_status_codes must contain HTTP codes between 100 and 599".into(),
                );
            }
        }
        // The MCP switch is a plain boolean: a string like "false" must never be
        // read back as truthy by the server-side check.
        if matches!(
            key,
            "mcp_server_enabled"
                | "retry_empty_stream"
                | "anthropic_fake_stream"
                | "normalize_text_tool_calls"
                | "require_totp_for_key_copy"
        ) && !value.is_boolean()
        {
            return Err(format!("{key} must be a boolean"));
        }
        if key == "proxy_pool_enabled" && !value.is_boolean() {
            return Err("proxy_pool_enabled must be a boolean".into());
        }
        // sing_box_path is an optional local executable path (empty = auto
        // download into the data directory); it must be a string, never a
        // number/boolean that would stringify into a bogus path.
        if key == "sing_box_path" && !value.is_string() {
            return Err("sing_box_path must be a string".into());
        }
        Ok(())
    }
    pub async fn settings(&self) -> Result<std::collections::HashMap<String, Value>, String> {
        let rows = sqlx::query("SELECT key, value FROM workspace_settings")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.get::<String, _>("key"),
                    serde_json::from_str(&row.get::<String, _>("value"))
                        .map_err(|e| e.to_string())?,
                ))
            })
            .collect()
    }
    /// Whether the built-in MCP server accepts requests. Absent setting = on;
    /// per-key grants are still required, so a global off only adds a gate.
    pub async fn mcp_server_enabled(&self) -> Result<bool, String> {
        Ok(self
            .settings()
            .await?
            .get("mcp_server_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    }

    /// Whether copying a stored client-key secret requires the administrator's
    /// current TOTP code. Absent setting means enabled to preserve the secure
    /// behavior introduced with copyable client keys.
    pub async fn require_totp_for_key_copy(&self) -> Result<bool, String> {
        Ok(self
            .settings()
            .await?
            .get("require_totp_for_key_copy")
            .and_then(Value::as_bool)
            .unwrap_or(true))
    }
    /// Window aggregates for the console dashboard. `key_id` scopes every
    /// aggregate to one client key (cancelled requests stay counted, exactly
    /// like the unfiltered totals); `None` aggregates every key.
    pub async fn analytics_for(
        &self,
        period: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        let window = period_window(period, from, to)?;
        let (time_predicates, time_binds) = window_predicates(&window, "r.created_at");
        let mut predicates = time_predicates;
        let mut binds = time_binds;
        if let Some(key_id) = key_id {
            predicates.push("r.client_key_id = ?".to_string());
            binds.push(key_id.to_string());
        }
        // `latency_ms` averages every TERMINAL request (failed/cancelled
        // included; in-flight rows carry a placeholder 0 that would drag the
        // mean down); `successful_latency_ms` is the success-only mean.
        // Coverage follows the recorded settlement, never today's catalog.
        // PostgreSQL cannot sum booleans and MySQL widens integer sums, so the
        // boolean aggregates are explicit CASE expressions and every integer
        // sum is pinned by `int_sum`; `avg_f64` pins the means for the same
        // sqlx Any decoding reason.
        let kind = self.pool.kind();
        let bucket = bucket_key(kind, "r.created_at", window.bucket_seconds);
        let sum = |expression: &str| int_sum(kind, expression);
        let avg = |expression: &str| avg_f64(kind, expression);
        let success = "CASE WHEN r.status = 'success' THEN 1 ELSE 0 END";
        // The totals split arrivals into the categories the console shows:
        // in-flight rows (`pending`/`routing`), cancelled requests, terminal
        // failures (every other non-success terminal status), and successes.
        let failed = "CASE WHEN r.status NOT IN ('success', 'cancelled', 'pending', 'routing') THEN 1 ELSE 0 END";
        let cancelled = "CASE WHEN r.status = 'cancelled' THEN 1 ELSE 0 END";
        let in_flight = "CASE WHEN r.status IN ('pending', 'routing') THEN 1 ELSE 0 END";
        // Provider success rates read the ATTEMPT status: an attempt that
        // failed on one channel and succeeded on another credits only the
        // channel that actually succeeded.
        let successful_attempt = "CASE WHEN a.status = 'success' THEN 1 ELSE 0 END";
        let priced_exists = crate::quota::PRICED_EXISTS;
        let totals_measures = format!(
            "COUNT(*) requests, {input_tokens} input_tokens, {output_tokens} output_tokens, {cost_micros} cost_micros, {successful} successful, {failed} failed, {cancelled} cancelled, {in_flight} in_flight, COALESCE({latency_ms}, 0.0) latency_ms, COALESCE({successful_latency_ms}, 0.0) successful_latency_ms, {priced_requests} priced_requests, {unpriced_requests} unpriced_requests",
            input_tokens = sum("r.input_tokens"),
            output_tokens = sum("r.output_tokens"),
            cost_micros = sum("r.cost_micros"),
            successful = sum(success),
            failed = sum(failed),
            cancelled = sum(cancelled),
            in_flight = sum(in_flight),
            latency_ms = avg(&format!("CASE WHEN {NOT_IN_FLIGHT} THEN r.latency_ms END")),
            successful_latency_ms = avg("CASE WHEN r.status = 'success' THEN r.latency_ms END"),
            priced_requests = sum(&format!("CASE WHEN {priced_exists} THEN 1 ELSE 0 END")),
            unpriced_requests = sum(&format!(
                "CASE WHEN NOT ({priced_exists}) THEN 1 ELSE 0 END"
            )),
        );
        let totals_sql = format!(
            "SELECT {totals_measures} FROM requests r{}",
            where_clause(&predicates)
        );
        let series_sql = format!(
            "SELECT {bucket} time, COUNT(*) requests, {successful} successful, {cost_micros} cost_micros, {tokens} tokens, COALESCE({latency_ms}, 0.0) latency_ms FROM requests r{} GROUP BY time ORDER BY time",
            where_clause(&predicates),
            successful = sum(success),
            cost_micros = sum("r.cost_micros"),
            tokens = sum("r.input_tokens + r.output_tokens"),
            latency_ms = avg(&format!("CASE WHEN {NOT_IN_FLIGHT} THEN r.latency_ms END")),
        );
        // Non-Gemini inbound requests store an empty `requests.model`; resolve it to
        // the final successful attempt's upstream model. Only successful requests are
        // counted: cancelled/failed records (often with no upstream attempt at all)
        // used to collapse into one large unnamed bar in the model chart. The
        // non-empty filter is a per-row predicate (the identity precedes grouping)
        // because PostgreSQL does not resolve output aliases inside HAVING.
        let served_model = format!("COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, r.model)");
        let by_model_sql = format!(
            "SELECT {served_model} AS resolved_model, COUNT(*) requests FROM requests r WHERE r.status = 'success'{} AND {served_model} != '' GROUP BY resolved_model ORDER BY requests DESC",
            and_clause(&predicates)
        );
        // Provider health keeps failed attempts (they are the failure signal behind
        // the success-rate column) but skips cancelled requests entirely.
        // `attempts` counts attempt rows; `successful_attempts` counts attempt
        // rows whose own status is `success`; `requests` counts distinct client
        // requests that reached the provider, and `successful_requests` counts
        // those with at least one successful attempt on this channel (a
        // failover request that succeeded elsewhere is not a success here).
        // Deleted providers clear `attempts.provider_id`, so their surviving
        // attempts group under NULL (rendered as "(deleted provider)" on usage
        // surfaces). The request-level budget diagnostic also has a NULL
        // provider but is not a channel attempt; exclude it explicitly while
        // keeping every real attempt whose provider row is gone.
        let real_channel_attempt = format!(
            "(a.provider_id IS NOT NULL OR COALESCE(a.error, '') NOT LIKE '{BUDGET_DIAGNOSTIC_PREFIX}%')"
        );
        let provider_predicates = concat_predicates(
            &[
                real_channel_attempt.as_str(),
                "r.status != 'cancelled'",
                NOT_IN_FLIGHT,
            ],
            &predicates,
        );
        let by_provider_sql = format!(
            "SELECT a.provider_id, COUNT(*) attempts, COUNT(DISTINCT a.request_id) requests, COUNT(DISTINCT CASE WHEN a.status = 'success' THEN a.request_id END) successful_requests, {successful_attempts} successful_attempts, COALESCE({latency_ms}, 0.0) latency_ms FROM attempts a JOIN requests r ON r.id = a.request_id{} GROUP BY a.provider_id",
            where_clause(&provider_predicates),
            successful_attempts = sum(successful_attempt),
            latency_ms = avg("a.latency_ms"),
        );
        // Per-provider trend rows use exactly the `series` bucket keys; empty
        // buckets are omitted (the console zero-fills them client-side).
        // `successful_attempts` counts the successful attempt rows themselves,
        // so each bar carries its own true attempt success rate.
        let by_provider_series_sql = format!(
            "SELECT {bucket} time, a.provider_id, COUNT(*) attempts, {successful_attempts} successful_attempts FROM attempts a JOIN requests r ON r.id = a.request_id{} GROUP BY time, a.provider_id ORDER BY time, a.provider_id",
            where_clause(&provider_predicates),
            successful_attempts = sum(successful_attempt),
        );
        // Route performance must be aggregated over the whole window instead of the
        // newest request page, so routes whose recent traffic fell out of that page
        // still report their real totals. Direct (unrouted) requests are excluded.
        let route_predicates =
            concat_predicates(&["r.route IS NOT NULL", "r.route != ''"], &predicates);
        let by_route_sql = format!(
            "SELECT r.route, COUNT(*) requests, {successful} successful, {tokens} tokens, COALESCE({latency_ms}, 0.0) latency_ms FROM requests r{} GROUP BY r.route ORDER BY requests DESC",
            where_clause(&route_predicates),
            successful = sum(success),
            tokens = sum("r.input_tokens + r.output_tokens"),
            latency_ms = avg(&format!("CASE WHEN {NOT_IN_FLIGHT} THEN r.latency_ms END")),
        );
        let read_totals = |row: &sqlx::any::AnyRow| {
            serde_json::json!({
                "requests": row.get::<i64, _>("requests"),
                "input_tokens": row.get::<i64, _>("input_tokens"),
                "output_tokens": row.get::<i64, _>("output_tokens"),
                "cost_micros": row.get::<i64, _>("cost_micros"),
                "successful": row.get::<i64, _>("successful"),
                "failed": row.get::<i64, _>("failed"),
                "cancelled": row.get::<i64, _>("cancelled"),
                "in_flight": row.get::<i64, _>("in_flight"),
                "latency_ms": row.get::<f64, _>("latency_ms"),
                "successful_latency_ms": row.get::<f64, _>("successful_latency_ms"),
                "priced_requests": row.get::<i64, _>("priced_requests"),
                "unpriced_requests": row.get::<i64, _>("unpriced_requests"),
            })
        };
        let totals = read_totals(
            &bind_strings(sqlx::query(&totals_sql), &binds)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?,
        );
        // Period-over-period: the preceding comparison span (equal length for
        // sliding/custom windows, the previous calendar segment for calendar
        // periods). `all` has no previous window and reports null.
        let previous_totals = match &window.previous {
            Some((previous_from, previous_to)) => {
                let mut previous_predicates = vec![
                    "r.created_at >= ?".to_string(),
                    "r.created_at < ?".to_string(),
                ];
                let mut previous_binds = vec![previous_from.clone(), previous_to.clone()];
                if let Some(key_id) = key_id {
                    previous_predicates.push("r.client_key_id = ?".to_string());
                    previous_binds.push(key_id.to_string());
                }
                let sql = format!(
                    "SELECT {totals_measures} FROM requests r{}",
                    where_clause(&previous_predicates)
                );
                read_totals(
                    &bind_strings(sqlx::query(&sql), &previous_binds)
                        .fetch_one(&self.pool)
                        .await
                        .map_err(|e| e.to_string())?,
                )
            }
            None => serde_json::Value::Null,
        };
        let series = bind_strings(sqlx::query(&series_sql), &binds).fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"time":row.get::<String, _>("time"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"cost_micros":row.get::<i64, _>("cost_micros"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let by_model = bind_strings(sqlx::query(&by_model_sql), &binds).fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"model":row.get::<String, _>("resolved_model"),"requests":row.get::<i64, _>("requests")})).collect::<Vec<_>>();
        let by_provider = bind_strings(sqlx::query(&by_provider_sql), &binds).fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"provider_id":row.get::<Option<i64>, _>("provider_id"),"attempts":row.get::<i64, _>("attempts"),"requests":row.get::<i64, _>("requests"),"successful_requests":row.get::<i64, _>("successful_requests"),"successful_attempts":row.get::<i64, _>("successful_attempts"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let by_provider_series = bind_strings(sqlx::query(&by_provider_series_sql), &binds).fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"time":row.get::<String, _>("time"),"provider_id":row.get::<Option<i64>, _>("provider_id"),"attempts":row.get::<i64, _>("attempts"),"successful_attempts":row.get::<i64, _>("successful_attempts")})).collect::<Vec<_>>();
        let by_route = bind_strings(sqlx::query(&by_route_sql), &binds).fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"route":row.get::<String, _>("route"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        // Coverage is gateway-wide (never period- or key-scoped): it answers
        // "has this gateway ever served traffic" and gives the `all` window a
        // start for RPM/TPM without a second `period=all` fetch.
        let coverage = sqlx::query(
            "SELECT COUNT(*) has_requests, MIN(created_at) first_request_at, MAX(created_at) latest_request_at FROM requests",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let has_usage = coverage.get::<i64, _>("has_requests") > 0;
        let mut response = totals;
        response["previous_totals"] = previous_totals;
        response["window"] = window_json(&window);
        response["coverage"] = serde_json::json!({
            "has_usage": has_usage,
            "first_request_at": coverage.get::<Option<String>, _>("first_request_at"),
            "latest_request_at": coverage.get::<Option<String>, _>("latest_request_at"),
        });
        response["series"] = serde_json::json!(series);
        response["by_model"] = serde_json::json!(by_model);
        response["by_provider"] = serde_json::json!(by_provider);
        response["by_provider_series"] = serde_json::json!(by_provider_series);
        response["by_route"] = serde_json::json!(by_route);
        Ok(response)
    }
    /// Token/cost usage over one window, grouped by key, route, provider,
    /// model, upstream_model or client (User-Agent). Attribution is per
    /// REQUEST row: tokens and cost are counted once, never summed across
    /// attempts, and the provider is the last successful attempt's provider
    /// (the one that actually served the reply). `model`/`upstream_model`/
    /// `provider` groups count successful requests only — the same convention
    /// the console charts use; `key`/`route`/`client` groups count every
    /// non-cancelled request and report `successful` separately. `key_id`
    /// scopes every measure to one client key.
    pub async fn usage_for(
        &self,
        period: &str,
        group_by: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        let window = period_window(period, from, to)?;
        let (group_expr, group_filter, label) = usage_group(group_by)?;
        // For route/model/client the identity IS the display value; `label`
        // reads the grouping expression directly because a bare SELECT alias
        // is not resolvable inside another select-list expression in SQLite.
        let display_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')".to_string(),
            "provider" => "COALESCE(p.name, '(deleted provider)')".to_string(),
            _ => group_expr.clone(),
        };
        let (mut predicates, mut binds) = window_predicates(&window, "r.created_at");
        if let Some(key_id) = key_id {
            predicates.push("r.client_key_id = ?".to_string());
            binds.push(key_id.to_string());
        }
        let filters = and_clause(&predicates);
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        let avg = |expression: &str| avg_f64(kind, expression);
        // TTFT averages successful requests only (failed/cancelled rows carry
        // no or partial first-byte timing); `last_active` is the newest
        // request timestamp in the window.
        let measures = format!(
            "COUNT(*) requests, {successful} successful, {input_tokens} input_tokens, {output_tokens} output_tokens, {cached_tokens} cached_tokens, {reasoning_tokens} reasoning_tokens, {cost_micros} cost_micros, {avg_first_byte_ms} avg_first_byte_ms, MAX(r.created_at) last_active",
            successful = sum("CASE WHEN r.status = 'success' THEN 1 ELSE 0 END"),
            input_tokens = sum("r.input_tokens"),
            output_tokens = sum("r.output_tokens"),
            cached_tokens = sum("r.cached_tokens"),
            reasoning_tokens = sum("r.reasoning_tokens"),
            cost_micros = sum("r.cost_micros"),
            avg_first_byte_ms = avg("CASE WHEN r.status = 'success' THEN r.first_byte_ms END"),
        );
        let joins = format!(
            "FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id LEFT JOIN providers p ON p.id = {SERVED_PROVIDER}"
        );
        // The identity expression is selected under a dedicated alias and
        // grouped via that alias: SQLite resolves `GROUP BY <alias>` against a
        // same-named SOURCE COLUMN first, so the alias deliberately avoids the
        // source names (`providers.group_id` exists). PostgreSQL and MySQL
        // cannot group a display-only joined column either, so the label alias
        // joins the grouping list; identity stays the group key, so equal
        // display names never merge.
        let groups_sql = format!(
            "SELECT {group_expr} AS group_value, {display_expr} AS label, {measures} {joins} WHERE {group_filter}{filters} GROUP BY group_value, label ORDER BY requests DESC, label"
        );
        let totals_sql = format!("SELECT {measures} {joins} WHERE {group_filter}{filters}");
        let groups = bind_strings(sqlx::query(&groups_sql), &binds);
        let totals = bind_strings(sqlx::query(&totals_sql), &binds);
        let read = |row: &sqlx::any::AnyRow| {
            serde_json::json!({
                "requests": row.get::<i64, _>("requests"),
                "successful": row.get::<i64, _>("successful"),
                "input_tokens": row.get::<i64, _>("input_tokens"),
                "output_tokens": row.get::<i64, _>("output_tokens"),
                "cached_tokens": row.get::<i64, _>("cached_tokens"),
                "reasoning_tokens": row.get::<i64, _>("reasoning_tokens"),
                "cost_micros": row.get::<i64, _>("cost_micros"),
                "avg_first_byte_ms": row.get::<Option<f64>, _>("avg_first_byte_ms"),
                "last_active": row.get::<Option<String>, _>("last_active"),
            })
        };
        let mut groups = groups
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                let mut entry = read(row);
                entry[label] = serde_json::json!(row.get::<String, _>("label"));
                match group_by {
                    "key" => {
                        entry["client_key_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    "provider" => {
                        entry["provider_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    _ => {}
                }
                entry
            })
            .collect::<Vec<_>>();
        if group_by == "key" {
            // Billing cross-detail: each key row carries its called-model
            // breakdown (the client-requested name, same convention as
            // `group_by=model`), so the receipt needs one request, not two
            // flat lists. Cancelled requests stay excluded, like the row.
            let models_sql = format!(
                "SELECT r.client_key_id, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}) AS resolved_model, COUNT(*) requests, {input_tokens} input_tokens, {output_tokens} output_tokens, {cost_micros} cost_micros FROM requests r WHERE r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') != ''{filters} GROUP BY r.client_key_id, resolved_model ORDER BY requests DESC, resolved_model",
                input_tokens = sum("r.input_tokens"),
                output_tokens = sum("r.output_tokens"),
                cost_micros = sum("r.cost_micros"),
            );
            let rows = bind_strings(sqlx::query(&models_sql), &binds)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let mut by_key: std::collections::HashMap<Option<i64>, Vec<serde_json::Value>> =
                std::collections::HashMap::new();
            for row in rows {
                by_key
                    .entry(row.get::<Option<i64>, _>("client_key_id"))
                    .or_default()
                    .push(serde_json::json!({
                        "model": row.get::<String, _>("resolved_model"),
                        "requests": row.get::<i64, _>("requests"),
                        "input_tokens": row.get::<i64, _>("input_tokens"),
                        "output_tokens": row.get::<i64, _>("output_tokens"),
                        "cost_micros": row.get::<i64, _>("cost_micros"),
                    }));
            }
            for entry in &mut groups {
                let id = entry["client_key_id"].as_i64();
                entry["models"] = serde_json::json!(by_key.remove(&id).unwrap_or_default());
            }
        }
        let totals = read(
            &totals
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?,
        );
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "window": window_json(&window),
            "totals": totals,
            "groups": groups,
        }))
    }
    /// Dimension time series with exactly the `analytics.series` bucket keys
    /// (hourly for spans ≤ 24 hours, daily otherwise). Empty buckets are
    /// omitted — the console zero-fills them. Grouping reuses the `usage_for`
    /// identity expressions; `label` is display-only, `group_value` carries
    /// the id. `key_id` scopes every row to one client key.
    pub async fn usage_series(
        &self,
        period: &str,
        group_by: &str,
        from: Option<&str>,
        to: Option<&str>,
        key_id: Option<i64>,
    ) -> Result<serde_json::Value, String> {
        let window = period_window(period, from, to)?;
        let (group_expr, group_filter, label) = usage_group(group_by)?;
        let display_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')".to_string(),
            "provider" => "COALESCE(p.name, '(deleted provider)')".to_string(),
            _ => group_expr.clone(),
        };
        let (mut predicates, mut binds) = window_predicates(&window, "r.created_at");
        if let Some(key_id) = key_id {
            predicates.push("r.client_key_id = ?".to_string());
            binds.push(key_id.to_string());
        }
        let filters = and_clause(&predicates);
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        let bucket = bucket_key(kind, "r.created_at", window.bucket_seconds);
        let sql = format!(
            "SELECT {bucket} time, {group_expr} AS group_value, {display_expr} AS label, COUNT(*) requests, {input_tokens} input_tokens, {output_tokens} output_tokens, {cached_tokens} cached_tokens, {reasoning_tokens} reasoning_tokens, {cost_micros} cost_micros FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id LEFT JOIN providers p ON p.id = {SERVED_PROVIDER} WHERE {group_filter}{filters} GROUP BY time, group_value, label ORDER BY time, requests DESC, label",
            input_tokens = sum("r.input_tokens"),
            output_tokens = sum("r.output_tokens"),
            cached_tokens = sum("r.cached_tokens"),
            reasoning_tokens = sum("r.reasoning_tokens"),
            cost_micros = sum("r.cost_micros"),
        );
        let query = bind_strings(sqlx::query(&sql), &binds);
        let series = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|row| {
                let mut entry = serde_json::json!({
                    "time": row.get::<String, _>("time"),
                    "requests": row.get::<i64, _>("requests"),
                    "input_tokens": row.get::<i64, _>("input_tokens"),
                    "output_tokens": row.get::<i64, _>("output_tokens"),
                    "cached_tokens": row.get::<i64, _>("cached_tokens"),
                    "reasoning_tokens": row.get::<i64, _>("reasoning_tokens"),
                    "cost_micros": row.get::<i64, _>("cost_micros"),
                });
                entry[label] = serde_json::json!(row.get::<String, _>("label"));
                match group_by {
                    "key" => {
                        entry["client_key_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    "provider" => {
                        entry["provider_id"] =
                            serde_json::json!(row.get::<Option<i64>, _>("group_value"));
                    }
                    _ => {}
                }
                entry
            })
            .collect::<Vec<_>>();
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "window": window_json(&window),
            "series": series,
        }))
    }
    /// Live routing lane: per key/model aggregates over the last `window`
    /// seconds, read straight from the request rows (the quota minute buckets
    /// cannot split by model). `tps` is output tokens per second over the
    /// window; `cache_rate` is cached/input clamped to 1. Cancelled requests
    /// are excluded, matching the other usage surfaces.
    pub async fn usage_live(&self, window_seconds: i64) -> Result<serde_json::Value, String> {
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        // Rust-computed `[cutoff, now)` lower bound: identical to the old
        // `strftime(…, 'now', '-N seconds')` floor-to-second cutoff, without
        // the SQLite-only modifier syntax.
        let cutoff = cutoff_floor(Utc::now() - Duration::seconds(window_seconds));
        let sql = format!(
            "SELECT r.client_key_id, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') AS served_model, COUNT(*) requests, {tokens} tokens, {output_tokens} output_tokens, {input_tokens} input_tokens, {cached_tokens} cached_tokens FROM requests r WHERE r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND r.created_at >= ? GROUP BY r.client_key_id, served_model ORDER BY requests DESC",
            tokens = sum("r.input_tokens + r.output_tokens"),
            output_tokens = sum("r.output_tokens"),
            input_tokens = sum("r.input_tokens"),
            cached_tokens = sum("r.cached_tokens"),
        );
        let rows = sqlx::query(&sql)
            .bind(&cutoff)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let groups = rows
            .iter()
            .map(|row| {
                let output = row.get::<i64, _>("output_tokens");
                let input = row.get::<i64, _>("input_tokens");
                let cached = row.get::<i64, _>("cached_tokens");
                serde_json::json!({
                    "key_id": row.get::<Option<i64>, _>("client_key_id"),
                    "model": row.get::<String, _>("served_model"),
                    "requests": row.get::<i64, _>("requests"),
                    "tokens": row.get::<i64, _>("tokens"),
                    "input_tokens": input,
                    "cached_tokens": cached,
                    "tps": output as f64 / window_seconds as f64,
                    "cache_rate": if input > 0 { (cached as f64 / input as f64).min(1.0) } else { 0.0 },
                })
            })
            .collect::<Vec<_>>();
        Ok(serde_json::json!({
            "window_seconds": window_seconds,
            "groups": groups,
        }))
    }
    /// Per-request routing records for the live routing graph: every request
    /// whose END time (`created_at + latency_ms`) falls inside the last
    /// `window_seconds`, each with its full ordered attempt chain (provider,
    /// upstream key, per-hop outcome). The lower bound is the same UTC cutoff
    /// `usage_live` uses; the end-time comparison is dialect-specific (SQLite
    /// `strftime`, PostgreSQL/MySQL epoch milliseconds). Cancelled requests
    /// stay excluded like `usage_live`.
    pub async fn usage_routing(&self, window_seconds: i64) -> Result<serde_json::Value, String> {
        let kind = self.pool.kind();
        let cutoff_at = Utc::now() - Duration::seconds(window_seconds);
        let cutoff = cutoff_floor(cutoff_at);
        // The window test is on the request's END time (`created_at +
        // latency_ms`). SQLite keeps its native expression; PostgreSQL/MySQL
        // compare epoch milliseconds (the same instant, no TEXT arithmetic).
        let ends_inside_window = match kind {
            DatabaseKind::Sqlite => format!(
                "strftime('{CUTOFF_FORMAT}', r.created_at, '+' || (r.latency_ms / 1000.0) || ' seconds') >= ?"
            ),
            DatabaseKind::Postgres => {
                "EXTRACT(EPOCH FROM r.created_at::timestamptz) * 1000 + r.latency_ms >= ?".to_string()
            }
            DatabaseKind::MySql => "TIMESTAMPDIFF(SECOND, '1970-01-01 00:00:00', STR_TO_DATE(SUBSTR(r.created_at, 1, 19), '%Y-%m-%dT%H:%i:%s')) * 1000 + r.latency_ms >= ?".to_string(),
        };
        let sql = format!(
            "SELECT r.id, r.created_at, r.latency_ms, r.client_key_id, COALESCE(k.name, '(deleted key)') key_name, r.route, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') model, r.status, r.user_agent FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id WHERE r.status != 'cancelled' AND {NOT_IN_FLIGHT} AND {ends_inside_window} ORDER BY r.created_at DESC"
        );
        let query = sqlx::query(&sql);
        let query = if kind == DatabaseKind::Sqlite {
            query.bind(cutoff)
        } else {
            query.bind(cutoff_at.timestamp_millis())
        };
        let rows = query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let mut records = Vec::new();
        for row in &rows {
            let id: String = row.get("id");
            let attempts = sqlx::query(
                "SELECT provider_id, provider_key_id, status, error, latency_ms FROM attempts WHERE request_id = ? ORDER BY id",
            )
            .bind(&id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            records.push(serde_json::json!({
                "request_id": id,
                "created_at": row.get::<String, _>("created_at"),
                "latency_ms": row.get::<i64, _>("latency_ms"),
                "client_key_id": row.get::<Option<i64>, _>("client_key_id"),
                "key_name": row.get::<String, _>("key_name"),
                "route": row.get::<Option<String>, _>("route"),
                "model": row.get::<String, _>("model"),
                "status": row.get::<String, _>("status"),
                "user_agent": row.get::<Option<String>, _>("user_agent"),
                "attempts": attempts.iter().map(|attempt| serde_json::json!({
                    "provider_id": attempt.get::<Option<i64>, _>("provider_id"),
                    "provider_key_id": attempt.get::<Option<i64>, _>("provider_key_id"),
                    "status": attempt.get::<String, _>("status"),
                    "error": attempt.get::<Option<String>, _>("error"),
                    "latency_ms": attempt.get::<i64, _>("latency_ms"),
                })).collect::<Vec<_>>(),
            }));
        }
        Ok(serde_json::json!({
            "window_seconds": window_seconds,
            "records": records,
        }))
    }
    /// Per-key period usage plus the quota counters the limits are actually
    /// checked against: `token_limit` uses the all-time `quota_usage` token
    /// sum, `max_amount_micros` today's UTC day bucket, `rpm`/`tpm` the
    /// current UTC minute bucket. Keys without any rows report zeros.
    pub async fn client_key_usage(
        &self,
        period: &str,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, String> {
        let window = period_window(period, from, to)?;
        let (predicates, binds) = window_predicates(&window, "created_at");
        let filters = and_clause(&predicates);
        let kind = self.pool.kind();
        let sum = |expression: &str| int_sum(kind, expression);
        // Quota periods are written from chrono (`%Y%m%d`, `%Y%m%d%H%M`), so
        // the read side computes the same UTC keys instead of `strftime(…,
        // 'now')`; one clock read keeps every row on one instant.
        let now = Utc::now();
        let day = now.format("%Y%m%d").to_string();
        let minute_period = now.format("%Y%m%d%H%M").to_string();
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM client_keys ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let token_limit_sql = format!(
            "SELECT {} FROM quota_usage WHERE client_key_id = ?",
            int_sum(kind, "tokens")
        );
        let amount_sql = format!(
            "SELECT {} FROM quota_usage WHERE client_key_id = ? AND period = ?",
            int_sum(kind, "amount_micros")
        );
        let mut keys = Vec::new();
        for id in ids {
            let usage_sql = format!(
                "SELECT COUNT(*) requests, {successful} successful, {tokens} tokens, {cost_micros} cost_micros FROM requests WHERE status NOT IN ('pending', 'routing') AND client_key_id = ?{filters}",
                successful = sum("CASE WHEN status = 'success' THEN 1 ELSE 0 END"),
                tokens = sum("input_tokens + output_tokens"),
                cost_micros = sum("cost_micros"),
            );
            let mut usage = sqlx::query(&usage_sql).bind(id);
            for value in &binds {
                usage = usage.bind(value);
            }
            let usage = usage
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let token_limit_used: i64 = sqlx::query_scalar(&token_limit_sql)
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let amount_used_today_micros: i64 = sqlx::query_scalar(&amount_sql)
                .bind(id)
                .bind(&day)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let minute = sqlx::query(
                "SELECT COALESCE(requests, 0) requests, COALESCE(tokens, 0) tokens FROM quota_usage WHERE client_key_id = ? AND period = ?",
            )
            .bind(id)
            .bind(&minute_period)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            keys.push(serde_json::json!({
                "key_id": id,
                "requests": usage.get::<i64, _>("requests"),
                "successful": usage.get::<i64, _>("successful"),
                "tokens": usage.get::<i64, _>("tokens"),
                "cost_micros": usage.get::<i64, _>("cost_micros"),
                "token_limit_used": token_limit_used,
                "amount_used_today_micros": amount_used_today_micros,
                "rpm_used": minute.as_ref().map(|row| row.get::<i64, _>("requests")).unwrap_or(0),
                "tpm_used": minute.as_ref().map(|row| row.get::<i64, _>("tokens")).unwrap_or(0),
            }));
        }
        Ok(keys)
    }
}
