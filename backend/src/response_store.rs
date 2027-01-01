use crate::database::DatabaseKind;
use serde_json::{Value, json};
use sqlx::Row;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct StoredResponse {
    pub id: String,
    pub model: String,
    pub status: String,
    pub created_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub background: bool,
    pub conversation_id: Option<String>,
    pub previous_response_id: Option<String>,
    pub request_json: Value,
    pub response_json: Option<Value>,
    pub input_items: Vec<Value>,
    pub output_items: Vec<Value>,
    pub stream_events: Vec<Value>,
    pub cancel_requested: bool,
}

/// Responses a worker still owns. Terminal outcomes must never be overwritten.
const ACTIVE_STATUSES: &str = "status IN ('queued','in_progress')";

fn unix_seconds(date: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(date)
        .ok()
        .map(|date| date.timestamp())
}

// Old snapshots contain zeroes or omit dates. Use the row's original dates,
// never the time of the read, and preserve valid (including fractional) values.
fn restore_response_dates(value: &mut Value, created_at: Option<i64>, completed_at: Option<i64>) {
    if value["object"] != "response" {
        return;
    }
    if value["created_at"].as_f64().is_none_or(|time| time <= 0.0) {
        value["created_at"] = json!(created_at);
    }
    if value["status"] != "completed" {
        value["completed_at"] = Value::Null;
    } else if value["completed_at"]
        .as_f64()
        .is_none_or(|time| time <= 0.0)
    {
        value["completed_at"] = json!(completed_at);
    }
}

/// Merge terminal status (and an optional error object) into the stored body
/// in Rust instead of SQL JSON functions, which are not portable across the
/// supported databases. A missing column stays missing; a non-object body is
/// left untouched, matching `json_set` on a scalar/array root.
fn response_json_with_status(
    response_json: Option<String>,
    status: &str,
    error: Option<Value>,
) -> Result<Option<String>, String> {
    let Some(response_json) = response_json else {
        return Ok(None);
    };
    let mut value: Value =
        serde_json::from_str(&response_json).map_err(|error| error.to_string())?;
    if let Some(object) = value.as_object_mut() {
        object.insert("status".into(), Value::String(status.into()));
        if let Some(error) = error {
            object.insert("error".into(), error);
        }
    }
    serde_json::to_string(&value)
        .map(Some)
        .map_err(|error| error.to_string())
}

/// Build the persisted failure body for an orphaned background response.
/// Existing object bodies keep their fields and gain the failed status/error;
/// missing or malformed bodies are rebuilt so a restart never leaves a poll
/// placeholder without an explicit persisted error.
fn failed_orphan_response_json(
    id: &str,
    model: &str,
    background: bool,
    conversation_id: Option<&str>,
    previous_response_id: Option<&str>,
    output_items_json: &str,
    response_json: Option<&str>,
) -> Value {
    let error = json!({
        "code": "server_error",
        "message": "Response interrupted by gateway restart",
    });
    if let Some(raw) = response_json
        && let Ok(mut value) = serde_json::from_str::<Value>(raw)
        && let Some(object) = value.as_object_mut()
    {
        object.insert("status".into(), "failed".into());
        object.insert("error".into(), error);
        return value;
    }
    let output: Vec<Value> = serde_json::from_str(output_items_json).unwrap_or_default();
    let response_id = if id.starts_with("resp_") {
        id.to_string()
    } else {
        format!("resp_{id}")
    };
    json!({
        "id": response_id,
        "object": "response",
        "status": "failed",
        "output": output,
        "model": model,
        "background": background,
        "store": true,
        "previous_response_id": previous_response_id,
        "conversation": conversation_id.map(|id| json!({"id": id})),
        "error": error,
        "incomplete_details": null,
        "usage": null,
    })
}

/// An item cursor must resolve to one row in the requested conversation.
pub(crate) const INVALID_CONVERSATION_ITEM_CURSOR: &str = "invalid conversation item cursor";
/// Stored identifiers that are shared by historical rows cannot address a
/// single public item; callers must report them instead of guessing a row.
pub(crate) const AMBIGUOUS_CONVERSATION_ITEM: &str = "conversation item id is ambiguous";

