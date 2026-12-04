use crate::Store;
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
/// Analytics/usage periods share one window contract. `window` is the SQLite
/// modifier for the RFC3339 cutoff (`CUTOFF_FORMAT`); `bucket` is the strftime
/// format both `analytics.series` and `usage/series` group by; `previous` is
/// the modifier reaching the start of the preceding window of equal length
/// (`all` has no previous window).
pub(crate) fn period_window(
    period: &str,
) -> Result<(Option<&'static str>, &'static str, Option<&'static str>), String> {
    match period {
        "24 hours" => Ok((Some("-24 hours"), "%Y-%m-%dT%H:00:00Z", Some("-48 hours"))),
        "7 days" => Ok((Some("-7 days"), "%Y-%m-%dT00:00:00Z", Some("-14 days"))),
        "30 days" => Ok((Some("-30 days"), "%Y-%m-%dT00:00:00Z", Some("-60 days"))),
        "90 days" => Ok((Some("-90 days"), "%Y-%m-%dT00:00:00Z", Some("-180 days"))),
        "all" => Ok((None, "%Y-%m-%dT00:00:00Z", None)),
        _ => Err("unsupported analytics period".into()),
    }
}
/// The serving attempt's provider/model, resolved once per request row.
pub(crate) const SERVED_PROVIDER: &str = "(SELECT a.provider_id FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
pub(crate) const SERVED_MODEL: &str = "(SELECT a.model FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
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
            "r.status != 'cancelled'".to_string(),
            "key",
        )),
        "route" => Ok((
            "r.route".to_string(),
            "r.status != 'cancelled' AND r.route IS NOT NULL AND r.route != ''".to_string(),
            "route",
        )),
        "provider" => Ok((
            SERVED_PROVIDER.to_string(),
            format!("r.status = 'success' AND {SERVED_PROVIDER} IS NOT NULL"),
            "provider",
        )),
        "model" => Ok((
            format!("COALESCE(NULLIF(r.model, ''), {SERVED_MODEL})"),
            format!(
                "r.status = 'success' AND COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') != ''"
            ),
            "model",
        )),
        "client" => Ok((
            "COALESCE(r.user_agent, '')".to_string(),
            "r.status != 'cancelled'".to_string(),
            "client",
        )),
        _ => Err("group_by must be key, route, provider, model or client".into()),
    }
}
impl Store {
    pub async fn set_setting(&self, key: &str, value: &Value) -> Result<(), String> {
        if ![
            "connect_timeout_seconds",
            "first_byte_timeout_seconds",
            "stream_idle_timeout_seconds",
            "max_attempts",
            "retry_after_cap_seconds",
            "log_bodies",
            "body_retention_days",
            "model_normalize_router_prefixes",
            "model_normalize_functional_suffixes",
            "model_normalize_explicit_mappings",
            "ai_pool_enabled",
            "mcp_server_enabled",
            "proxy_pool_enabled",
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
                Some(number) if number <= 16 => {}
                _ => {
                    return Err(
                        "max_attempts must be an integer between 0 and 16 (0 = unlimited)".into(),
                    );
                }
            }
        }
        // Retention also allows 0: keep forever.
        if key == "body_retention_days" {
            match value.as_u64() {
                Some(number) if number <= 3650 => {}
                _ => {
                    return Err("body_retention_days must be an integer between 0 and 3650".into());
                }
            }
        }
        // The MCP switch is a plain boolean: a string like "false" must never be
        // read back as truthy by the server-side check.
        if key == "mcp_server_enabled" && !value.is_boolean() {
            return Err("mcp_server_enabled must be a boolean".into());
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
        sqlx::query("INSERT INTO workspace_settings (key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value").bind(key).bind(value.to_string()).execute(&self.pool).await.map_err(|e| e.to_string())?;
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
    pub async fn analytics_for(&self, period: &str) -> Result<serde_json::Value, String> {
        // `None` means no time window at all: "all" aggregates every recorded request
        // through the same day buckets, so the series/by_model/by_provider/by_route
        // shapes stay identical to the windowed periods.
        let (window, bucket, previous) = period_window(period)?;
        let time_filter = |column: &str, connector: &str| match window {
            Some(_) => format!(" {connector} {column} >= strftime('{CUTOFF_FORMAT}', 'now', ?)"),
            None => String::new(),
        };
        // `latency_ms` averages every request (including failed/cancelled);
        // `successful_latency_ms` is the success-only mean.
        let totals_measures = "COUNT(*) requests, COALESCE(SUM(input_tokens), 0) input_tokens, COALESCE(SUM(output_tokens), 0) output_tokens, COALESCE(SUM(cost_micros), 0) cost_micros, COALESCE(SUM(status = 'success'), 0) successful, COALESCE(AVG(latency_ms), 0.0) latency_ms, COALESCE(AVG(CASE WHEN status = 'success' THEN latency_ms END), 0.0) successful_latency_ms";
        let totals_sql = format!(
            "SELECT {totals_measures} FROM requests{}",
            time_filter("created_at", "WHERE")
        );
        let series_sql = format!(
            "SELECT strftime(?, created_at) time, COUNT(*) requests, COALESCE(SUM(status = 'success'), 0) successful, COALESCE(SUM(cost_micros), 0) cost_micros, COALESCE(SUM(input_tokens + output_tokens), 0) tokens, COALESCE(AVG(latency_ms), 0.0) latency_ms FROM requests{} GROUP BY time ORDER BY time",
            time_filter("created_at", "WHERE")
        );
        // Non-Gemini inbound requests store an empty `requests.model`; resolve it to
        // the final successful attempt's upstream model. Only successful requests are
        // counted: cancelled/failed records (often with no upstream attempt at all)
        // used to collapse into one large unnamed bar in the model chart.
        let by_model_sql = format!(
            "SELECT COALESCE(NULLIF(r.model, ''), (SELECT a.model FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1), r.model) AS resolved_model, COUNT(*) requests FROM requests r WHERE r.status = 'success'{} GROUP BY resolved_model HAVING resolved_model != '' ORDER BY requests DESC",
            time_filter("r.created_at", "AND")
        );
        // Provider health keeps failed attempts (they are the failure signal behind
        // the success-rate column) but skips cancelled requests entirely.
        // `attempts` counts attempt rows; `requests`/`successful_requests` count
        // distinct client requests. The attempt-level `successful` compat key was
        // dropped once the console read the split columns.
        let by_provider_sql = format!(
            "SELECT a.provider_id, COUNT(*) attempts, COUNT(DISTINCT a.request_id) requests, COUNT(DISTINCT CASE WHEN r.status = 'success' THEN a.request_id END) successful_requests, COALESCE(SUM(r.status = 'success'), 0) successful_attempts, COALESCE(AVG(a.latency_ms), 0) latency_ms FROM attempts a JOIN requests r ON r.id = a.request_id WHERE a.provider_id IS NOT NULL AND r.status != 'cancelled'{} GROUP BY a.provider_id",
            time_filter("r.created_at", "AND")
        );
        // Per-provider trend rows use exactly the `series` bucket keys; empty
        // buckets are omitted (the console zero-fills them client-side).
        let by_provider_series_sql = format!(
            "SELECT strftime(?, r.created_at) time, a.provider_id, COUNT(*) attempts FROM attempts a JOIN requests r ON r.id = a.request_id WHERE a.provider_id IS NOT NULL AND r.status != 'cancelled'{} GROUP BY time, a.provider_id ORDER BY time, a.provider_id",
            time_filter("r.created_at", "AND")
        );
        // Route performance must be aggregated over the whole window instead of the
        // newest request page, so routes whose recent traffic fell out of that page
        // still report their real totals. Direct (unrouted) requests are excluded.
        let by_route_sql = format!(
            "SELECT route, COUNT(*) requests, COALESCE(SUM(status = 'success'), 0) successful, COALESCE(SUM(input_tokens + output_tokens), 0) tokens, COALESCE(AVG(latency_ms), 0.0) latency_ms FROM requests WHERE route IS NOT NULL AND route != ''{} GROUP BY route ORDER BY requests DESC",
            time_filter("created_at", "AND")
        );
        let read_totals = |row: &sqlx::sqlite::SqliteRow| {
            serde_json::json!({
                "requests": row.get::<i64, _>("requests"),
                "input_tokens": row.get::<i64, _>("input_tokens"),
                "output_tokens": row.get::<i64, _>("output_tokens"),
                "cost_micros": row.get::<i64, _>("cost_micros"),
                "successful": row.get::<i64, _>("successful"),
                "latency_ms": row.get::<f64, _>("latency_ms"),
                "successful_latency_ms": row.get::<f64, _>("successful_latency_ms"),
            })
        };
        let mut totals = sqlx::query(&totals_sql);
        let mut series = sqlx::query(&series_sql).bind(bucket);
        let mut by_model = sqlx::query(&by_model_sql);
        let mut by_provider = sqlx::query(&by_provider_sql);
        let mut by_provider_series = sqlx::query(&by_provider_series_sql).bind(bucket);
        let mut by_route = sqlx::query(&by_route_sql);
        if let Some(window) = window {
            totals = totals.bind(window);
            series = series.bind(window);
            by_model = by_model.bind(window);
            by_provider = by_provider.bind(window);
            by_provider_series = by_provider_series.bind(window);
            by_route = by_route.bind(window);
        }
        let totals = read_totals(
            &totals
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?,
        );
        // Period-over-period: the immediately preceding window of equal length.
        // `all` has no previous window and reports null.
        let previous_totals = match (window, previous) {
            (Some(window), Some(previous)) => {
                let sql = format!(
                    "SELECT {totals_measures} FROM requests WHERE created_at >= strftime('{CUTOFF_FORMAT}', 'now', ?) AND created_at < strftime('{CUTOFF_FORMAT}', 'now', ?)"
                );
                let row = sqlx::query(&sql)
                    .bind(previous)
                    .bind(window)
                    .fetch_one(&self.pool)
                    .await
                    .map_err(|e| e.to_string())?;
                read_totals(&row)
            }
            _ => serde_json::Value::Null,
        };
        let series = series.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"time":row.get::<String, _>("time"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"cost_micros":row.get::<i64, _>("cost_micros"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let by_model = by_model.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"model":row.get::<String, _>("resolved_model"),"requests":row.get::<i64, _>("requests")})).collect::<Vec<_>>();
        let by_provider = by_provider.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"provider_id":row.get::<i64, _>("provider_id"),"attempts":row.get::<i64, _>("attempts"),"requests":row.get::<i64, _>("requests"),"successful_requests":row.get::<i64, _>("successful_requests"),"successful_attempts":row.get::<i64, _>("successful_attempts"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let by_provider_series = by_provider_series.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"time":row.get::<String, _>("time"),"provider_id":row.get::<i64, _>("provider_id"),"attempts":row.get::<i64, _>("attempts")})).collect::<Vec<_>>();
        let by_route = by_route.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"route":row.get::<String, _>("route"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let mut response = totals;
        response["previous_totals"] = previous_totals;
        response["series"] = serde_json::json!(series);
        response["by_model"] = serde_json::json!(by_model);
        response["by_provider"] = serde_json::json!(by_provider);
        response["by_provider_series"] = serde_json::json!(by_provider_series);
        response["by_route"] = serde_json::json!(by_route);
        Ok(response)
    }
    /// Token/cost usage over one window, grouped by key, route, provider,
    /// model or client (User-Agent). Attribution is per REQUEST row: tokens
    /// and cost are counted once, never summed across attempts, and the
    /// provider is the last successful attempt's provider (the one that
    /// actually served the reply). `model`/`provider` groups count successful
    /// requests only — the same convention the console charts use;
    /// `key`/`route`/`client` groups count every non-cancelled request and
    /// report `successful` separately.
    pub async fn usage_for(
        &self,
        period: &str,
        group_by: &str,
    ) -> Result<serde_json::Value, String> {
        let (window, _, _) = period_window(period)?;
        let (group_expr, group_filter, label) = usage_group(group_by)?;
        // For route/model/client the identity IS the display value; `label`
        // reads the grouping expression directly because a bare SELECT alias
        // is not resolvable inside another select-list expression in SQLite.
        let display_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')".to_string(),
            "provider" => "COALESCE(p.name, '(deleted provider)')".to_string(),
            _ => group_expr.clone(),
        };
        let time_filter = match window {
            Some(_) => format!(" AND r.created_at >= strftime('{CUTOFF_FORMAT}', 'now', ?)"),
            None => String::new(),
        };
        // TTFT averages successful requests only (failed/cancelled rows carry
        // no or partial first-byte timing); `last_active` is the newest
        // request timestamp in the window.
        let measures = "COUNT(*) requests, COALESCE(SUM(r.status = 'success'), 0) successful, COALESCE(SUM(r.input_tokens), 0) input_tokens, COALESCE(SUM(r.output_tokens), 0) output_tokens, COALESCE(SUM(r.cached_tokens), 0) cached_tokens, COALESCE(SUM(r.reasoning_tokens), 0) reasoning_tokens, COALESCE(SUM(r.cost_micros), 0) cost_micros, AVG(CASE WHEN r.status = 'success' THEN r.first_byte_ms END) avg_first_byte_ms, MAX(r.created_at) last_active";
        let joins = format!(
            "FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id LEFT JOIN providers p ON p.id = {SERVED_PROVIDER}"
        );
        // The identity expression is repeated literally instead of aliased:
        // SQLite resolves `GROUP BY <alias>` to a same-named SOURCE COLUMN
        // first, and `providers.group_id` exists — aliasing the model group as
        // `group_id` would silently regroup every row by the channel group.
        let groups_sql = format!(
            "SELECT {group_expr} AS group_value, {display_expr} AS label, {measures} {joins} WHERE {group_filter}{time_filter} GROUP BY {group_expr} ORDER BY requests DESC, label"
        );
        let totals_sql = format!("SELECT {measures} {joins} WHERE {group_filter}{time_filter}");
        let mut groups = sqlx::query(&groups_sql);
        let mut totals = sqlx::query(&totals_sql);
        if let Some(window) = window {
            groups = groups.bind(window);
            totals = totals.bind(window);
        }
        let read = |row: &sqlx::sqlite::SqliteRow| {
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
        let groups = groups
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
        let totals = read(
            &totals
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?,
        );
        Ok(serde_json::json!({
            "period": period,
            "group_by": group_by,
            "totals": totals,
            "groups": groups,
        }))
    }
    /// Dimension time series with exactly the `analytics.series` bucket keys
    /// (hourly for `24 hours`, daily otherwise). Empty buckets are omitted —
    /// the console zero-fills them. Grouping reuses the `usage_for` identity
    /// expressions; `label` is display-only, `group_value` carries the id.
    pub async fn usage_series(
        &self,
        period: &str,
        group_by: &str,
    ) -> Result<serde_json::Value, String> {
        let (window, bucket, _) = period_window(period)?;
        let (group_expr, group_filter, label) = usage_group(group_by)?;
        let display_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')".to_string(),
            "provider" => "COALESCE(p.name, '(deleted provider)')".to_string(),
            _ => group_expr.clone(),
        };
        let time_filter = match window {
            Some(_) => format!(" AND r.created_at >= strftime('{CUTOFF_FORMAT}', 'now', ?)"),
            None => String::new(),
        };
        let sql = format!(
            "SELECT strftime(?, r.created_at) time, {group_expr} AS group_value, {display_expr} AS label, COUNT(*) requests, COALESCE(SUM(r.input_tokens), 0) input_tokens, COALESCE(SUM(r.output_tokens), 0) output_tokens, COALESCE(SUM(r.cached_tokens), 0) cached_tokens, COALESCE(SUM(r.reasoning_tokens), 0) reasoning_tokens, COALESCE(SUM(r.cost_micros), 0) cost_micros FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id LEFT JOIN providers p ON p.id = {SERVED_PROVIDER} WHERE {group_filter}{time_filter} GROUP BY time, {group_expr} ORDER BY time, requests DESC, label"
        );
        let mut query = sqlx::query(&sql).bind(bucket);
        if let Some(window) = window {
            query = query.bind(window);
        }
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
            "series": series,
        }))
    }
    /// Live routing lane: per key/model aggregates over the last `window`
    /// seconds, read straight from the request rows (the quota minute buckets
    /// cannot split by model). `tps` is output tokens per second over the
    /// window; `cache_rate` is cached/input clamped to 1. Cancelled requests
    /// are excluded, matching the other usage surfaces.
    pub async fn usage_live(&self, window_seconds: i64) -> Result<serde_json::Value, String> {
        let modifier = format!("-{window_seconds} seconds");
        let rows = sqlx::query(&format!(
            "SELECT r.client_key_id, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') model, COUNT(*) requests, COALESCE(SUM(r.input_tokens + r.output_tokens), 0) tokens, COALESCE(SUM(r.output_tokens), 0) output_tokens, COALESCE(SUM(r.input_tokens), 0) input_tokens, COALESCE(SUM(r.cached_tokens), 0) cached_tokens FROM requests r WHERE r.status != 'cancelled' AND r.created_at >= strftime('{CUTOFF_FORMAT}', 'now', ?) GROUP BY r.client_key_id, COALESCE(NULLIF(r.model, ''), {SERVED_MODEL}, '') ORDER BY requests DESC"
        ))
        .bind(&modifier)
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
                    "model": row.get::<String, _>("model"),
                    "requests": row.get::<i64, _>("requests"),
                    "tokens": row.get::<i64, _>("tokens"),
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
    /// Per-key period usage plus the quota counters the limits are actually
    /// checked against: `token_limit` uses the all-time `quota_usage` token
    /// sum, `max_amount_micros` today's UTC day bucket, `rpm`/`tpm` the
    /// current UTC minute bucket. Keys without any rows report zeros.
    pub async fn client_key_usage(&self, period: &str) -> Result<Vec<serde_json::Value>, String> {
        let (window, _, _) = period_window(period)?;
        let time_filter = match window {
            Some(_) => format!(" AND created_at >= strftime('{CUTOFF_FORMAT}', 'now', ?)"),
            None => String::new(),
        };
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM client_keys ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let mut keys = Vec::new();
        for id in ids {
            let usage_sql = format!(
                "SELECT COUNT(*) requests, COALESCE(SUM(status = 'success'), 0) successful, COALESCE(SUM(input_tokens + output_tokens), 0) tokens, COALESCE(SUM(cost_micros), 0) cost_micros FROM requests WHERE client_key_id = ?{time_filter}"
            );
            let mut usage = sqlx::query(&usage_sql).bind(id);
            if let Some(window) = window {
                usage = usage.bind(window);
            }
            let usage = usage
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let token_limit_used: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(tokens), 0) FROM quota_usage WHERE client_key_id = ?",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            let amount_used_today_micros: i64 = sqlx::query_scalar(
                "SELECT COALESCE(SUM(amount_micros), 0) FROM quota_usage WHERE client_key_id = ? AND period = strftime('%Y%m%d', 'now')",
            )
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            let minute = sqlx::query(
                "SELECT COALESCE(requests, 0) requests, COALESCE(tokens, 0) tokens FROM quota_usage WHERE client_key_id = ? AND period = strftime('%Y%m%d%H%M', 'now')",
            )
            .bind(id)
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
