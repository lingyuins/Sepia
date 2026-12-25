use crate::{ProviderProtocol, Store};
use chrono::Utc;
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct RequestRecord {
    pub id: String,
    pub protocol: String,
    pub model: String,
    pub requested_model: String,
    pub status: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
    pub latency_ms: i64,
    pub created_at: String,
    pub route: Option<String>,
    pub provider: Option<String>,
    pub key: Option<String>,
    pub client_ip: Option<String>,
    /// Raw User-Agent recorded at relay time (capped at 256 bytes); `None` when
    /// the client sent none or the row predates migration 0030.
    pub user_agent: Option<String>,
    /// Thinking level the client asked for (`low`, `high`, `none` …); `None`
    /// when the request carried no thinking control or the row predates
    /// migration 0049.
    pub reasoning_effort: Option<String>,
    pub first_byte_ms: Option<i64>,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub has_body: bool,
    /// Privacy-policy outcome of the request (`{decision, findings}`), or
    /// `None` when protection was off or nothing sensitive was found.
    pub privacy: Option<serde_json::Value>,
    /// Every distinct attempt error of a non-successful request, in attempt
    /// order; a successful retry hides the transient errors it recovered from.
    pub errors: Vec<String>,
}
#[derive(Debug, Clone, Serialize)]
pub struct AttemptRecord {
    pub id: i64,
    pub request_id: String,
    pub provider_id: Option<i64>,
    pub provider_key_id: Option<i64>,
    pub model: String,
    pub status: String,
    pub error: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub latency_ms: i64,
    pub created_at: String,
}
/// One MCP tool call, ready to audit. `key_name` is snapshotted so the trail
/// stays readable after the key is hard-deleted (the FK detaches to NULL).
#[derive(Debug, Clone, Copy)]
pub struct McpCall<'a> {
    pub client_key_id: Option<i64>,
    pub key_name: &'a str,
    pub tool: &'a str,
    pub write: bool,
    pub ok: bool,
    pub error: Option<&'a str>,
    /// Caller-supplied, already redacted and length-capped argument summary.
    pub args_summary: &'a str,
    pub client_ip: Option<&'a str>,
}
#[derive(Debug, Clone, Serialize)]
pub struct McpAuditRecord {
    pub id: i64,
    pub client_key_id: Option<i64>,
    pub key_name: String,
    pub tool: String,
    pub write: bool,
    pub ok: bool,
    pub error: Option<String>,
    pub args_summary: String,
    pub client_ip: Option<String>,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct RequestPage {
    pub items: Vec<RequestRecord>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
}
#[derive(Debug, Clone, Serialize)]
pub struct McpAuditPage {
    pub items: Vec<McpAuditRecord>,
    pub total: i64,
    pub page: i64,
    pub page_size: i64,
    pub tools: Vec<String>,
}
#[derive(Debug, Clone)]
pub struct RealtimeEvent<'a> {
    pub session_id: &'a str,
    pub sequence: u64,
    pub direction: &'a str,
    pub frame_type: &'a str,
    pub event_type: Option<&'a str>,
    pub byte_count: u64,
    pub payload_preview: Option<&'a str>,
}
#[derive(Debug, Clone, Copy)]
pub struct RealtimeCounters {
    pub client_to_upstream_frames: u64,
    pub upstream_to_client_frames: u64,
    pub client_to_upstream_bytes: u64,
    pub upstream_to_client_bytes: u64,
}
#[derive(Debug, Clone, Copy, Default)]
pub struct RequestFilters<'a> {
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
    pub search: Option<&'a str>,
    pub status: Option<&'a str>,
    pub provider: Option<&'a str>,
}
#[derive(Debug, Clone, Copy, Default)]
pub struct AuditFilters<'a> {
    pub from: Option<&'a str>,
    pub to: Option<&'a str>,
    pub search: Option<&'a str>,
    pub tool: Option<&'a str>,
    pub only_failed: bool,
}
pub struct NewAttempt<'a> {
    pub request_id: &'a str,
    pub provider_id: Option<i64>,
    pub provider_key_id: Option<i64>,
    pub model: &'a str,
    pub status: &'a str,
    pub error: Option<&'a str>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub latency_ms: i64,
}

fn database_tokens(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| "token usage exceeds the database limit".into())
}