#[derive(Debug)]
pub enum AppendConversationError {
    InvalidItem(String),
    NotFound,
    Storage(sqlx::Error),
}

impl std::fmt::Display for AppendConversationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidItem(message) => formatter.write_str(message),
            Self::NotFound => formatter.write_str("conversation not found"),
            Self::Storage(error) => error.fmt(formatter),
        }
    }
}

// A deleted tail position can be reused. Persist a fresh ID with the JSON and
// item_id on insert, reserving position-based fallbacks for historical data.
fn new_conversation_item_id() -> String {
    format!("item_{}", uuid::Uuid::new_v4().simple())
}

fn synthetic_conversation_item_id(conversation: &str, position: i64) -> String {
    format!("item_{conversation}_{position}")
}

fn conversation_item(
    mut item: Value,
    fallback_id: impl FnOnce() -> String,
) -> Result<Value, String> {
    let object = item
        .as_object_mut()
        .ok_or("conversation items must be objects")?;
    if object
        .get("id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        object.insert("id".into(), fallback_id().into());
    }
    Ok(item)
}

/// Public identity of one stored conversation row. Historical rows may repeat
/// an explicit item id; those rows get a position-derived public id while
/// unique explicit ids (and id-less synthetic ids) remain unchanged.
struct ConversationItemIdentity {
    position: i64,
    stored_id: Option<String>,
    public_id: String,
}

fn conversation_item_identities(
    conversation: &str,
    rows: Vec<(i64, Option<String>)>,
) -> Vec<ConversationItemIdentity> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (_, stored_id) in &rows {
        if let Some(id) = stored_id.as_deref().filter(|id| !id.is_empty()) {
            *counts.entry(id.to_string()).or_default() += 1;
        }
    }
    // A duplicated stored id never answers under its raw form, so it cannot
    // collide with the survivor that claims the raw id after a delete. Its
    // rows get public ids suffixed by their position: `id_{position+1}`.
    // Deleting one duplicate leaves the survivors' suffixes unchanged
    // (positions never move), so cursors issued earlier keep resolving
    // (#555).
    let mut used: HashSet<String> = HashSet::new();
    rows.into_iter()
        .map(|(position, stored_id)| {
            let stored_id = stored_id.filter(|id| !id.is_empty());
            let base = match stored_id.as_deref() {
                Some(id) if counts.get(id) == Some(&1) => id.to_string(),
                Some(id) => format!("{id}_{}", position + 1),
                None => synthetic_conversation_item_id(conversation, position),
            };
            let mut candidate = base.clone();
            let mut suffix = 1;
            while used.contains(&candidate) {
                candidate = format!("{base}_{suffix}");
                suffix += 1;
            }
            used.insert(candidate.clone());
            ConversationItemIdentity {
                position,
                stored_id,
                public_id: candidate,
            }
        })
        .collect()
}

fn resolve_conversation_item_id<'a>(
    identities: &'a [ConversationItemIdentity],
    requested: &str,
) -> Result<Option<&'a ConversationItemIdentity>, String> {
    if let Some(identity) = identities
        .iter()
        .find(|identity| identity.public_id == requested)
    {
        return Ok(Some(identity));
    }
    let mut historical = identities
        .iter()
        .filter(|identity| identity.stored_id.as_deref() == Some(requested));
    let Some(first) = historical.next() else {
        // A cursor issued while a stored id was duplicated carries that row's
        // position suffix. Deleting one duplicate makes the survivor the only
        // row with that stored id, so it answers under the raw id — but the
        // old suffixed cursor must keep resolving (#555).
        return Ok(identities.iter().find(|identity| {
            identity
                .stored_id
                .as_deref()
                .is_some_and(|id| format!("{id}_{}", identity.position + 1) == requested)
        }));
    };
    if historical.next().is_some() {
        return Err(AMBIGUOUS_CONVERSATION_ITEM.to_string());
    }
    Ok(Some(first))
}

