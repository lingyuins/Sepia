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
        let (window, bucket) = match period {
            "24 hours" => (Some("-24 hours"), "%Y-%m-%dT%H:00:00Z"),
            "7 days" => (Some("-7 days"), "%Y-%m-%dT00:00:00Z"),
            "30 days" => (Some("-30 days"), "%Y-%m-%dT00:00:00Z"),
            "90 days" => (Some("-90 days"), "%Y-%m-%dT00:00:00Z"),
            "all" => (None, "%Y-%m-%dT00:00:00Z"),
            _ => return Err("unsupported analytics period".into()),
        };
        let time_filter = |column: &str, connector: &str| match window {
            Some(_) => format!(" {connector} {column} >= datetime('now', ?)"),
            None => String::new(),
        };
        let totals_sql = format!(
            "SELECT COUNT(*) requests, COALESCE(SUM(input_tokens), 0) input_tokens, COALESCE(SUM(output_tokens), 0) output_tokens, COALESCE(SUM(cost_micros), 0) cost_micros, COALESCE(SUM(status = 'success'), 0) successful, COALESCE(AVG(latency_ms), 0.0) latency_ms FROM requests{}",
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
        let by_provider_sql = format!(
            "SELECT a.provider_id, COUNT(*) requests, COALESCE(SUM(r.status = 'success'), 0) successful, COALESCE(AVG(a.latency_ms), 0) latency_ms FROM attempts a JOIN requests r ON r.id = a.request_id WHERE a.provider_id IS NOT NULL AND r.status != 'cancelled'{} GROUP BY a.provider_id",
            time_filter("r.created_at", "AND")
        );
        // Route performance must be aggregated over the whole window instead of the
        // newest request page, so routes whose recent traffic fell out of that page
        // still report their real totals. Direct (unrouted) requests are excluded.
        let by_route_sql = format!(
            "SELECT route, COUNT(*) requests, COALESCE(SUM(status = 'success'), 0) successful, COALESCE(SUM(input_tokens + output_tokens), 0) tokens, COALESCE(AVG(latency_ms), 0.0) latency_ms FROM requests WHERE route IS NOT NULL AND route != ''{} GROUP BY route ORDER BY requests DESC",
            time_filter("created_at", "AND")
        );
        let mut totals = sqlx::query(&totals_sql);
        let mut series = sqlx::query(&series_sql).bind(bucket);
        let mut by_model = sqlx::query(&by_model_sql);
        let mut by_provider = sqlx::query(&by_provider_sql);
        let mut by_route = sqlx::query(&by_route_sql);
        if let Some(window) = window {
            totals = totals.bind(window);
            series = series.bind(window);
            by_model = by_model.bind(window);
            by_provider = by_provider.bind(window);
            by_route = by_route.bind(window);
        }
        let row = totals
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let series = series.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"time":row.get::<String, _>("time"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"cost_micros":row.get::<i64, _>("cost_micros"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let by_model = by_model.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"model":row.get::<String, _>("resolved_model"),"requests":row.get::<i64, _>("requests")})).collect::<Vec<_>>();
        let by_provider = by_provider.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"provider_id":row.get::<i64, _>("provider_id"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        let by_route = by_route.fetch_all(&self.pool).await.map_err(|e| e.to_string())?.into_iter().map(|row| serde_json::json!({"route":row.get::<String, _>("route"),"requests":row.get::<i64, _>("requests"),"successful":row.get::<i64, _>("successful"),"tokens":row.get::<i64, _>("tokens"),"latency_ms":row.get::<f64, _>("latency_ms")})).collect::<Vec<_>>();
        Ok(
            serde_json::json!({"requests":row.get::<i64, _>("requests"),"input_tokens":row.get::<i64, _>("input_tokens"),"output_tokens":row.get::<i64, _>("output_tokens"),"cost_micros":row.get::<i64, _>("cost_micros"),"successful":row.get::<i64, _>("successful"),"latency_ms":row.get::<f64, _>("latency_ms"),"series":series,"by_model":by_model,"by_provider":by_provider,"by_route":by_route}),
        )
    }
    /// Token/cost usage over one window, grouped by key, route, provider or
    /// model. Attribution is per REQUEST row: tokens and cost are counted once,
    /// never summed across attempts, and the provider is the last successful
    /// attempt's provider (the one that actually served the reply).
    /// `model`/`provider` groups count successful requests only — the same
    /// convention the console charts use; `key`/`route` groups count every
    /// non-cancelled request and report `successful` separately.
    pub async fn usage_for(
        &self,
        period: &str,
        group_by: &str,
    ) -> Result<serde_json::Value, String> {
        let window = match period {
            "24 hours" => Some("-24 hours"),
            "7 days" => Some("-7 days"),
            "30 days" => Some("-30 days"),
            "90 days" => Some("-90 days"),
            "all" => None,
            _ => return Err("unsupported analytics period".into()),
        };
        // The serving attempt, resolved once per request row.
        let served_provider = "(SELECT a.provider_id FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
        let served_model = "(SELECT a.model FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
        // Group by identity, never by display name: `client_keys.name` carries
        // no unique constraint, so two keys named alike are two billing
        // subjects and must stay two rows. `label` is display-only.
        let (group_expr, group_filter, label) = match group_by {
            "key" => (
                "r.client_key_id".to_string(),
                "r.status != 'cancelled'".to_string(),
                "key",
            ),
            "route" => (
                "r.route".to_string(),
                "r.status != 'cancelled' AND r.route IS NOT NULL AND r.route != ''".to_string(),
                "route",
            ),
            "provider" => (
                served_provider.to_string(),
                format!("r.status = 'success' AND {served_provider} IS NOT NULL"),
                "provider",
            ),
            "model" => (
                format!("COALESCE(NULLIF(r.model, ''), {served_model})"),
                format!(
                    "r.status = 'success' AND COALESCE(NULLIF(r.model, ''), {served_model}, '') != ''"
                ),
                "model",
            ),
            _ => return Err("group_by must be key, route, provider or model".into()),
        };
        // For route/model the identity IS the display value; `label` reads the
        // grouping expression directly because a bare SELECT alias is not
        // resolvable inside another select-list expression in SQLite.
        let display_expr = match group_by {
            "key" => "COALESCE(k.name, '(deleted key)')".to_string(),
            "provider" => "COALESCE(p.name, '(deleted provider)')".to_string(),
            _ => group_expr.clone(),
        };
        let time_filter = match window {
            Some(_) => " AND r.created_at >= datetime('now', ?)",
            None => "",
        };
        let measures = "COUNT(*) requests, COALESCE(SUM(r.status = 'success'), 0) successful, COALESCE(SUM(r.input_tokens), 0) input_tokens, COALESCE(SUM(r.output_tokens), 0) output_tokens, COALESCE(SUM(r.cached_tokens), 0) cached_tokens, COALESCE(SUM(r.reasoning_tokens), 0) reasoning_tokens, COALESCE(SUM(r.cost_micros), 0) cost_micros";
        let joins = format!(
            "FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id LEFT JOIN providers p ON p.id = {served_provider}"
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
}