impl Store {
    pub async fn begin_realtime_session(
        &self,
        id: &str,
        request_id: &str,
        transport: &str,
        protocol: &str,
        model: &str,
        provider_id: i64,
    ) -> Result<(), String> {
        sqlx::query("INSERT INTO realtime_sessions (id, request_id, transport, protocol, model, provider_id, status, started_at) VALUES (?, ?, ?, ?, ?, ?, 'connecting', ?)")
            .bind(id)
            .bind(request_id)
            .bind(transport)
            .bind(protocol)
            .bind(model)
            .bind(provider_id)
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn record_realtime_event(&self, event: RealtimeEvent<'_>) -> Result<(), String> {
        sqlx::query("INSERT INTO realtime_events (session_id, sequence, direction, frame_type, event_type, byte_count, payload_preview, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(event.session_id)
            .bind(i64::try_from(event.sequence).map_err(|_| "realtime event sequence exceeds database limit")?)
            .bind(event.direction)
            .bind(event.frame_type)
            .bind(event.event_type)
            .bind(i64::try_from(event.byte_count).map_err(|_| "realtime event size exceeds database limit")?)
            .bind(event.payload_preview)
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn open_realtime_session(&self, id: &str) -> Result<(), String> {
        sqlx::query("UPDATE realtime_sessions SET status = 'open' WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn finish_realtime_session(
        &self,
        id: &str,
        status: &str,
        close_reason: &str,
        counters: RealtimeCounters,
    ) -> Result<(), String> {
        let values = [
            counters.client_to_upstream_frames,
            counters.upstream_to_client_frames,
            counters.client_to_upstream_bytes,
            counters.upstream_to_client_bytes,
        ]
        .into_iter()
        .map(|value| {
            i64::try_from(value).map_err(|_| "realtime session counters exceed database limit")
        })
        .collect::<Result<Vec<_>, _>>()?;
        sqlx::query("UPDATE realtime_sessions SET status = ?, close_reason = ?, ended_at = ?, client_to_upstream_frames = ?, upstream_to_client_frames = ?, client_to_upstream_bytes = ?, upstream_to_client_bytes = ? WHERE id = ?")
            .bind(status)
            .bind(close_reason)
            .bind(Utc::now().to_rfc3339())
            .bind(values[0])
            .bind(values[1])
            .bind(values[2])
            .bind(values[3])
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn begin_request_with_id(
        &self,
        id: &str,
        client_key_id: i64,
        protocol: ProviderProtocol,
        model: &str,
    ) -> Result<String, String> {
        sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES (?, ?, ?, ?, 'pending', ?)").bind(id).bind(client_key_id).bind(protocol.as_str()).bind(model).bind(Utc::now().to_rfc3339()).execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(id.to_string())
    }
    pub async fn begin_request(
        &self,
        client_key_id: i64,
        protocol: ProviderProtocol,
        model: &str,
    ) -> Result<String, String> {
        let id = Uuid::new_v4().to_string();
        sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES (?, ?, ?, ?, 'pending', ?)").bind(&id).bind(client_key_id).bind(protocol.as_str()).bind(model).bind(Utc::now().to_rfc3339()).execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(id)
    }
    pub async fn set_request_route(&self, request_id: &str, route: &str) -> Result<(), String> {
        sqlx::query("UPDATE requests SET route = ? WHERE id = ?")
            .bind(route)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Non-Gemini inbound bodies only carry the model in the decoded request;
    /// persist it once decoding succeeds so failed/cancelled rows keep the
    /// requested name even without a successful attempt to resolve.
    pub async fn set_request_model(&self, request_id: &str, model: &str) -> Result<(), String> {
        sqlx::query("UPDATE requests SET model = ? WHERE id = ?")
            .bind(model)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn record_attempt(&self, attempt: NewAttempt<'_>) -> Result<(), String> {
        let NewAttempt {
            request_id,
            provider_id,
            provider_key_id,
            model,
            status,
            error,
            input_tokens,
            output_tokens,
            latency_ms,
        } = attempt;
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("INSERT INTO attempts (request_id, provider_id, provider_key_id, model, status, error, input_tokens, output_tokens, latency_ms, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)").bind(request_id).bind(provider_id).bind(provider_key_id).bind(model).bind(status).bind(error).bind(input_tokens).bind(output_tokens).bind(latency_ms).bind(Utc::now().to_rfc3339()).execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Inserts the in-flight attempt row for an open stream and returns its
    /// id. `requests()` and the served-provider/model expressions already
    /// resolve `status='streaming'` rows, so the console's live card shows the
    /// real serving channel while the body is still arriving. The stream
    /// overwrites the row with its terminal outcome (`conclude_attempt`);
    /// aggregate queries exclude non-terminal requests, so the placeholder
    /// never pollutes analytics.
    pub async fn begin_streaming_attempt(&self, attempt: NewAttempt<'_>) -> Result<i64, String> {
        let NewAttempt {
            request_id,
            provider_id,
            provider_key_id,
            model,
            status,
            error,
            input_tokens,
            output_tokens,
            latency_ms,
        } = attempt;
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        crate::database::insert_id(&self.pool, self.pool.kind(), sqlx::query("INSERT INTO attempts (request_id, provider_id, provider_key_id, model, status, error, input_tokens, output_tokens, latency_ms, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)").bind(request_id).bind(provider_id).bind(provider_key_id).bind(model).bind(status).bind(error).bind(input_tokens).bind(output_tokens).bind(latency_ms).bind(Utc::now().to_rfc3339())).await.map_err(|e| e.to_string())
    }
    /// Overwrites the streaming placeholder with the terminal attempt outcome;
    /// the row keeps its id, so attempt ordering and per-request attempt counts
    /// stay identical to the pre-live single-insert behavior.
    pub async fn conclude_attempt(
        &self,
        attempt_id: i64,
        status: &str,
        error: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
        latency_ms: i64,
    ) -> Result<(), String> {
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("UPDATE attempts SET status = ?, error = ?, input_tokens = ?, output_tokens = ?, latency_ms = ? WHERE id = ?")
            .bind(status)
            .bind(error)
            .bind(input_tokens)
            .bind(output_tokens)
            .bind(latency_ms)
            .bind(attempt_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Persists the measured time-to-first-byte as soon as the upstream
    /// headers arrive, so the in-flight card shows real TTFT; the terminal
    /// `set_request_details` write repeats the same value.
    pub async fn set_request_first_byte(
        &self,
        request_id: &str,
        first_byte_ms: i64,
    ) -> Result<(), String> {
        sqlx::query("UPDATE requests SET first_byte_ms = ? WHERE id = ?")
            .bind(first_byte_ms)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn finish_request(
        &self,
        request_id: &str,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        latency_ms: i64,
    ) -> Result<(), String> {
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("UPDATE requests SET status = ?, input_tokens = ?, output_tokens = ?, latency_ms = ? WHERE id = ?").bind(status).bind(input_tokens).bind(output_tokens).bind(latency_ms).bind(request_id).execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn finish_request_with_cost(
        &self,
        request_id: &str,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
        latency_ms: i64,
    ) -> Result<(), String> {
        Self::finish_request_on(
            &self.pool,
            request_id,
            status,
            input_tokens,
            output_tokens,
            cost_micros,
            latency_ms,
        )
        .await
    }

    pub(crate) async fn finish_request_on<'c>(
        db: impl sqlx::Executor<'c, Database = sqlx::Any>,
        request_id: &str,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
        latency_ms: i64,
    ) -> Result<(), String> {
        // A configured channel may round to zero micros. Persist its coverage
        // with the outcome, even when the catalog changed during the request.
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("UPDATE requests SET status = ?, input_tokens = ?, output_tokens = ?, cost_micros = ?, priced = ?, latency_ms = ? WHERE id = ?")
            .bind(status)
            .bind(input_tokens)
            .bind(output_tokens)
            .bind(cost_micros.unwrap_or_default())
            .bind(i64::from(cost_micros.is_some()))
            .bind(latency_ms)
            .bind(request_id)
            .execute(db)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn set_request_client_ip(&self, request_id: &str, ip: &str) -> Result<(), String> {
        sqlx::query("UPDATE requests SET client_ip = ? WHERE id = ?")
            .bind(ip)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Records upstream timing and token detail for a finished (or failed)
    /// upstream leg; a later attempt overwrites earlier partial values.
    pub async fn set_request_details(
        &self,
        request_id: &str,
        first_byte_ms: i64,
        cached_tokens: u64,
        cache_write_tokens: u64,
        reasoning_tokens: u64,
    ) -> Result<(), String> {
        let cached_tokens = database_tokens(cached_tokens)?;
        let cache_write_tokens = database_tokens(cache_write_tokens)?;
        let reasoning_tokens = database_tokens(reasoning_tokens)?;
        sqlx::query("UPDATE requests SET first_byte_ms = ?, cached_tokens = ?, cache_write_tokens = ?, reasoning_tokens = ? WHERE id = ?")
            .bind(first_byte_ms)
            .bind(cached_tokens)
            .bind(cache_write_tokens)
            .bind(reasoning_tokens)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Records what the privacy policy did with a request. Categories and
    /// counts only: the matched plaintext is never stored.
    pub async fn set_request_privacy(
        &self,
        request_id: &str,
        decision: &str,
        findings: &serde_json::Value,
    ) -> Result<(), String> {
        sqlx::query("UPDATE requests SET privacy = ? WHERE id = ?")
            .bind(serde_json::json!({"decision": decision, "findings": findings}).to_string())
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Records the thinking level the client asked for, so the request log
    /// can show it beside the model without re-reading a stored body.
    pub async fn set_request_reasoning_effort(
        &self,
        request_id: &str,
        effort: &str,
    ) -> Result<(), String> {
        sqlx::query("UPDATE requests SET reasoning_effort = ? WHERE id = ?")
            .bind(effort)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Persists the client's User-Agent header for the usage `client`
    /// dimension. Only this one header is stored, capped at 256 bytes on a
    /// UTF-8 boundary; no cookie/authorization material ever reaches it.
    pub async fn set_request_user_agent(
        &self,
        request_id: &str,
        user_agent: &str,
    ) -> Result<(), String> {
        let capped = if user_agent.len() > 256 {
            let mut end = 256;
            while !user_agent.is_char_boundary(end) {
                end -= 1;
            }
            &user_agent[..end]
        } else {
            user_agent
        };
        sqlx::query("UPDATE requests SET user_agent = ? WHERE id = ?")
            .bind(capped)
            .bind(request_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn save_request_body(&self, request_id: &str, body: &str) -> Result<(), String> {
        sqlx::query("INSERT INTO request_bodies (request_id, request_body, created_at) VALUES (?, ?, ?) ON CONFLICT(request_id) DO UPDATE SET request_body = excluded.request_body")
            .bind(request_id)
            .bind(body)
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn save_response_body(&self, request_id: &str, body: &str) -> Result<(), String> {
        sqlx::query("INSERT INTO request_bodies (request_id, request_body, response_body, created_at) VALUES (?, '', ?, ?) ON CONFLICT(request_id) DO UPDATE SET response_body = excluded.response_body")
            .bind(request_id)
            .bind(body)
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Deletes request history older than `days` (attempts and bodies cascade).
    /// Batches keep each write short, and the pause between batches hands the
    /// write lock to inference: with multi-GiB captured bodies a back-to-back
    /// loop outlasts sqlx's 5 s busy_timeout and every concurrent
    /// `begin_request` fails with `database is locked` (production incident
    /// 2026-12-06). `days == 0` keeps history forever.
    pub async fn prune_requests(&self, days: u64) -> Result<u64, String> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = (Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
        let mut deleted = 0;
        loop {
            let affected = sqlx::query(
                "DELETE FROM requests WHERE id IN (SELECT id FROM requests WHERE created_at < ? LIMIT 100)",
            )
            .bind(&cutoff)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
            deleted += affected;
            if affected < 100 {
                return Ok(deleted);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    pub async fn record_mcp_call(&self, call: McpCall<'_>) -> Result<(), String> {
        sqlx::query("INSERT INTO mcp_audit (client_key_id, key_name, tool, write, ok, error, args_summary, client_ip, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(call.client_key_id)
            .bind(call.key_name)
            .bind(call.tool)
            .bind(call.write)
            .bind(call.ok)
            .bind(call.error)
            .bind(call.args_summary)
            .bind(call.client_ip)
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Newest-first MCP audit page; `limit` is clamped so a tool cannot ask the
    /// gateway to serialize its whole audit history.
    pub async fn mcp_audit(&self, limit: i64) -> Result<Vec<McpAuditRecord>, String> {
        let rows = sqlx::query("SELECT id, client_key_id, key_name, tool, write, ok, error, args_summary, client_ip, created_at FROM mcp_audit ORDER BY id DESC LIMIT ?")
            .bind(limit.clamp(1, 1000))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(audit_row).collect())
    }
    pub async fn mcp_audit_page(
        &self,
        page: i64,
        page_size: i64,
        filters: AuditFilters<'_>,
    ) -> Result<McpAuditPage, String> {
        let page = page.max(1);
        let page_size = page_size.clamp(1, 100);
        let offset = (page - 1).saturating_mul(page_size);
        let mut count =
            sqlx::QueryBuilder::<sqlx::Any>::new("SELECT COUNT(*) FROM mcp_audit WHERE 1 = 1");
        push_audit_filters(&mut count, filters);
        let total: i64 = count
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;

        let mut query = sqlx::QueryBuilder::<sqlx::Any>::new(
            "SELECT id, client_key_id, key_name, tool, write, ok, error, args_summary, client_ip, created_at FROM mcp_audit WHERE 1 = 1",
        );
        push_audit_filters(&mut query, filters);
        query
            .push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(page_size)
            .push(" OFFSET ")
            .push_bind(offset);
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let items = rows.into_iter().map(audit_row).collect();
        let mut tools = sqlx::query_scalar::<_, String>(
            "SELECT tool FROM mcp_audit GROUP BY tool ORDER BY MAX(id) DESC LIMIT 200",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        tools.sort();
        Ok(McpAuditPage {
            items,
            total,
            page,
            page_size,
            tools,
        })
    }
    /// Same window, batching and inter-batch pause contract as `prune_requests`;
    /// 0 keeps forever.
    pub async fn prune_mcp_audit(&self, days: u64) -> Result<u64, String> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = (Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
        let mut deleted = 0;
        loop {
            let affected = sqlx::query(
                "DELETE FROM mcp_audit WHERE id IN (SELECT id FROM mcp_audit WHERE created_at < ? LIMIT 100)",
            )
            .bind(&cutoff)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
            deleted += affected;
            if affected < 100 {
                return Ok(deleted);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    /// Background retention sweep: reads `body_retention_days` (0/unset keeps
    /// forever), prunes in batches and notifies open consoles when rows went.
    pub async fn enforce_retention(&self, events: &crate::events::Events) -> Result<u64, String> {
        let Some(_activity) = self.maintenance().try_activity() else {
            return Ok(0);
        };
        let days = self
            .settings()
            .await?
            .get("body_retention_days")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let deleted = self.prune_requests(days).await? + self.prune_mcp_audit(days).await?;
        if deleted > 0 {
            events.publish(crate::events::REQUESTS_CHANGED);
        }
        Ok(deleted)
    }
    /// Startup recovery: a `pending`/`routing` row can only be finished by the
    /// in-process `RequestGuard`; a crash, kill or self-update `exec` drops
    /// the guard without running its terminal write, leaving a row that spins
    /// forever on the console's live log (and keeps its 1 s progress poll
    /// alive). One gateway process owns the database, so at startup every
    /// such row is an orphan: mark it cancelled in batches and conclude any
    /// open `streaming` attempt placeholder with it.
    pub async fn recover_orphaned_requests(&self) -> Result<u64, String> {
        self.recover_orphaned_quota().await?;
        let mut recovered = 0;
        loop {
            let ids: Vec<String> = sqlx::query_scalar(
                "SELECT id FROM requests WHERE status IN ('pending', 'routing') LIMIT 100",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            if ids.is_empty() {
                return Ok(recovered);
            }
            let placeholders = vec!["?"; ids.len()].join(", ");
            let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
            let requests_sql =
                format!("UPDATE requests SET status = 'cancelled' WHERE id IN ({placeholders})");
            let mut query = sqlx::query(&requests_sql);
            for id in &ids {
                query = query.bind(id);
            }
            query.execute(&mut tx).await.map_err(|e| e.to_string())?;
            let attempts_sql = format!(
                "UPDATE attempts SET status = 'cancelled' WHERE status = 'streaming' AND request_id IN ({placeholders})"
            );
            let mut query = sqlx::query(&attempts_sql);
            for id in &ids {
                query = query.bind(id);
            }
            query.execute(&mut tx).await.map_err(|e| e.to_string())?;
            tx.commit().await.map_err(|e| e.to_string())?;
            recovered += ids.len() as u64;
            if ids.len() < 100 {
                return Ok(recovered);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
    }
    pub async fn request_bodies(
        &self,
        request_id: &str,
    ) -> Result<Option<(String, Option<String>)>, String> {
        let row = sqlx::query(
            "SELECT request_body, response_body FROM request_bodies WHERE request_id = ?",
        )
        .bind(request_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|row| (row.get("request_body"), row.get("response_body"))))
    }
    pub async fn requests(&self) -> Result<Vec<RequestRecord>, String> {
        self.request_records(None, None, RequestFilters::default())
            .await
    }

    pub async fn requests_page(
        &self,
        page: i64,
        page_size: i64,
        filters: RequestFilters<'_>,
    ) -> Result<RequestPage, String> {
        let page = page.max(1);
        let page_size = page_size.clamp(1, 100);
        let offset = (page - 1).saturating_mul(page_size);
        let mut count = sqlx::QueryBuilder::<sqlx::Any>::new(
            "SELECT COUNT(*) FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id WHERE 1 = 1",
        );
        push_request_filters(&mut count, filters);
        let total: i64 = count
            .build_query_scalar()
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let items = self
            .request_records(None, Some((page_size, offset)), filters)
            .await?;
        Ok(RequestPage {
            items,
            total,
            page,
            page_size,
        })
    }

    pub async fn request_record(&self, id: &str) -> Result<Option<RequestRecord>, String> {
        Ok(self
            .request_records(Some(id), None, RequestFilters::default())
            .await?
            .pop())
    }

    async fn request_records(
        &self,
        id: Option<&str>,
        page: Option<(i64, i64)>,
        filters: RequestFilters<'_>,
    ) -> Result<Vec<RequestRecord>, String> {
        let mut query = sqlx::QueryBuilder::<sqlx::Any>::new("SELECT r.id, r.protocol, COALESCE(");
        query.push(SERVING_MODEL).push(", r.model) model, \
             r.model requested_model, r.route, r.status, r.input_tokens, r.output_tokens, r.cost_micros, \
             r.latency_ms, r.created_at, r.client_ip, r.user_agent, r.reasoning_effort, COALESCE(r.first_byte_ms, \
             (SELECT a.latency_ms FROM attempts a WHERE a.request_id = r.id AND a.status = 'streaming' \
             ORDER BY a.id DESC LIMIT 1)) first_byte_ms, r.cached_tokens, r.cache_write_tokens, \
             r.reasoning_tokens, r.privacy, EXISTS(SELECT 1 FROM request_bodies b WHERE b.request_id = r.id) has_body, ").push(SERVING_PROVIDER).push(" provider, k.name key \
             FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id",
        );
        if let Some(id) = id {
            query.push(" WHERE r.id = ").push_bind(id);
        } else if let Some((limit, offset)) = page {
            query.push(" WHERE 1 = 1");
            push_request_filters(&mut query, filters);
            query
                .push(" ORDER BY r.created_at DESC, r.id DESC LIMIT ")
                .push_bind(limit)
                .push(" OFFSET ")
                .push_bind(offset);
        } else {
            query.push(" ORDER BY r.created_at DESC LIMIT 200");
        }
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        let mut records: Vec<RequestRecord> = rows
            .into_iter()
            .map(|row| RequestRecord {
                id: row.get("id"),
                protocol: row.get("protocol"),
                model: row.get("model"),
                requested_model: row.get("requested_model"),
                status: row.get("status"),
                input_tokens: row.get("input_tokens"),
                output_tokens: row.get("output_tokens"),
                cost_micros: row.get("cost_micros"),
                latency_ms: row.get("latency_ms"),
                created_at: row.get("created_at"),
                route: row.get("route"),
                provider: row.get("provider"),
                key: row.get("key"),
                client_ip: row.get("client_ip"),
                user_agent: row.get("user_agent"),
                reasoning_effort: row.get("reasoning_effort"),
                first_byte_ms: row.get("first_byte_ms"),
                cached_tokens: row.get("cached_tokens"),
                cache_write_tokens: row.get("cache_write_tokens"),
                reasoning_tokens: row.get("reasoning_tokens"),
                has_body: row.get("has_body"),
                privacy: row
                    .get::<Option<String>, _>("privacy")
                    .and_then(|value| serde_json::from_str(&value).ok()),
                errors: Vec::new(),
            })
            .collect();
        // One log row per client request; its failed attempts are errors ON
        // that row, never extra rows. A successful request recovered from its
        // transient failures, so it carries no error label; every other
        // terminal state discloses ALL distinct attempt errors in attempt
        // order (repeated identical errors collapse to one entry).
        let unresolved: Vec<&str> = records
            .iter()
            .filter(|record| record.status != "success")
            .map(|record| record.id.as_str())
            .collect();
        if !unresolved.is_empty() {
            let placeholders = vec!["?"; unresolved.len()].join(", ");
            let sql = format!(
                "SELECT request_id, error FROM attempts WHERE error IS NOT NULL AND request_id IN ({placeholders}) ORDER BY id"
            );
            let mut query = sqlx::query(&sql);
            for id in &unresolved {
                query = query.bind(*id);
            }
            let error_rows = query
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            let mut by_request: std::collections::HashMap<String, Vec<String>> =
                std::collections::HashMap::new();
            for row in error_rows {
                let errors = by_request
                    .entry(row.get::<String, _>("request_id"))
                    .or_default();
                let error: String = row.get("error");
                if !errors.contains(&error) {
                    errors.push(error);
                }
            }
            for record in &mut records {
                if let Some(errors) = by_request.remove(&record.id) {
                    record.errors = errors;
                }
            }
        }
        Ok(records)
    }
}

const SERVING_MODEL: &str = "(SELECT a.model FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";
const SERVING_PROVIDER: &str = "(SELECT p.name FROM attempts a JOIN providers p ON p.id = a.provider_id WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";

fn push_request_filters<'a>(
    query: &mut sqlx::QueryBuilder<'a, sqlx::Any>,
    filters: RequestFilters<'a>,
) {
    if let Some(from) = filters.from {
        query.push(" AND r.created_at >= ").push_bind(from);
    }
    if let Some(to) = filters.to {
        query.push(" AND r.created_at <= ").push_bind(to);
    }
    if let Some(status) = filters.status {
        query.push(" AND r.status = ").push_bind(status);
    }
    if let Some(provider) = filters.provider {
        query
            .push(" AND ")
            .push(SERVING_PROVIDER)
            .push(" = ")
            .push_bind(provider);
    }
    if let Some(search) = filters.search {
        push_contains(
            query,
            search,
            &[
                "r.id",
                "r.model",
                "r.route",
                "k.name",
                SERVING_PROVIDER,
                SERVING_MODEL,
            ],
        );
    }
}

fn push_audit_filters<'a>(
    query: &mut sqlx::QueryBuilder<'a, sqlx::Any>,
    filters: AuditFilters<'a>,
) {
    if let Some(from) = filters.from {
        query.push(" AND created_at >= ").push_bind(from);
    }
    if let Some(to) = filters.to {
        query.push(" AND created_at <= ").push_bind(to);
    }
    if let Some(tool) = filters.tool {
        query.push(" AND tool = ").push_bind(tool);
    }
    if filters.only_failed {
        query.push(" AND ok = ").push_bind(false);
    }
    if let Some(search) = filters.search {
        push_contains(
            query,
            search,
            &["tool", "key_name", "args_summary", "error", "client_ip"],
        );
    }
}
fn push_contains(query: &mut sqlx::QueryBuilder<'_, sqlx::Any>, search: &str, columns: &[&str]) {
    if search.is_empty() {
        return;
    }
    let literal = search
        .to_lowercase()
        .replace('!', "!!")
        .replace('%', "!%")
        .replace('_', "!_");
    let pattern = format!("%{literal}%");
    query.push(" AND (");
    for (index, column) in columns.iter().enumerate() {
        if index > 0 {
            query.push(" OR ");
        }
        query
            .push("LOWER(")
            .push(*column)
            .push(") LIKE ")
            .push_bind(pattern.clone())
            .push(" ESCAPE '!'");
    }
    query.push(")");
}

fn audit_row(row: sqlx::any::AnyRow) -> McpAuditRecord {
    McpAuditRecord {
        id: row.get("id"),
        client_key_id: row.get("client_key_id"),
        key_name: row.get("key_name"),
        tool: row.get("tool"),
        write: row.get("write"),
        ok: row.get("ok"),
        error: row.get("error"),
        args_summary: row.get("args_summary"),
        client_ip: row.get("client_ip"),
        created_at: row.get("created_at"),
    }
}