fn public_conversation_item(mut item: Value, public_id: &str) -> Result<Value, String> {
    let object = item
        .as_object_mut()
        .ok_or("conversation items must be objects")?;
    object.insert("id".into(), public_id.to_string().into());
    Ok(item)
}

impl super::Store {
    /// Return the same creation instant as the persisted RFC3339 date, in API seconds.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_response(
        &self,
        client_key_id: i64,
        id: &str,
        model: &str,
        background: bool,
        conversation_id: Option<&str>,
        previous_response_id: Option<&str>,
        request_json: &Value,
        input_items: &[Value],
    ) -> Result<i64, String> {
        let created = chrono::Utc::now();
        let now = created.to_rfc3339();
        sqlx::query("INSERT INTO api_responses (id,client_key_id,model,status,background,conversation_id,previous_response_id,request_json,input_items_json,created_at,updated_at) VALUES (?,?,?,?,?,?,?,?,?,?,?)")
            .bind(id).bind(client_key_id).bind(model).bind("queued").bind(background).bind(conversation_id).bind(previous_response_id)
            .bind(request_json.to_string()).bind(serde_json::to_string(input_items).map_err(|e| e.to_string())?).bind(&now).bind(&now)
            .execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(created.timestamp())
    }
    pub async fn update_response(
        &self,
        client_key_id: i64,
        id: &str,
        status: &str,
        response_json: &Value,
        output_items: &[Value],
        events: &[Value],
    ) -> Result<bool, String> {
        let Some(transaction) = self
            .prepare_response(
                client_key_id,
                id,
                status,
                response_json,
                output_items,
                events,
            )
            .await?
        else {
            return Ok(false);
        };
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())?;
        Ok(true)
    }

    /// Streaming callers commit the response, replay and conversation together
    /// with the request and quota, so a rejected settlement cannot be replayed.
    pub(crate) async fn prepare_response(
        &self,
        client_key_id: i64,
        id: &str,
        status: &str,
        response_json: &Value,
        output_items: &[Value],
        events: &[Value],
    ) -> Result<Option<crate::database::DatabaseTransaction<'_>>, String> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        let lock = if self.pool.kind() == DatabaseKind::Sqlite {
            ""
        } else {
            " FOR UPDATE"
        };
        // Cast the status placeholder: PostgreSQL cannot infer a type for a
        // parameter compared to a bare string literal, and MySQL rejects the
        // PostgreSQL `TEXT` cast target.
        let cancelled_status = match self.pool.kind() {
            DatabaseKind::MySql => "CAST(? AS CHAR)='cancelled'",
            _ => "CAST(? AS TEXT)='cancelled'",
        };
        let row = sqlx::query(&format!("SELECT conversation_id,input_items_json FROM api_responses WHERE id=? AND client_key_id=? AND ((NOT cancel_requested AND status IN ('queued','in_progress')) OR ({cancelled_status} AND status='cancelled')){lock}"))
            .bind(id).bind(client_key_id).bind(status)
            .fetch_optional(&mut transaction).await.map_err(|error| error.to_string())?;
        let Some(row) = row else {
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
            return Ok(None);
        };
        sqlx::query("UPDATE api_responses SET status=?,response_json=?,output_items_json=?,stream_events_json=?,updated_at=? WHERE id=? AND client_key_id=?")
            .bind(status).bind(response_json.to_string()).bind(serde_json::to_string(output_items).map_err(|error| error.to_string())?).bind(serde_json::to_string(events).map_err(|error| error.to_string())?).bind(chrono::Utc::now().to_rfc3339()).bind(id).bind(client_key_id)
            .execute(&mut transaction).await.map_err(|error| error.to_string())?;
        if matches!(status, "completed" | "incomplete")
            && let Some(conversation) = row.get::<Option<String>, _>("conversation_id")
        {
            let mut items: Vec<Value> = serde_json::from_str(row.get("input_items_json"))
                .map_err(|error| error.to_string())?;
            items.extend_from_slice(output_items);
            self.append_conversation_items_tx(
                &mut transaction,
                client_key_id,
                &conversation,
                &items,
            )
            .await
            .map_err(|error| error.to_string())?;
        }
        Ok(Some(transaction))
    }
    pub async fn response(
        &self,
        client_key_id: i64,
        id: &str,
    ) -> Result<Option<StoredResponse>, String> {
        let row = sqlx::query("SELECT * FROM api_responses WHERE id=? AND client_key_id=?")
            .bind(id)
            .bind(client_key_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        row.map(|row| {
            let parse = |key: &str| {
                serde_json::from_str::<Value>(row.get::<&str, _>(key)).map_err(|e| e.to_string())
            };
            let parse_array = |key: &str| {
                serde_json::from_str::<Vec<Value>>(row.get::<&str, _>(key))
                    .map_err(|e| e.to_string())
            };
            let status: String = row.get("status");
            let created_at = unix_seconds(row.get("created_at"));
            let completed_at = if status == "completed" {
                unix_seconds(row.get("updated_at"))
            } else {
                None
            };
            let mut response_json = row
                .get::<Option<&str>, _>("response_json")
                .map(serde_json::from_str)
                .transpose()
                .map_err(|e| e.to_string())?;
            if let Some(value) = &mut response_json {
                restore_response_dates(value, created_at, completed_at);
            }
            let mut stream_events = parse_array("stream_events_json")?;
            for event in &mut stream_events {
                if let Some(value) = event.get_mut("response") {
                    restore_response_dates(value, created_at, completed_at);
                }
            }
            Ok(StoredResponse {
                id: row.get("id"),
                model: row.get("model"),
                status,
                created_at,
                completed_at,
                background: row.get("background"),
                conversation_id: row.get("conversation_id"),
                previous_response_id: row.get("previous_response_id"),
                request_json: parse("request_json")?,
                response_json,
                input_items: parse_array("input_items_json")?,
                output_items: parse_array("output_items_json")?,
                stream_events,
                cancel_requested: row.get("cancel_requested"),
            })
        })
        .transpose()
    }
    pub async fn update_response_json(
        &self,
        client_key_id: i64,
        id: &str,
        status: &str,
        response_json: &Value,
    ) -> Result<(), String> {
        sqlx::query("UPDATE api_responses SET status=?,response_json=?,updated_at=? WHERE id=? AND client_key_id=? AND NOT cancel_requested").bind(status).bind(response_json.to_string()).bind(chrono::Utc::now().to_rfc3339()).bind(id).bind(client_key_id).execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(())
    }
    async fn recover_orphaned_responses_tx(
        &self,
        transaction: &mut crate::database::DatabaseTransaction<'_>,
    ) -> Result<u64, String> {
        let lock = if self.pool.kind() == DatabaseKind::Sqlite {
            ""
        } else {
            " FOR UPDATE"
        };
        let rows = sqlx::query(&format!(
            "SELECT id,client_key_id,model,background,conversation_id,previous_response_id,response_json,output_items_json,created_at FROM api_responses WHERE NOT cancel_requested AND {ACTIVE_STATUSES} ORDER BY id LIMIT 16{lock}"
        ))
        .fetch_all(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
        let mut recovered = 0;
        for row in rows {
            let id: String = row.get("id");
            let client_key_id: i64 = row.get("client_key_id");
            let model: String = row.get("model");
            let background: bool = row.get("background");
            let conversation_id: Option<String> = row.get("conversation_id");
            let previous_response_id: Option<String> = row.get("previous_response_id");
            let response_json: Option<String> = row.get("response_json");
            let output_items_json: &str = row.get("output_items_json");
            let mut body = failed_orphan_response_json(
                &id,
                &model,
                background,
                conversation_id.as_deref(),
                previous_response_id.as_deref(),
                output_items_json,
                response_json.as_deref(),
            );
            restore_response_dates(&mut body, unix_seconds(row.get("created_at")), None);
            // Terminal outcomes and cancellation stay untouched: only rows
            // still owned by a vanished worker are transitioned.
            let result = sqlx::query(&format!(
                "UPDATE api_responses SET status='failed',response_json=?,updated_at=? WHERE id=? AND client_key_id=? AND NOT cancel_requested AND {ACTIVE_STATUSES}"
            ))
            .bind(body.to_string())
            .bind(chrono::Utc::now().to_rfc3339())
            .bind(id)
            .bind(client_key_id)
            .execute(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?;
            recovered += result.rows_affected();
        }
        Ok(recovered)
    }
    /// Startup recovery for responses whose worker died with the previous
    /// process: queued/in_progress rows become explicit failed JSON bodies.
    /// Cancelled and already-terminal rows are never overwritten, and no work
    /// is resubmitted.
    pub async fn recover_orphaned_responses(&self) -> Result<u64, String> {
        let mut total = 0;
        loop {
            let mut transaction = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|error| error.to_string())?;
            let recovered = self.recover_orphaned_responses_tx(&mut transaction).await?;
            transaction
                .commit()
                .await
                .map_err(|error| error.to_string())?;
            total += recovered;
            if recovered == 0 {
                return Ok(total);
            }
        }
    }
    pub async fn response_status(
        &self,
        client_key_id: i64,
        id: &str,
        status: &str,
    ) -> Result<(), String> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        if let Some(body) = self
            .guarded_response_json(&mut transaction, client_key_id, id, "NOT cancel_requested")
            .await?
        {
            let body = response_json_with_status(body, status, None)?;
            sqlx::query("UPDATE api_responses SET status=?,response_json=?,updated_at=? WHERE id=? AND client_key_id=? AND NOT cancel_requested")
                .bind(status).bind(body).bind(chrono::Utc::now().to_rfc3339()).bind(id).bind(client_key_id)
                .execute(&mut transaction).await.map_err(|error| error.to_string())?;
        }
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }
    /// Read `response_json` for a row that satisfies `guard` while holding the
    /// write lock the following guarded mutation relies on. SQLite's
    /// `BEGIN IMMEDIATE` already serializes writers; the other engines take a
    /// row lock, so a concurrent body update cannot be overwritten by stale
    /// merged JSON.
    async fn guarded_response_json(
        &self,
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        client_key_id: i64,
        id: &str,
        guard: &str,
    ) -> Result<Option<Option<String>>, String> {
        let lock = if self.pool.kind() == DatabaseKind::Sqlite {
            ""
        } else {
            " FOR UPDATE"
        };
        sqlx::query(&format!(
            "SELECT response_json FROM api_responses WHERE id=? AND client_key_id=? AND {guard}{lock}"
        ))
        .bind(id)
        .bind(client_key_id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|error| error.to_string())
        .map(|row| row.map(|row| row.get::<Option<String>, _>("response_json")))
    }
    async fn fail_active_response_tx(
        &self,
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        client_key_id: i64,
        id: &str,
        guard: &str,
    ) -> Result<(), String> {
        let Some(response_json) = self
            .guarded_response_json(&mut *transaction, client_key_id, id, guard)
            .await?
        else {
            return Ok(());
        };
        let response_json = response_json_with_status(
            response_json,
            "failed",
            Some(json!({"code": "server_error", "message": "Response stream disconnected"})),
        )?;
        // Repeat the guard inside the update: a concurrent terminal write must
        // win over this stale worker result.
        sqlx::query(&format!(
            "UPDATE api_responses SET status='failed',response_json=?,updated_at=? WHERE id=? AND client_key_id=? AND {guard}"
        ))
        .bind(response_json)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(id)
        .bind(client_key_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }
    pub async fn fail_active_response(&self, client_key_id: i64, id: &str) -> Result<(), String> {
        let guard = format!("NOT cancel_requested AND {ACTIVE_STATUSES}");
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        match self
            .fail_active_response_tx(&mut transaction, client_key_id, id, &guard)
            .await
        {
            Ok(()) => transaction
                .commit()
                .await
                .map_err(|error| error.to_string()),
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error)
            }
        }
    }
    async fn request_response_cancel_tx(
        &self,
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        client_key_id: i64,
        id: &str,
        guard: &str,
        error: Option<Value>,
    ) -> Result<bool, String> {
        let Some(response_json) = self
            .guarded_response_json(&mut *transaction, client_key_id, id, guard)
            .await?
        else {
            return Ok(false);
        };
        let response_json = response_json_with_status(response_json, "cancelled", error)?;
        // TRUE keeps the boolean assignment valid on SQLite, PostgreSQL and
        // MySQL (TINYINT(1)); the guard keeps cancellation monotonic.
        let result = sqlx::query(&format!(
            "UPDATE api_responses SET cancel_requested=TRUE,status='cancelled',response_json=?,updated_at=? WHERE id=? AND client_key_id=? AND {guard}"
        ))
        .bind(response_json)
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(id)
        .bind(client_key_id)
        .execute(&mut *transaction)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected() > 0)
    }
    async fn cancel_active_response(
        &self,
        client_key_id: i64,
        id: &str,
        error: Option<Value>,
    ) -> Result<bool, String> {
        let guard = format!("background AND {ACTIVE_STATUSES}");
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        match self
            .request_response_cancel_tx(&mut transaction, client_key_id, id, &guard, error)
            .await
        {
            Ok(cancelled) => {
                transaction
                    .commit()
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(cancelled)
            }
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error)
            }
        }
    }
    /// A client cancellation: the stored body keeps its `error` untouched.
    pub async fn request_response_cancel(
        &self,
        client_key_id: i64,
        id: &str,
    ) -> Result<bool, String> {
        self.cancel_active_response(client_key_id, id, None).await
    }
    /// A maintenance freeze ends a background response the gateway can no
    /// longer poll. The stored body names the cause so clients can tell it
    /// from a cancellation they requested.
    pub async fn interrupt_response_for_maintenance(
        &self,
        client_key_id: i64,
        id: &str,
    ) -> Result<bool, String> {
        self.cancel_active_response(
            client_key_id,
            id,
            Some(json!({"code": "server_error", "message": "interrupted by gateway maintenance"})),
        )
        .await
    }
    pub async fn create_conversation(
        &self,
        client_key_id: i64,
        metadata: &Value,
        items: &[Value],
    ) -> Result<Value, String> {
        let id = format!("conv_{}", uuid::Uuid::new_v4().simple());
        let created = chrono::Utc::now();
        let now = created.to_rfc3339();
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("INSERT INTO conversations (id,client_key_id,metadata_json,created_at,updated_at) VALUES (?,?,?,?,?)").bind(&id).bind(client_key_id).bind(metadata.to_string()).bind(&now).bind(&now).execute(&mut transaction).await.map_err(|e| e.to_string())?;
        for (position, item) in items.iter().enumerate() {
            let item = conversation_item(item.clone(), new_conversation_item_id)?;
            sqlx::query("INSERT INTO conversation_items (conversation_id,position,item_id,item_json) VALUES (?,?,?,?)").bind(&id).bind(position as i64).bind(item.get("id").and_then(Value::as_str)).bind(item.to_string()).execute(&mut transaction).await.map_err(|e| e.to_string())?;
        }
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(
            json!({"id":id,"object":"conversation","created_at":created.timestamp(),"metadata":metadata}),
        )
    }
    pub async fn conversation(
        &self,
        client_key_id: i64,
        id: &str,
    ) -> Result<Option<Value>, String> {
        let row = sqlx::query(
            "SELECT metadata_json,created_at FROM conversations WHERE id=? AND client_key_id=?",
        )
        .bind(id)
        .bind(client_key_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        row.map(|row| {
            let metadata = serde_json::from_str::<Value>(row.get("metadata_json"))
                .map_err(|e| e.to_string())?;
            Ok(json!({"id":id,"object":"conversation","created_at":unix_seconds(row.get("created_at")),"metadata":metadata}))
        }).transpose()
    }
    pub async fn update_conversation(
        &self,
        client_key_id: i64,
        id: &str,
        metadata: &Value,
    ) -> Result<bool, String> {
        let result = sqlx::query(
            "UPDATE conversations SET metadata_json=?,updated_at=? WHERE id=? AND client_key_id=?",
        )
        .bind(metadata.to_string())
        .bind(chrono::Utc::now().to_rfc3339())
        .bind(id)
        .bind(client_key_id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() > 0)
    }
    pub async fn delete_conversation(&self, client_key_id: i64, id: &str) -> Result<bool, String> {
        let result = sqlx::query("DELETE FROM conversations WHERE id=? AND client_key_id=?")
            .bind(id)
            .bind(client_key_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() > 0)
    }
    pub async fn append_conversation_items(
        &self,
        client_key_id: i64,
        id: &str,
        items: &[Value],
    ) -> Result<Vec<Value>, AppendConversationError> {
        let mut transaction = self
            .pool
            .begin()
            .await
            .map_err(AppendConversationError::Storage)?;
        let inserted = self
            .append_conversation_items_tx(&mut transaction, client_key_id, id, items)
            .await?;
        transaction
            .commit()
            .await
            .map_err(AppendConversationError::Storage)?;
        Ok(inserted)
    }
    async fn append_conversation_items_tx(
        &self,
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        client_key_id: i64,
        id: &str,
        items: &[Value],
    ) -> Result<Vec<Value>, AppendConversationError> {
        let items = items
            .iter()
            .map(|item| conversation_item(item.clone(), new_conversation_item_id))
            .collect::<Result<Vec<_>, _>>()
            .map_err(AppendConversationError::InvalidItem)?;
        let result =
            sqlx::query("UPDATE conversations SET updated_at=? WHERE id=? AND client_key_id=?")
                .bind(chrono::Utc::now().to_rfc3339())
                .bind(id)
                .bind(client_key_id)
                .execute(&mut *transaction)
                .await
                .map_err(AppendConversationError::Storage)?;
        if result.rows_affected() == 0 {
            return Err(AppendConversationError::NotFound);
        }
        let next: i64 = sqlx::query(
            "SELECT COALESCE(MAX(position)+1,0) FROM conversation_items WHERE conversation_id=?",
        )
        .bind(id)
        .fetch_one(&mut *transaction)
        .await
        .map_err(AppendConversationError::Storage)?
        .get(0);
        for (offset, item) in items.iter().enumerate() {
            sqlx::query("INSERT INTO conversation_items (conversation_id,position,item_id,item_json) VALUES (?,?,?,?)").bind(id).bind(next + offset as i64).bind(item.get("id").and_then(Value::as_str)).bind(item.to_string()).execute(&mut *transaction).await.map_err(AppendConversationError::Storage)?;
        }
        Ok(items)
    }
    /// Load stored history in stable row order. Internal response expansion must not
    /// use caller-controlled item IDs as a pagination cursor.
    pub(crate) async fn conversation_history(
        &self,
        client_key_id: i64,
        id: &str,
    ) -> Result<Option<Vec<Value>>, String> {
        if self.conversation(client_key_id, id).await?.is_none() {
            return Ok(None);
        }
        let rows = sqlx::query(
            "SELECT position,item_json FROM conversation_items WHERE conversation_id=? ORDER BY position ASC",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        rows.into_iter()
            .map(|row| {
                let position = row.get("position");
                let item = serde_json::from_str(row.get::<&str, _>("item_json"))
                    .map_err(|error| error.to_string())?;
                conversation_item(item, || synthetic_conversation_item_id(id, position))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some)
    }
    async fn conversation_item_identities(
        &self,
        client_key_id: i64,
        id: &str,
    ) -> Result<Option<Vec<ConversationItemIdentity>>, String> {
        if self.conversation(client_key_id, id).await?.is_none() {
            return Ok(None);
        }
        let rows = sqlx::query(
            "SELECT position,item_id FROM conversation_items WHERE conversation_id=? ORDER BY position ASC",
        )
        .bind(id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let rows: Vec<(i64, Option<String>)> = rows
            .into_iter()
            .map(|row| (row.get("position"), row.get("item_id")))
            .collect();
        Ok(Some(conversation_item_identities(id, rows)))
    }
    pub async fn conversation_items(
        &self,
        client_key_id: i64,
        id: &str,
        limit: i64,
        descending: bool,
        after: Option<&str>,
    ) -> Result<Option<Vec<Value>>, String> {
        let Some(identities) = self.conversation_item_identities(client_key_id, id).await? else {
            return Ok(None);
        };
        let after_position = match after {
            Some(after) => Some(
                resolve_conversation_item_id(&identities, after)?
                    .ok_or_else(|| INVALID_CONVERSATION_ITEM_CURSOR.to_string())?
                    .position,
            ),
            None => None,
        };
        Ok(Some(
            self.conversation_item_rows(id, limit, descending, after_position, &identities)
                .await?
                .into_iter()
                .map(|(_, item)| item)
                .collect(),
        ))
    }
    async fn conversation_item_rows(
        &self,
        id: &str,
        limit: i64,
        descending: bool,
        after_position: Option<i64>,
        identities: &[ConversationItemIdentity],
    ) -> Result<Vec<(i64, Value)>, String> {
        let order = if descending { "DESC" } else { "ASC" };
        let comparison = if descending { "<" } else { ">" };
        // Compose the cursor predicate instead of testing `? IS NULL`:
        // PostgreSQL cannot infer the type of a parameter used only in
        // `? IS NULL`.
        let mut statement =
            "SELECT position,item_json FROM conversation_items WHERE conversation_id=?".to_string();
        if after_position.is_some() {
            statement.push_str(&format!(" AND position {comparison} ?"));
        }
        statement.push_str(&format!(" ORDER BY position {order} LIMIT ?"));
        let mut query = sqlx::query(&statement).bind(id);
        if let Some(after_position) = after_position {
            query = query.bind(after_position);
        }
        let rows = query
            .bind(limit.clamp(1, 101))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                let position: i64 = row.get("position");
                let public_id = identities
                    .binary_search_by_key(&position, |identity| identity.position)
                    .ok()
                    .map(|index| identities[index].public_id.as_str())
                    .ok_or("conversation item identity unavailable")?;
                let item = serde_json::from_str(row.get::<&str, _>("item_json"))
                    .map_err(|error| error.to_string())?;
                Ok((position, public_conversation_item(item, public_id)?))
            })
            .collect::<Result<Vec<_>, String>>()
    }

    pub async fn delete_conversation_item(
        &self,
        client_key_id: i64,
        id: &str,
        item_id: &str,
    ) -> Result<Option<Value>, String> {
        let Some(identities) = self.conversation_item_identities(client_key_id, id).await? else {
            return Ok(None);
        };
        let Some(identity) = resolve_conversation_item_id(&identities, item_id)? else {
            return Ok(None);
        };
        let position = identity.position;
        let row = sqlx::query(
            "SELECT item_json FROM conversation_items WHERE conversation_id=? AND position=?",
        )
        .bind(id)
        .bind(position)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some(row) = row else {
            return Ok(None);
        };
        let value = public_conversation_item(
            serde_json::from_str(row.get::<&str, _>("item_json")).map_err(|e| e.to_string())?,
            &identity.public_id,
        )?;
        // A concurrent delete and append can replace this position after lookup.
        let result = sqlx::query(
            "DELETE FROM conversation_items WHERE conversation_id=? AND position=? AND COALESCE(item_id,'')=?",
        )
        .bind(id)
        .bind(position)
        .bind(identity.stored_id.as_deref().unwrap_or_default())
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        match result.rows_affected() {
            1 => Ok(Some(value)),
            0 => Ok(None),
            affected => Err(format!(
                "conversation item deletion affected {affected} rows"
            )),
        }
    }
}
