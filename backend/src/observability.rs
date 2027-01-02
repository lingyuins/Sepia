use crate::{ProviderProtocol, Store, database::DatabaseKind};
use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize)]
pub struct RequestRecord {
    pub id: String,
    /// The pairing name of the replica that served this request and uploaded
    /// it (`replication.rs`); empty for requests served by this gateway.
    pub origin_site: String,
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
    /// Wire id of the upstream protocol leg that actually served the request
    /// (`openai`, `openai-responses`, `anthropic`, `gemini`); `None` when no
    /// attempt succeeded or the serving row predates migration 0058.
    pub served_protocol: Option<String>,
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
    /// Wire id of the upstream protocol leg this attempt used; `None` on rows
    /// recorded before migration 0058 or when no protocol leg applies.
    pub protocol: Option<String>,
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
/// One page of the request log. `total` is `None` for the console's page
/// reads: an exact count meant scanning the whole table before every page
/// (issue #24), so those reads answer `has_more` from one extra row instead.
#[derive(Debug, Clone, Serialize)]
pub struct RequestPage {
    pub items: Vec<RequestRecord>,
    pub total: Option<i64>,
    pub page: i64,
    pub page_size: i64,
    pub has_more: bool,
}
/// Holds the store's single retention-sweep slot until the sweep ends.
struct SweepSlot(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl Drop for SweepSlot {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}
/// One page of the MCP audit trail. Like the request log, `total` is `None`:
/// the exact count scanned the whole table before every page turn and every
/// filter change (issue #56), so the page answers `has_more` from one extra
/// row. The tool list does not depend on the page or the filters and is read
/// once per visit through `mcp_audit_tools`.
#[derive(Debug, Clone, Serialize)]
pub struct McpAuditPage {
    pub items: Vec<McpAuditRecord>,
    pub total: Option<i64>,
    pub page: i64,
    pub page_size: i64,
    pub has_more: bool,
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
    /// Exact client-key scope (issue #26): key names are not unique, so the
    /// console filters by id, never by name.
    pub key_id: Option<i64>,
    pub provider: Option<&'a str>,
    /// Match requests with ANY attempt on the provider (failed legs included)
    /// instead of only the provider that finally served them (issue #25).
    pub provider_attempted: bool,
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
    /// Wire id of the upstream protocol leg this attempt used (`openai`,
    /// `openai-responses`, `anthropic`, `gemini`); `None` when no protocol
    /// leg applies (e.g. a synthetic budget-exhausted row).
    pub protocol: Option<&'a str>,
    pub status: &'a str,
    pub error: Option<&'a str>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub latency_ms: i64,
    /// Application-layer bytes sent to the upstream on this leg.
    pub bytes_to_upstream: u64,
    /// Application-layer bytes read from the upstream on this leg.
    pub bytes_from_upstream: u64,
}

fn database_tokens(value: u64) -> Result<i64, String> {
    i64::try_from(value).map_err(|_| "token usage exceeds the database limit".into())
}

fn request_now() -> DateTime<Utc> {
    #[cfg(test)]
    if let Ok(now) = usage_rollup_tests::NOW.try_with(std::cell::Cell::get) {
        return now;
    }
    Utc::now()
}

impl Store {
    /// Startup recovery: a gateway restart drops every in-flight realtime
    /// session's guard without its terminal write. Mark the orphans
    /// cancelled in bounded batches (a derived table keeps the LIMIT portable
    /// on MySQL) and return how many rows were closed.
    pub async fn recover_orphaned_realtime_sessions(&self) -> Result<u64, String> {
        let mut recovered_total = 0u64;
        loop {
            let recovered = sqlx::query(
                "UPDATE realtime_sessions
                 SET status = 'cancelled', close_reason = 'gateway_restart', ended_at = ?
                 WHERE status IN ('connecting', 'open') AND id IN (
                     SELECT id FROM (
                         SELECT id FROM realtime_sessions
                         WHERE status IN ('connecting', 'open') LIMIT 100
                     ) AS orphans
                 )",
            )
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
            recovered_total += recovered;
            if recovered < 100 {
                return Ok(recovered_total);
            }
        }
    }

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
        // A timed-out open may still execute after the session was settled.
        sqlx::query(
            "UPDATE realtime_sessions SET status = 'open' WHERE id = ? AND ended_at IS NULL",
        )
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
        Self::finish_realtime_session_on(&self.pool, id, status, close_reason, counters).await
    }

    pub(crate) async fn finish_realtime_session_on<'c>(
        db: impl sqlx::Executor<'c, Database = sqlx::Any>,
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
            .execute(db)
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
        let created_at = request_now();
        self.insert_pending_at(id, client_key_id, protocol, model, created_at)
            .await
    }
    pub async fn begin_request(
        &self,
        client_key_id: i64,
        protocol: ProviderProtocol,
        model: &str,
    ) -> Result<String, String> {
        let id = Uuid::new_v4().to_string();
        let created_at = request_now();
        self.insert_pending_at(&id, client_key_id, protocol, model, created_at)
            .await
    }
    async fn insert_pending_at(
        &self,
        id: &str,
        client_key_id: i64,
        protocol: ProviderProtocol,
        model: &str,
        created_at: DateTime<Utc>,
    ) -> Result<String, String> {
        use crate::rollup::{hour_key, remember_dirty_hours};

        let original_hour = hour_key(created_at);
        #[cfg(test)]
        if usage_rollup_tests::NOW.try_with(|_| ()).is_ok() {
            tokio::task::yield_now().await;
        }
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, status, created_at) VALUES (?, ?, ?, ?, 'pending', ?)")
            .bind(id)
            .bind(client_key_id)
            .bind(protocol.as_str())
            .bind(model)
            .bind(created_at.to_rfc3339())
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        #[cfg(test)]
        if usage_rollup_tests::INSERTED
            .try_with(|signal| signal.notify_one())
            .is_ok()
        {
            tokio::task::yield_now().await;
        }
        // The rollup may have covered this hour while we waited for the writer.
        // Its lock precedes the write transaction, so never take it here.
        if original_hour < hour_key(request_now()) {
            remember_dirty_hours(&mut tx, self.pool.kind(), [original_hour]).await?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(id.to_owned())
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
            protocol,
            status,
            error,
            input_tokens,
            output_tokens,
            latency_ms,
            bytes_to_upstream,
            bytes_from_upstream,
        } = attempt;
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("INSERT INTO attempts (request_id, provider_id, provider_key_id, model, protocol, status, error, input_tokens, output_tokens, latency_ms, bytes_to_upstream, bytes_from_upstream, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)").bind(request_id).bind(provider_id).bind(provider_key_id).bind(model).bind(protocol).bind(status).bind(error).bind(input_tokens).bind(output_tokens).bind(latency_ms).bind(bytes_to_upstream as i64).bind(bytes_from_upstream as i64).bind(Utc::now().to_rfc3339()).execute(&self.pool).await.map_err(|e| e.to_string())?;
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
            protocol,
            status,
            error,
            input_tokens,
            output_tokens,
            latency_ms,
            bytes_to_upstream,
            bytes_from_upstream,
        } = attempt;
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        crate::database::insert_id(&self.pool, self.pool.kind(), sqlx::query("INSERT INTO attempts (request_id, provider_id, provider_key_id, model, protocol, status, error, input_tokens, output_tokens, latency_ms, bytes_to_upstream, bytes_from_upstream, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)").bind(request_id).bind(provider_id).bind(provider_key_id).bind(model).bind(protocol).bind(status).bind(error).bind(input_tokens).bind(output_tokens).bind(latency_ms).bind(bytes_to_upstream as i64).bind(bytes_from_upstream as i64).bind(Utc::now().to_rfc3339())).await.map_err(|e| e.to_string())
    }
    /// Overwrites the streaming placeholder with the terminal attempt outcome;
    /// the row keeps its id, so attempt ordering and per-request attempt counts
    /// stay identical to the pre-live single-insert behavior.
    #[allow(clippy::too_many_arguments)] // Attempt outcome plus its two byte directions.
    pub async fn conclude_attempt(
        &self,
        attempt_id: i64,
        status: &str,
        error: Option<&str>,
        input_tokens: u64,
        output_tokens: u64,
        latency_ms: i64,
        bytes_to_upstream: u64,
        bytes_from_upstream: u64,
    ) -> Result<(), String> {
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("UPDATE attempts SET status = ?, error = ?, input_tokens = ?, output_tokens = ?, latency_ms = ?, bytes_to_upstream = ?, bytes_from_upstream = ? WHERE id = ?")
            .bind(status)
            .bind(error)
            .bind(input_tokens)
            .bind(output_tokens)
            .bind(latency_ms)
            .bind(bytes_to_upstream as i64)
            .bind(bytes_from_upstream as i64)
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
        self.finish_request_with_cost(
            request_id,
            status,
            input_tokens,
            output_tokens,
            None,
            latency_ms,
            0,
            0,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)] // Terminal outcome plus the client byte directions.
    pub async fn finish_request_with_cost(
        &self,
        request_id: &str,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
        latency_ms: i64,
        bytes_from_client: u64,
        bytes_to_client: u64,
    ) -> Result<(), String> {
        Self::finish_request_on(
            &self.pool,
            request_id,
            status,
            input_tokens,
            output_tokens,
            cost_micros,
            latency_ms,
            bytes_from_client,
            bytes_to_client,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn finish_request_on<'c>(
        db: impl sqlx::Executor<'c, Database = sqlx::Any>,
        request_id: &str,
        status: &str,
        input_tokens: u64,
        output_tokens: u64,
        cost_micros: Option<i64>,
        latency_ms: i64,
        bytes_from_client: u64,
        bytes_to_client: u64,
    ) -> Result<(), String> {
        // A configured channel may round to zero micros. Persist its coverage
        // with the outcome, even when the catalog changed during the request.
        let input_tokens = database_tokens(input_tokens)?;
        let output_tokens = database_tokens(output_tokens)?;
        sqlx::query("UPDATE requests SET status = ?, input_tokens = ?, output_tokens = ?, cost_micros = ?, priced = ?, latency_ms = ?, bytes_from_client = ?, bytes_to_client = ? WHERE id = ?")
            .bind(status)
            .bind(input_tokens)
            .bind(output_tokens)
            .bind(cost_micros.unwrap_or_default())
            .bind(i64::from(cost_micros.is_some()))
            .bind(latency_ms)
            .bind(bytes_from_client as i64)
            .bind(bytes_to_client as i64)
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
    /// `days == 0` keeps history forever.
    pub async fn prune_requests(&self, days: u64) -> Result<u64, String> {
        self.prune_requests_with(days, false).await
    }
    /// `follow_setting` re-reads `body_retention_days` between batches: a
    /// sweep that keeps one cutoff for its whole run went on deleting after
    /// the operator had switched the history back to "keep forever"
    /// (issue #27).
    ///
    /// The prune removes request DETAILS only (issue #34): the hourly usage
    /// statistics survive it. Before any row goes, the rollup coverage is
    /// extended below the cutoff (`roll_history_down_to`), so every pruned
    /// hour is already aggregated and reads stay exact at every moment —
    /// a crash between the roll and the delete leaves the details present
    /// and the coverage extended, a crash mid-delete leaves the pruned hours
    /// covered by the rollup.
    async fn prune_requests_with(&self, days: u64, follow_setting: bool) -> Result<u64, String> {
        let mut days = days;
        let mut cutoff_time = Utc::now() - chrono::Duration::days(days as i64);
        // The cutoff of the last batch that deleted rows: the prune disclosure
        // is recorded with it. The setting may change while the sweep runs.
        let mut deleted_through: Option<chrono::DateTime<Utc>> = None;
        let mut deleted = 0;
        // The oldest instant, captured before the first deletion: the first
        // prune freezes it so `all` windows and coverage keep their start.
        let mut first_request_at: Option<String> = None;
        if days != 0 {
            self.roll_history_down_to(crate::rollup::floor_hour(cutoff_time))
                .await?;
            first_request_at = sqlx::query_scalar("SELECT MIN(created_at) FROM requests")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        }
        while days != 0 {
            // Batches keep each write short, and the pause between batches hands the
            // write lock to inference: with multi-GiB captured bodies a back-to-back
            // loop outlasts sqlx's 5 s busy_timeout and every concurrent
            // `begin_request` fails with `database is locked` (production incident
            // 2026-12-06).
            let affected = self.prune_request_batch(&cutoff_time.to_rfc3339()).await?;
            deleted += affected;
            if affected > 0 {
                deleted_through = Some(cutoff_time);
            }
            if affected < 100 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if follow_setting {
                days = self.retention_days().await?;
                let next_cutoff = Utc::now() - chrono::Duration::days(days as i64);
                // A changed cutoff hour needs its coverage extended too before
                // the next batch deletes from it.
                if days != 0
                    && crate::rollup::floor_hour(next_cutoff)
                        != crate::rollup::floor_hour(cutoff_time)
                {
                    self.roll_history_down_to(crate::rollup::floor_hour(next_cutoff))
                        .await?;
                }
                cutoff_time = next_cutoff;
            }
        }
        if let Some(cutoff) = deleted_through {
            let cutoff_hour = crate::rollup::floor_hour(cutoff);
            self.record_details_pruned(cutoff_hour, first_request_at.as_deref())
                .await?;
            // Traffic statistics live as long as the request details.
            self.prune_traffic_rollup(cutoff_hour).await?;
            self.remember_traffic_dirty_hours([crate::rollup::hour_key(cutoff_hour)])
                .await?;
        }
        Ok(deleted)
    }

    // One short batch of the details prune. No dirty markers: the rollup
    // already covers every pruned hour (`roll_history_down_to` ran first) and
    // is now the source of truth for them — re-aggregating from the emptied
    // raw rows would zero the statistics the prune is meant to keep.
    async fn prune_request_batch(&self, cutoff: &str) -> Result<u64, String> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        // In-flight parents are kept: deleting one would cascade to its open
        // realtime session and frames.
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM requests
             WHERE created_at < ? AND status NOT IN ('pending', 'routing')
               AND NOT EXISTS (
                   SELECT 1 FROM realtime_sessions s
                   WHERE s.request_id = requests.id
                     AND (s.ended_at IS NULL OR s.ended_at >= ?)
               )
             ORDER BY created_at LIMIT 100",
        )
        .bind(cutoff)
        .bind(cutoff)
        .fetch_all(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            tx.commit().await.map_err(|e| e.to_string())?;
            return Ok(0);
        }

        let placeholders = vec!["?"; rows.len()].join(", ");
        let sql = format!("DELETE FROM requests WHERE id IN ({placeholders})");
        let mut query = sqlx::query(&sql);
        for id in &rows {
            query = query.bind(id);
        }
        let affected = query
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(affected)
    }

    /// Removes ended sessions and their event previews using the configured
    /// request-history window. Active sessions are retained; 0 means forever.
    pub async fn prune_realtime_sessions(
        &self,
        days: u64,
        follow_setting: bool,
    ) -> Result<u64, String> {
        let mut days = days;
        let mut deleted = 0;
        while days != 0 {
            let cutoff = (Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
            let affected = sqlx::query(
                "DELETE FROM realtime_sessions WHERE id IN (
                    SELECT id FROM (
                        SELECT id FROM realtime_sessions
                        WHERE ended_at IS NOT NULL AND ended_at < ?
                        ORDER BY ended_at LIMIT 100
                    ) AS expired_sessions
                )",
            )
            .bind(&cutoff)
            .execute(&self.pool)
            .await
            .map_err(|error| error.to_string())?
            .rows_affected();
            deleted += affected;
            if affected < 100 {
                return Ok(deleted);
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if follow_setting {
                days = self.retention_days().await?;
            }
        }
        Ok(deleted)
    }

    async fn retention_days(&self) -> Result<u64, String> {
        Ok(self
            .settings()
            .await?
            .get("body_retention_days")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0))
    }
    /// `stats_retention_days`: how long the hourly usage statistics are kept,
    /// independent of the request details. 0/unset keeps them forever.
    async fn stats_retention_days(&self) -> Result<u64, String> {
        Ok(self
            .settings()
            .await?
            .get("stats_retention_days")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0))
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
        // One row past the page says whether another page exists; an exact
        // count first scanned the whole table on every page turn (issue #56).
        let mut query = sqlx::QueryBuilder::<sqlx::Any>::new(
            "SELECT id, client_key_id, key_name, tool, write, ok, error, args_summary, client_ip, created_at FROM mcp_audit WHERE 1 = 1",
        );
        push_audit_filters(&mut query, self.pool.kind(), filters);
        query
            .push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(page_size + 1)
            .push(" OFFSET ")
            .push_bind(offset);
        let rows = query
            .build()
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let has_more = rows.len() as i64 > page_size;
        let items = rows
            .into_iter()
            .take(page_size as usize)
            .map(audit_row)
            .collect();
        Ok(McpAuditPage {
            items,
            total: None,
            page,
            page_size,
            has_more,
        })
    }
    /// The tool names seen in the retained audit history (newest first, at
    /// most 200), for the console's filter. Read once per page view rather
    /// than with every page: the grouped scan touched the whole table.
    pub async fn mcp_audit_tools(&self) -> Result<Vec<String>, String> {
        let mut tools = sqlx::query_scalar::<_, String>(
            "SELECT tool FROM mcp_audit GROUP BY tool ORDER BY MAX(id) DESC LIMIT 200",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        tools.sort();
        Ok(tools)
    }
    /// Same window, batching and inter-batch pause contract as `prune_requests`;
    /// 0 keeps forever. Like `prune_requests_with`, a sweep (`follow_setting`)
    /// re-reads the retention setting between batches.
    pub async fn prune_mcp_audit(&self, days: u64, follow_setting: bool) -> Result<u64, String> {
        let mut days = days;
        let mut deleted = 0;
        while days != 0 {
            let cutoff = (Utc::now() - chrono::Duration::days(days as i64)).to_rfc3339();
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
            if follow_setting {
                days = self.retention_days().await?;
            }
        }
        Ok(deleted)
    }
    /// Background retention sweep: reads `body_retention_days` (0/unset keeps
    /// the details forever), prunes in batches and notifies open consoles when
    /// rows went. `stats_retention_days` independently trims the hourly usage
    /// statistics; the details prune keeps them.
    pub async fn enforce_retention(&self, events: &crate::events::Events) -> Result<u64, String> {
        let Some(_activity) = self.maintenance().try_activity() else {
            return Ok(0);
        };
        // One sweep at a time: a save-triggered sweep beside the hourly one
        // worked from two different cutoffs (issue #27). The running sweep
        // re-reads the setting between batches, so it adopts the new value.
        if self
            .retention_running
            .swap(true, std::sync::atomic::Ordering::Acquire)
        {
            return Ok(0);
        }
        let _slot = SweepSlot(self.retention_running.clone());
        let days = self.retention_days().await?;
        let mut deleted = self.prune_realtime_sessions(days, true).await?;
        // Request cleanup can cascade to realtime sessions. Keep requests with
        // active or still-retained sessions even when they started earlier.
        let request_days = self.retention_days().await?;
        deleted += self.prune_requests_with(request_days, true).await?;
        let audit_days = self.retention_days().await?;
        deleted += self.prune_mcp_audit(audit_days, true).await?;
        // Quota detail rows follow the request bodies: a finished minute
        // folds into its day row, so the enforced all-time total stays
        // intact while the detail tables stop growing (#369). The folded and
        // deleted rows are not part of `deleted`: no request changed.
        let quota_days = self.retention_days().await?;
        self.prune_quota_usage(quota_days).await?;
        let stats_days = self.stats_retention_days().await?;
        if stats_days > 0 {
            let stats_cutoff = Utc::now() - chrono::Duration::days(stats_days as i64);
            self.prune_usage_rollup(stats_cutoff).await?;
        }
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
        self.recover_orphaned_realtime_sessions().await?;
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
    // A previous startup may have already cancelled the parent request.
    // Recover sessions independently, leaving counters and event history intact.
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
        // One row past the page says whether another page exists; an exact
        // count first scanned the whole table on every page turn.
        let mut items = self
            .request_records(None, Some((page_size + 1, offset)), filters)
            .await?;
        let has_more = items.len() as i64 > page_size;
        items.truncate(page_size as usize);
        Ok(RequestPage {
            items,
            total: None,
            page,
            page_size,
            has_more,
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
             r.reasoning_tokens, r.privacy, EXISTS(SELECT 1 FROM request_bodies b WHERE b.request_id = r.id) has_body, r.origin_site, ").push(SERVING_PROVIDER).push(" provider, ").push(SERVING_PROTOCOL).push(" served_protocol, k.name key \
             FROM requests r LEFT JOIN client_keys k ON k.id = r.client_key_id",
        );
        if let Some(id) = id {
            query.push(" WHERE r.id = ").push_bind(id);
        } else if let Some((limit, offset)) = page {
            query.push(" WHERE 1 = 1");
            push_request_filters(&mut query, self.pool.kind(), filters);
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
                origin_site: row.get("origin_site"),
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
                served_protocol: row.get("served_protocol"),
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
const SERVING_PROTOCOL: &str = "(SELECT a.protocol FROM attempts a WHERE a.request_id = r.id AND a.status IN ('success', 'streaming') ORDER BY a.id DESC LIMIT 1)";

fn push_request_filters<'a>(
    query: &mut sqlx::QueryBuilder<'a, sqlx::Any>,
    kind: DatabaseKind,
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
    if let Some(key_id) = filters.key_id {
        query.push(" AND r.client_key_id = ").push_bind(key_id);
    }
    if let Some(provider) = filters.provider {
        if filters.provider_attempted {
            query
                .push(" AND EXISTS (SELECT 1 FROM attempts a JOIN providers p ON p.id = a.provider_id WHERE a.request_id = r.id AND p.name = ")
                .push_bind(provider)
                .push(")");
        } else {
            query
                .push(" AND ")
                .push(SERVING_PROVIDER)
                .push(" = ")
                .push_bind(provider);
        }
    }
    if let Some(search) = filters.search {
        push_contains(
            query,
            kind,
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
    kind: DatabaseKind,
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
            kind,
            search,
            &["tool", "key_name", "args_summary", "error", "client_ip"],
        );
    }
}
fn push_contains(
    query: &mut sqlx::QueryBuilder<'_, sqlx::Any>,
    kind: DatabaseKind,
    search: &str,
    columns: &[&str],
) {
    if search.is_empty() {
        return;
    }
    let literal = search
        .replace('!', "!!")
        .replace('%', "!%")
        .replace('_', "!_");
    let original = format!("%{literal}%");
    let pattern = original.to_lowercase();
    // SQLite's built-in LOWER only folds ASCII. Keep the original spelling
    // searchable when Rust also lowercases a non-ASCII character.
    let match_original = kind == DatabaseKind::Sqlite && !original.eq_ignore_ascii_case(&pattern);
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
        if match_original {
            query
                .push(" OR ")
                .push(*column)
                .push(" LIKE ")
                .push_bind(original.clone())
                .push(" ESCAPE '!'");
        }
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
        error: row
            .get::<Option<String>, _>("error")
            .map(crate::mcp::redact_config_error),
        args_summary: crate::mcp::redact_stored_summary(row.get("args_summary")),
        client_ip: row.get("client_ip"),
        created_at: row.get("created_at"),
    }
}

#[cfg(test)]
mod usage_rollup_tests {
    use super::*;
    use crate::rollup::hour_key;
    use chrono::{Duration, DurationRound};
    use std::cell::Cell;

    tokio::task_local! {
        pub(super) static NOW: Cell<DateTime<Utc>>;
    }

    tokio::task_local! {
        pub(super) static INSERTED: std::sync::Arc<tokio::sync::Notify>;
    }

    async fn fixture() -> (tempfile::TempDir, Store, DateTime<Utc>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::connect(&dir.path().join("usage.db")).await.unwrap();
        let hour = Utc::now().duration_trunc(Duration::hours(1)).unwrap() - Duration::hours(2);
        sqlx::query("INSERT INTO client_keys (id, token_hash, name, models, token_limit, max_amount_micros, rpm, tpm) VALUES (1, '', 'client', '[]', 0, 0, 0, 0)")
            .execute(&store.pool).await.unwrap();
        sqlx::query("INSERT INTO requests (id, client_key_id, protocol, model, status, created_at, input_tokens, output_tokens, cost_micros, priced) VALUES ('control', 1, 'openai', 'm', 'success', ?, 10, 5, 7, 1)")
            .bind((hour + Duration::minutes(1)).to_rfc3339())
            .execute(&store.pool).await.unwrap();
        (dir, store, hour)
    }

    async fn dirty(store: &Store, hour: DateTime<Utc>) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM usage_hourly_dirty WHERE hour = ?")
            .bind(hour_key(hour))
            .fetch_one(&store.pool)
            .await
            .unwrap()
    }

    async fn cover_hour(store: &Store, hour: DateTime<Utc>) {
        while store.maintain_usage_rollup_step().await.unwrap() {}
        let start: String =
            sqlx::query_scalar("SELECT value FROM usage_rollup_meta WHERE key = 'history_through'")
                .fetch_one(&store.pool)
                .await
                .unwrap();
        assert_eq!(start, hour_key(hour));
        assert_eq!(dirty(store, hour).await, 0);
        let count: i64 = sqlx::query_scalar(
            "SELECT requests FROM usage_hourly WHERE dimension = 'model' AND hour = ?",
        )
        .bind(hour_key(hour))
        .fetch_one(&store.pool)
        .await
        .unwrap();
        assert_eq!(count, 1);
    }

    async fn check_totals(store: &Store, hour: DateTime<Utc>, pending: i64) {
        let from = hour.to_rfc3339();
        let to = (hour + Duration::hours(1)).to_rfc3339();
        let (count, input, output, cost): (i64, i64, i64, i64) = sqlx::query_as(
            "SELECT COUNT(*), SUM(input_tokens), SUM(output_tokens), SUM(cost_micros) FROM requests WHERE created_at >= ? AND created_at < ?",
        ).bind(&from).bind(&to).fetch_one(&store.pool).await.unwrap();
        assert_eq!(count, 2);
        let usage = store
            .usage_for("custom", "model", Some(&from), Some(&to), None)
            .await
            .unwrap();
        // This fixture has only successful and pending requests. Model usage
        // counts successes, while analytics includes the pending request too.
        assert_eq!(usage["totals"]["requests"], count - pending);
        assert_eq!(usage["totals"]["cost_micros"], cost);
        let totals = store
            .analytics_for("custom", Some(&from), Some(&to), None)
            .await
            .unwrap();
        assert_eq!(totals["requests"], count);
        assert_eq!(totals["in_flight"], pending);
        assert_eq!(totals["input_tokens"], input);
        assert_eq!(totals["output_tokens"], output);
        assert_eq!(totals["cost_micros"], cost);
        assert_eq!(dirty(store, hour).await, pending);
    }

    #[tokio::test]
    async fn both_request_entries_repair_an_hour_rolled_while_waiting() {
        for supplied in [true, false] {
            let (_dir, store, hour) = fixture().await;
            let end = hour + Duration::hours(1);
            NOW.scope(Cell::new(end - Duration::milliseconds(1)), async {
                let request = async {
                    if supplied {
                        store
                            .begin_request_with_id("late", 1, ProviderProtocol::OpenAI, "m")
                            .await
                    } else {
                        store.begin_request(1, ProviderProtocol::OpenAI, "m").await
                    }
                };
                tokio::pin!(request);
                // Stop after capturing created_at, before acquiring a connection.
                assert!(futures_util::poll!(&mut request).is_pending());
                cover_hour(&store, hour).await;
                NOW.with(|now| now.set(end));
                let id = request.await.unwrap();
                if supplied {
                    assert_eq!(id, "late");
                } else {
                    assert!(Uuid::parse_str(&id).is_ok());
                }
                assert_eq!(dirty(&store, hour).await, 1);
                check_totals(&store, hour, 1).await;
                store
                    .finish_request_with_cost(&id, "success", 3, 2, Some(11), 1, 0, 0)
                    .await
                    .unwrap();
                check_totals(&store, hour, 0).await;
                check_totals(&store, hour, 0).await;
            })
            .await;
        }
    }

    #[tokio::test]
    async fn failed_late_marker_rolls_back_the_pending_request() {
        let (_dir, store, hour) = fixture().await;
        cover_hour(&store, hour).await;
        sqlx::query("CREATE TRIGGER fail_marker BEFORE INSERT ON usage_hourly_dirty BEGIN SELECT RAISE(ABORT, 'marker failed'); END")
            .execute(&store.pool).await.unwrap();
        let error = store
            .insert_pending_at("late", 1, ProviderProtocol::OpenAI, "m", hour)
            .await
            .unwrap_err();
        assert!(error.contains("marker failed"));
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM requests WHERE id = 'late'")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(count, 0);
        cover_hour(&store, hour).await;
    }

    #[tokio::test]
    async fn rollup_started_during_insert_sees_the_pending_row() {
        let (_dir, store, hour) = fixture().await;
        let inserted = std::sync::Arc::new(tokio::sync::Notify::new());
        let request = INSERTED.scope(
            inserted.clone(),
            NOW.scope(
                Cell::new(hour),
                store.begin_request(1, ProviderProtocol::OpenAI, "m"),
            ),
        );
        tokio::pin!(request);
        tokio::select! {
            biased;
            _ = &mut request => panic!("insert did not pause"),
            () = inserted.notified() => {}
        }
        let step = store.maintain_usage_rollup_step();
        tokio::pin!(step);
        assert!(futures_util::poll!(&mut step).is_pending());
        assert!(store.rollup_lock.try_lock().is_err());
        // The writer must be able to finish even with the rollup lock held.
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut request)
            .await
            .unwrap()
            .unwrap();
        step.await.unwrap();
        while store.maintain_usage_rollup_step().await.unwrap() {}
        assert_eq!(dirty(&store, hour).await, 1);
        check_totals(&store, hour, 1).await;
    }

    #[tokio::test]
    async fn same_hour_needs_no_marker_and_late_writes_share_one_across_midnight() {
        let (_dir, store, _) = fixture().await;
        let midnight = Utc::now().duration_trunc(Duration::days(1)).unwrap();
        let before = midnight - Duration::seconds(1);
        NOW.scope(Cell::new(midnight), async {
            let insert = |id: &'static str, at| {
                store.insert_pending_at(id, 1, ProviderProtocol::OpenAI, "m", at)
            };
            insert("current", midnight).await.unwrap();
            assert_eq!(dirty(&store, midnight).await, 0);
            insert("first", before).await.unwrap();
            insert("second", before).await.unwrap();
            assert!(insert("first", before).await.is_err());
            assert_eq!(dirty(&store, before).await, 1);
        })
        .await;
    }
}
