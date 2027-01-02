//! OpenAI-compatible auxiliary endpoints: embeddings, rerank, moderations,
//! image generation/editing, speech, transcription/translation, video and
//! music generation, and search. JSON text uses the inference privacy policy.
//! Multipart uploads retain their existing metadata-only request logs.
//! Only OpenAI/OpenAIResponses providers serve these endpoints. Async video
//! and Suno tasks expose gateway IDs mapped to their submitting endpoint/key
//! and upstream ID, so independent upstream task counters never alias.
use crate::{
    ProviderProtocol, Store, privacy,
    server::{
        AppState, ProtocolCredential, error, extract_credential, model_allowed, multipart_error,
        route_for_model, with_privacy_warning,
    },
};
use axum::{
    Router,
    body::Bytes,
    extract::{Multipart, Path, State, connect_info::ConnectInfo},
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/embeddings", post(embeddings))
        .route("/v1/rerank", post(rerank))
        .route("/v1/moderations", post(moderations))
        .route("/v1/images/generations", post(image_generations))
        .route("/v1/images/edits", post(image_edits))
        .route("/v1/audio/speech", post(speech))
        .route("/v1/audio/transcriptions", post(transcriptions))
        .route("/v1/audio/translations", post(translations))
        .route("/v1/videos", post(video_create))
        .route("/v1/videos/{task_id}", get(video_poll))
        .route("/v1/video/generations", post(video_generations))
        .route(
            "/v1/video/generations/{task_id}",
            get(video_generations_poll),
        )
        .route("/v1/search", post(search))
        .route("/v1/alpha/search", post(alpha_search))
        .route("/v1/tools/search", post(tools_search))
        .route("/v1/tools/fetch", post(tools_fetch))
        .route("/suno/submit/{action}", post(suno_submit))
        .route("/suno/fetch", post(suno_fetch))
        .route("/suno/fetch/{task_id}", get(suno_poll))
}

/// A prepared client request, independent of which upstream attempt serves it.
struct Prepared {
    /// Path relative to the provider endpoint (`embeddings`) or, for Suno,
    /// relative to the endpoint with its trailing `/v1` stripped.
    path: String,
    suno: bool,
    get: bool,
    payload: Payload,
    model: Option<String>,
    /// Submit endpoints that create a pollable upstream task.
    task_kind: Option<&'static str>,
    /// Polls must resolve a task owned by this client.
    required_task: Option<String>,
    /// Every requested batch task must belong to this client and channel.
    batch_tasks: Vec<String>,
}
impl Prepared {
    /// A non-idempotent upstream call that may create a billable job. Once it
    /// has been sent, the gateway must never replay it on a transport failure.
    fn is_submission(&self) -> bool {
        !self.get
            && (self.task_kind.is_some()
                || matches!(
                    self.path.as_str(),
                    "images/generations"
                        | "images/edits"
                        | "audio/speech"
                        | "audio/transcriptions"
                        | "audio/translations"
                ))
    }

    /// Only after receiving a successful upstream response. A local 5xx can
    /// otherwise cause clients to repeat an already billable submission.
    fn error_after_success(&self, status: StatusCode, message: &str) -> Response {
        if !self.is_submission() {
            return error(status, message);
        }
        let mut response = crate::admin::coded_error(status, "upstream_outcome_unknown", message);
        response.headers_mut().insert(
            "x-should-retry",
            axum::http::HeaderValue::from_static("false"),
        );
        response
    }

    /// Sync the checked JSON before logging and estimating the outgoing body.
    /// Only the upstream copy uses provider task IDs.
    fn finalize_payload(
        &mut self,
        redact: bool,
        log: bool,
        task_mappings: &[(String, String)],
    ) -> serde_json::Result<Option<String>> {
        Ok(match &mut self.payload {
            Payload::None => None,
            Payload::Json { bytes, value } => {
                if redact {
                    *bytes = Bytes::from(serde_json::to_vec(value)?);
                }
                let client_body =
                    log.then(|| crate::relay::capped_body(&String::from_utf8_lossy(bytes)));
                if !self.batch_tasks.is_empty() {
                    value["ids"] =
                        json!(task_mappings.iter().map(|(id, _)| id).collect::<Vec<_>>());
                    *bytes = Bytes::from(serde_json::to_vec(value)?);
                }
                client_body
            }
            Payload::Parts(parts) => log.then(|| {
                let fields: Vec<_> = parts.iter().map(|part| &part.name).collect();
                crate::relay::capped_body(&json!({"model":self.model,"fields":fields}).to_string())
            }),
        })
    }
}

enum Payload {
    None,
    Json { bytes: Bytes, value: Value },
    Parts(Vec<Part>),
}
struct Part {
    name: String,
    file_name: Option<String>,
    content_type: Option<String>,
    bytes: Vec<u8>,
}
impl Payload {
    /// Wire size of the outbound body, for the context-fit token estimate.
    fn size(&self) -> usize {
        match self {
            Payload::None => 0,
            Payload::Json { bytes, .. } => bytes.len(),
            Payload::Parts(parts) => parts.iter().map(|part| part.bytes.len()).sum(),
        }
    }
}
#[derive(sqlx::FromRow)]
struct TaskRow {
    provider_id: i64,
    provider_key_id: Option<i64>,
    model: String,
    upstream_task_id: String,
    endpoint: Option<String>,
}

#[derive(Debug)]
enum BoundedBodyError {
    Read,
    TooLarge,
}

/// Recorded and reported when an auxiliary submission may have been accepted
/// upstream but the attempt failed before the outcome was known.
const OUTCOME_UNKNOWN: &str = "upstream outcome unknown; the task may already exist";

struct TaskBindingGuard {
    store: Store,
    task_id: String,
    armed: bool,
}

impl TaskBindingGuard {
    fn new(store: Store, task_id: String) -> Self {
        Self {
            store,
            task_id,
            armed: true,
        }
    }

    fn keep(&mut self) {
        self.armed = false;
    }
}

impl Drop for TaskBindingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let pool = self.store.pool.clone();
        let task_id = self.task_id.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = sqlx::query("DELETE FROM auxiliary_tasks WHERE task_id = ?")
                    .bind(task_id)
                    .execute(&pool)
                    .await;
            });
        }
    }
}

async fn read_bounded_body(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, BoundedBodyError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| BoundedBodyError::Read)? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(BoundedBodyError::TooLarge);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn json_body(body: Bytes) -> Result<Value, Box<Response>> {
    serde_json::from_slice(&body)
        .map_err(|_| Box::new(error(StatusCode::BAD_REQUEST, "invalid JSON body")))
}

fn body_model(value: &Value) -> Option<String> {
    value
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
}
fn json_prepared(
    path: &str,
    task_kind: Option<&'static str>,
    body: Bytes,
    value: Value,
) -> Prepared {
    Prepared {
        path: path.into(),
        suno: false,
        get: false,
        model: body_model(&value),
        payload: Payload::Json { bytes: body, value },
        task_kind,
        required_task: None,
        batch_tasks: Vec::new(),
    }
}

async fn embeddings(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("embeddings", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn rerank(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("rerank", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn moderations(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("moderations", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn image_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("images/generations", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn speech(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("audio/speech", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn search(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("search", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn alpha_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("alpha/search", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn tools_search(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("tools/search", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn tools_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("tools/fetch", None, body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn video_create(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("videos", Some("video"), body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn video_generations(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let prepared = json_prepared("video/generations", Some("video"), body, value);
    forward(state, headers, peer.ip(), prepared).await
}
async fn video_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task_id): Path<String>,
) -> Response {
    let prepared = Prepared {
        path: "videos".into(),
        suno: false,
        get: true,
        payload: Payload::None,
        model: None,
        task_kind: None,
        required_task: Some(task_id),
        batch_tasks: Vec::new(),
    };
    forward(state, headers, peer.ip(), prepared).await
}
async fn video_generations_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task_id): Path<String>,
) -> Response {
    let prepared = Prepared {
        path: "video/generations".into(),
        suno: false,
        get: true,
        payload: Payload::None,
        model: None,
        task_kind: None,
        required_task: Some(task_id),
        batch_tasks: Vec::new(),
    };
    forward(state, headers, peer.ip(), prepared).await
}
async fn suno_submit(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(action): Path<String>,
    body: Bytes,
) -> Response {
    if action.is_empty()
        || !action
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return error(StatusCode::BAD_REQUEST, "invalid Suno action");
    }
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let mut prepared = json_prepared(&format!("suno/submit/{action}"), Some("suno"), body, value);
    prepared.suno = true;
    prepared.model = Some(if action == "lyrics" {
        "suno_lyrics".into()
    } else {
        "suno_music".into()
    });
    forward(state, headers, peer.ip(), prepared).await
}
async fn suno_fetch(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Response {
    let value = match json_body(body.clone()).await {
        Ok(value) => value,
        Err(response) => return *response,
    };
    let Some(ids) = value
        .get("ids")
        .and_then(Value::as_array)
        .filter(|ids| !ids.is_empty())
    else {
        return error(StatusCode::BAD_REQUEST, "nonempty task ids are required");
    };
    let Some(ids) = ids
        .iter()
        .map(|id| id.as_str().filter(|id| !id.is_empty()).map(str::to_owned))
        .collect::<Option<Vec<_>>>()
    else {
        return error(StatusCode::BAD_REQUEST, "task ids must be nonempty strings");
    };
    let mut prepared = json_prepared("suno/fetch", None, body, value);
    prepared.suno = true;
    prepared.batch_tasks = ids;
    forward(state, headers, peer.ip(), prepared).await
}
async fn suno_poll(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(task_id): Path<String>,
) -> Response {
    let prepared = Prepared {
        path: "suno/fetch".into(),
        suno: true,
        get: true,
        payload: Payload::None,
        model: None,
        task_kind: None,
        required_task: Some(task_id),
        batch_tasks: Vec::new(),
    };
    forward(state, headers, peer.ip(), prepared).await
}

async fn multipart_prepared(
    path: &str,
    mut multipart: Multipart,
) -> Result<Prepared, Box<Response>> {
    let mut parts = Vec::new();
    let mut model = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => return Err(Box::new(multipart_error(err))),
        };
        let name = field.name().unwrap_or_default().to_string();
        let file_name = field.file_name().map(str::to_owned);
        let content_type = field.content_type().map(str::to_owned);
        let bytes = field.bytes().await.map_err(multipart_error)?.to_vec();
        if name == "model" && file_name.is_none() {
            model = String::from_utf8(bytes.clone())
                .ok()
                .filter(|m| !m.is_empty());
        }
        parts.push(Part {
            name,
            file_name,
            content_type,
            bytes,
        });
    }
    Ok(Prepared {
        path: path.into(),
        suno: false,
        get: false,
        payload: Payload::Parts(parts),
        model,
        task_kind: None,
        required_task: None,
        batch_tasks: Vec::new(),
    })
}
async fn image_edits(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    multipart: Multipart,
) -> Response {
    let prepared = match multipart_prepared("images/edits", multipart).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    forward(state, headers, peer.ip(), prepared).await
}
async fn transcriptions(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    multipart: Multipart,
) -> Response {
    let prepared = match multipart_prepared("audio/transcriptions", multipart).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    forward(state, headers, peer.ip(), prepared).await
}
async fn translations(
    State(state): State<AppState>,
    headers: HeaderMap,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    multipart: Multipart,
) -> Response {
    let prepared = match multipart_prepared("audio/translations", multipart).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    forward(state, headers, peer.ip(), prepared).await
}

fn storage_failure(message: &'static str, cause: &str) -> &'static str {
    eprintln!(
        "auxiliary {message}: {}",
        crate::db_settings::sanitize_error(cause)
    );
    message
}

async fn task_row(
    store: &Store,
    client_key_id: i64,
    task_id: &str,
    kind: &str,
) -> Result<TaskRow, (StatusCode, &'static str)> {
    sqlx::query_as(
        "SELECT provider_id, provider_key_id, model, COALESCE(upstream_task_id, task_id) AS upstream_task_id, endpoint FROM auxiliary_tasks WHERE task_id = ? AND client_key_id = ? AND kind = ?",
    )
    .bind(task_id)
    .bind(client_key_id)
    .bind(kind)
    .fetch_optional(&store.pool)
    .await
    .map_err(|cause| {
        let message = storage_failure("task lookup unavailable", &cause.to_string());
        (StatusCode::INTERNAL_SERVER_ERROR, message)
    })?
    .ok_or((StatusCode::NOT_FOUND, "unknown task"))
}
async fn insert_task(
    store: &Store,
    upstream_task_id: &str,
    client_key_id: i64,
    provider: &crate::Provider,
    provider_key_id: i64,
    kind: &str,
    model: &str,
) -> Result<String, sqlx::Error> {
    let task_id = format!("task_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO auxiliary_tasks (task_id, upstream_task_id, client_key_id, provider_id, provider_key_id, kind, model, endpoint, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&task_id)
    .bind(upstream_task_id)
    .bind(client_key_id)
    .bind(provider.id)
    .bind(provider_key_id)
    .bind(kind)
    .bind(model)
    .bind(&provider.endpoint)
    .bind(chrono::Utc::now().to_rfc3339())
    .execute(&store.pool)
    .await?;
    Ok(task_id)
}
fn extract_task_id(value: &Value) -> Option<String> {
    let valid = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    valid(value.get("id"))
        .or_else(|| valid(value.get("task_id")))
        .or_else(|| {
            let data = value.get("data")?;
            valid(Some(data))
                .or_else(|| valid(data.get("task_id")))
                .or_else(|| valid(data.get("id")))
        })
}

// Treat the upstream identifier as one opaque segment, never as URL syntax.
// URL builders discard standalone dot segments, so those IDs cannot be polled.
fn task_poll_path(prefix: &str, task_id: &str) -> Option<String> {
    if matches!(task_id, "" | "." | "..") {
        return None;
    }
    let mut url = reqwest::Url::parse(&format!("http://localhost/{prefix}")).ok()?;
    url.path_segments_mut().ok()?.push(task_id);
    Some(url.path().trim_start_matches('/').to_owned())
}

fn map_task_id(value: &mut Value, mappings: &[(String, String)]) {
    if let Some(id) = value.as_str()
        && let Some((_, gateway_id)) = mappings.iter().find(|(upstream_id, _)| upstream_id == id)
    {
        *value = Value::String(gateway_id.clone());
    }
}

fn map_task_object(value: &mut Value, mappings: &[(String, String)]) {
    for field in ["id", "task_id"] {
        if let Some(id) = value.get_mut(field) {
            map_task_id(id, mappings);
        }
    }
}

// Only protocol-level task identifiers are mapped. Nested media/clip IDs and
// arbitrary metadata are not task identities, even when their strings match.
fn map_task_response(value: &mut Value, mappings: &[(String, String)], batch: bool) {
    map_task_object(value, mappings);
    if let Some(data) = value.get_mut("data") {
        match data {
            Value::String(_) => map_task_id(data, mappings),
            Value::Array(tasks) if batch => {
                for task in tasks {
                    map_task_object(task, mappings);
                }
            }
            Value::Object(_) => map_task_object(data, mappings),
            _ => {}
        }
    }
}
fn usage_tokens(value: &Value) -> Result<(u64, u64, u64, u64), String> {
    let Some(usage) = value.get("usage") else {
        return Ok((0, 0, 0, 0));
    };
    if !usage.is_object() {
        return Err("upstream usage must be a JSON object".into());
    }
    let token = |keys: &[&str]| -> Result<u64, String> {
        for key in keys {
            if let Some(value) = usage.get(key) {
                if value.is_null() {
                    continue;
                }
                return value
                    .as_u64()
                    .ok_or_else(|| format!("upstream usage field '{key}' is invalid"));
            }
        }
        Ok(0)
    };
    let mut input = token(&["prompt_tokens", "input_tokens"])?;
    let output = token(&["completion_tokens", "output_tokens"])?;
    let cached_value = usage
        .pointer("/prompt_tokens_details/cached_tokens")
        .or_else(|| usage.pointer("/input_tokens_details/cached_tokens"))
        .or_else(|| usage.get("cache_read_input_tokens"));
    let cached = match cached_value {
        Some(value) if value.is_null() => 0,
        Some(value) => value
            .as_u64()
            .ok_or("upstream cached token usage is invalid")?,
        None => 0,
    };
    let cache_write = match usage.get("cache_creation_input_tokens") {
        Some(value) if value.is_null() => 0,
        Some(value) => value
            .as_u64()
            .ok_or("upstream cache-write token usage is invalid")?,
        None => 0,
    };
    // A relay may pass Anthropic-native usage through verbatim: `input_tokens`
    // EXCLUDES cache reads/writes there. Normalize to the shared inclusive
    // convention (same as `anthropic::normalized_input`) so billing's
    // `cached_included: true` never clamps the bare input away.
    if usage.get("prompt_tokens").is_none()
        && (usage.get("cache_read_input_tokens").is_some()
            || usage.get("cache_creation_input_tokens").is_some())
    {
        input = input
            .checked_add(cached)
            .and_then(|value| value.checked_add(cache_write))
            .ok_or("upstream input usage exceeds the gateway token limit")?;
    }
    let result = if input == 0 && output == 0 {
        (token(&["total_tokens"])?, 0, cached, cache_write)
    } else {
        (input, output, cached, cache_write)
    };
    crate::protocol::validate_usage(result.0, result.1, result.2, result.3, 0)?;
    Ok(result)
}
fn upstream_url(provider: &crate::Provider, prepared: &Prepared) -> String {
    let base = crate::relay::api_base(&provider.endpoint, crate::protocol::Protocol::OpenAI);
    if prepared.suno {
        format!("{base}/{}", prepared.path)
    } else {
        format!("{base}/v1/{}", prepared.path)
    }
}
fn passthrough(status: StatusCode, content_type: Option<&str>, bytes: Vec<u8>) -> Response {
    let mut response = Response::builder().status(status);
    if let Some(content_type) = content_type {
        response = response.header(header::CONTENT_TYPE, content_type);
    }
    response
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "response unavailable"))
}
/// Streams a binary upstream body through to the client and hands the
/// request's lifecycle to the stream: the attempt record and the in-flight
/// slot stay open until the last byte, so an interrupted body settles as a
/// failed attempt and a client that disconnects drops the guard, which
/// records the cancellation.
fn stream_binary_response(
    status: StatusCode,
    content_type: Option<&str>,
    upstream: reqwest::Response,
    inflight: crate::strategy::InflightGuard,
    reply: BinaryReply,
) -> Response {
    let mut builder = Response::builder().status(status);
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let body = futures_util::stream::unfold(
        (upstream, inflight, Some(reply)),
        |(mut upstream, inflight, reply)| async move {
            let (reply, delivered) = match upstream.chunk().await {
                Ok(Some(chunk)) => {
                    if let Some(reply) = reply.as_ref() {
                        reply.upstream_bytes.record(chunk.len() as u64);
                        reply.state.traffic.record_business(
                            crate::traffic::Direction::ToClient,
                            chunk.len() as u64,
                        );
                    }
                    return Some((Ok::<_, std::io::Error>(chunk), (upstream, inflight, reply)));
                }
                Ok(None) => (reply, true),
                Err(_) => (reply, false),
            };
            if let Some(mut reply) = reply {
                reply.settle(delivered).await;
            }
            if delivered {
                // The guard, and with it the in-flight slot, ends with the
                // body's clean end.
                drop(inflight);
                None
            } else {
                // Headers already went out, so the only way the client can
                // tell this body was cut short from a complete one is the
                // stream ending with an error (#547). The reply is settled
                // above; the guard returns with the state and drops when
                // the stream is dropped after this final item.
                Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "upstream response body was interrupted",
                    )),
                    (upstream, inflight, None),
                ))
            }
        },
    );
    match builder.body(axum::body::Body::from_stream(body)) {
        Ok(response) => response,
        Err(_) => error(StatusCode::BAD_GATEWAY, "upstream response unavailable"),
    }
}

/// The bookkeeping a streamed binary reply still owes once its body ends.
/// Binary bodies carry no usage, so the request settles for zero tokens, and
/// only a body delivered in full is a success.
struct BinaryReply {
    state: AppState,
    request_id: String,
    guard: crate::lifecycle::RequestGuard,
    route_id: Option<i64>,
    provider_id: i64,
    provider_key_id: i64,
    model: String,
    /// Wire id of the provider protocol the binary reply was forwarded with.
    protocol: &'static str,
    first_byte_ms: i64,
    attempt_started: Instant,
    client_in: u64,
    sent_bytes: u64,
    upstream_bytes: crate::traffic::UpstreamCounter,
}

impl BinaryReply {
    async fn settle(&mut self, delivered: bool) {
        if let Some(route_id) = self.route_id {
            self.state.routing_stats.record(
                route_id,
                self.provider_id,
                &self.model,
                delivered,
                self.first_byte_ms,
            );
        }
        let (status, error) = if delivered {
            ("success", None)
        } else {
            ("failed", Some("upstream response body was interrupted"))
        };
        record_attempt(
            &self.state,
            crate::observability::NewAttempt {
                request_id: &self.request_id,
                provider_id: Some(self.provider_id),
                provider_key_id: Some(self.provider_key_id),
                model: &self.model,
                protocol: Some(self.protocol),
                status,
                error,
                input_tokens: 0,
                output_tokens: 0,
                latency_ms: self.attempt_started.elapsed().as_millis() as i64,
                bytes_to_upstream: self.sent_bytes,
                bytes_from_upstream: self.upstream_bytes.total(),
            },
        )
        .await;
        self.guard
            .remember_client_bytes(self.client_in, self.upstream_bytes.total());
        if let Err(cause) = self.guard.complete(status, 0, 0, None).await {
            eprintln!(
                "settlement failed after a binary reply for {}: {cause}",
                self.request_id
            );
        }
    }
}
fn build_request(
    client: &reqwest::Client,
    provider: &crate::Provider,
    secret: &str,
    prepared: &Prepared,
    rewrite: &crate::rewrite::RewriteConfig,
    model: &str,
) -> reqwest::RequestBuilder {
    let url = upstream_url(provider, prepared);
    let http = client.clone();
    let builder = if prepared.get {
        http.get(url)
    } else {
        let builder = http.post(url);
        match &prepared.payload {
            Payload::None => builder,
            Payload::Json { bytes, value } => {
                // Every attempt starts with the same privacy-checked payload.
                if !prepared.suno
                    && (prepared.model.as_deref() != Some(model)
                        || !rewrite.param_replace.is_empty()
                        || !rewrite.param_defaults.is_empty())
                {
                    let mut value = value.clone();
                    if let Some(object) = value.as_object_mut() {
                        object.insert("model".into(), json!(model));
                    }
                    builder.json(&crate::rewrite::apply_raw_params(value, rewrite))
                } else {
                    builder
                        .header(reqwest::header::CONTENT_TYPE, "application/json")
                        .body(bytes.clone())
                }
            }
            Payload::Parts(parts) => {
                let mut form = reqwest::multipart::Form::new();
                let upstream_model = crate::rewrite::effective_model_for(model, rewrite);
                for part in parts {
                    let bytes: &[u8] = if part.name == "model" {
                        upstream_model.as_bytes()
                    } else {
                        &part.bytes
                    };
                    let mut piece = reqwest::multipart::Part::bytes(bytes.to_vec());
                    if let Some(file_name) = &part.file_name {
                        piece = piece.file_name(file_name.clone());
                    }
                    if let Some(content_type) = &part.content_type {
                        piece = piece.mime_str(content_type).unwrap_or_else(|_| {
                            let mut fallback = reqwest::multipart::Part::bytes(bytes.to_vec());
                            if let Some(file_name) = &part.file_name {
                                fallback = fallback.file_name(file_name.clone());
                            }
                            fallback
                        });
                    }
                    form = form.part(part.name.clone(), piece);
                }
                builder.multipart(form)
            }
        }
    };
    // Configured static headers apply to auxiliary forwarding too; auth is
    // added last so credential headers always win.
    let mut headers = crate::rewrite::header_pairs(rewrite);
    if matches!(prepared.payload, Payload::Parts(_)) {
        // Multipart's generated boundary must match the encoded body.
        headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
    }
    let builder = crate::relay::apply_request_headers(builder, &headers);
    crate::relay::authorize(builder, crate::protocol::Protocol::OpenAI, secret)
        // Auxiliary tasks (image/video generation) legitimately run far longer
        // than inference first-byte budgets; keep their own total budget.
        .timeout(attempt_timeout())
}

/// Total budget (seconds) of one auxiliary upstream attempt, from sending the
/// request to the last response byte. Integration tests shorten it through
/// `set_attempt_timeout_for_tests`.
static ATTEMPT_TIMEOUT_SECONDS: AtomicU64 = AtomicU64::new(300);

fn attempt_timeout() -> std::time::Duration {
    std::time::Duration::from_secs(ATTEMPT_TIMEOUT_SECONDS.load(Ordering::Relaxed).max(1))
}

/// Test support: shortens the auxiliary attempt budget for the whole process
/// and returns the previous value. Production leaves the default untouched.
#[doc(hidden)]
pub fn set_attempt_timeout_for_tests(seconds: u64) -> u64 {
    ATTEMPT_TIMEOUT_SECONDS.swap(seconds, Ordering::Relaxed)
}

async fn forward(
    state: AppState,
    headers: HeaderMap,
    peer: std::net::IpAddr,
    prepared: Prepared,
) -> Response {
    let mut warning = None;
    let response = forward_inner(state, headers, peer, prepared, &mut warning).await;
    with_privacy_warning(response, warning.as_deref())
}

async fn forward_inner(
    state: AppState,
    headers: HeaderMap,
    peer: std::net::IpAddr,
    mut prepared: Prepared,
    warning: &mut Option<String>,
) -> Response {
    let peer = crate::client_ip::client_ip(&headers, peer, state.trusted_proxy);
    let token = match extract_credential(&headers, ProtocolCredential::OpenAI, None) {
        Ok(token) => token,
        Err(status) => return error(status, "invalid or missing API credentials"),
    };
    let client = match crate::server::lookup_client(&state.store, &token).await {
        Ok(client) => client,
        Err((status, message)) => return error(status, message),
    };
    let policy = match state.store.client_policy(client.id).await {
        Ok(policy) => policy,
        Err(cause) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                storage_failure("client policy unavailable", &cause),
            );
        }
    };
    // Answered like an unknown key: the response must not say the key exists.
    if !Store::ip_allowed(&policy, peer) {
        return error(StatusCode::UNAUTHORIZED, "invalid API key");
    }
    // Every task is authorized before any upstream request. Batches may not
    // mix submitting channels because a single upstream cannot serve them.
    let mut pinned = None;
    let mut task_mappings = Vec::new();
    if let Some(task_id) = &prepared.required_task {
        let kind = if prepared.suno { "suno" } else { "video" };
        let task = match task_row(&state.store, client.id, task_id, kind).await {
            Ok(task) => task,
            Err((status, message)) => return error(status, message),
        };
        let Some(path) = task_poll_path(&prepared.path, &task.upstream_task_id) else {
            return error(
                StatusCode::BAD_GATEWAY,
                "upstream task identifier cannot be polled",
            );
        };
        prepared.path = path;
        task_mappings.push((task.upstream_task_id.clone(), task_id.clone()));
        pinned = Some(task);
    } else {
        for task_id in &prepared.batch_tasks {
            let task = match task_row(&state.store, client.id, task_id, "suno").await {
                Ok(task) => task,
                Err((status, message)) => return error(status, message),
            };
            task_mappings.push((task.upstream_task_id.clone(), task_id.clone()));
            if let Some(first) = &pinned {
                if first.provider_id != task.provider_id
                    || first.provider_key_id != task.provider_key_id
                    || first.model != task.model
                    || first.endpoint != task.endpoint
                {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "batch tasks must use the same submitting channel",
                    );
                }
            } else {
                pinned = Some(task);
            }
        }
    }
    if pinned
        .as_ref()
        .is_some_and(|task| task.endpoint.is_some() && task.provider_key_id.is_none())
    {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "submitting task key unavailable",
        );
    }
    let model = match pinned.as_ref().map(|task| task.model.clone()) {
        Some(model) => model,
        None => match prepared.model.clone() {
            Some(model) => model,
            None => return error(StatusCode::BAD_REQUEST, "model is required"),
        },
    };
    let request_id = match state
        .store
        .begin_request(client.id, ProviderProtocol::OpenAI, &model)
        .await
    {
        Ok(id) => id,
        Err(cause) => {
            // The request row backs quota settlement and the audit trail, so
            // its loss is fatal — but surface the real database error.
            eprintln!("begin_request failed: {cause}");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "observability unavailable",
            );
        }
    };
    let mut guard = crate::lifecycle::RequestGuard::pending(
        state.store.clone(),
        request_id.clone(),
        state.events.clone(),
    );
    // The raw inbound payload length is the client→gateway byte count.
    let client_in = prepared.payload.size() as u64;
    guard.remember_client_bytes(client_in, 0);
    // Auxiliary requests join the same live log stream as inference.
    state.announce_request();
    let _ = state
        .store
        .set_request_client_ip(&request_id, &peer.to_string())
        .await;
    if let Some(user_agent) = headers
        .get(header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
    {
        let _ = state
            .store
            .set_request_user_agent(&request_id, user_agent)
            .await;
    }
    let snapshot = state.snapshots.get();
    if pinned.is_none() && !model_allowed(&client, &snapshot.routes, &model) {
        guard.reject("denied").await;
        return error(StatusCode::FORBIDDEN, "model is not allowed by this key");
    }
    let route = route_for_model(&snapshot.routes, &model);
    if pinned.is_none() && route.is_none() {
        guard.reject("no_route").await;
        return error(StatusCode::NOT_FOUND, "no route for model");
    }
    let mut log_bodies = snapshot.log_bodies;
    let mut redact = false;
    if let Some(policy) = &snapshot.privacy
        && let Payload::Json { bytes, value } = &mut prepared.payload
    {
        let key = privacy::placeholder_key(&state.keys.backup_master_key());
        let outcome = match privacy::inspect_auxiliary(policy, &key, &prepared.path, bytes, value) {
            Ok(outcome) => outcome,
            Err(message) => {
                // Ambiguous JSON is invalid input even in warn mode.
                guard.reject("denied").await;
                return error(StatusCode::BAD_REQUEST, message);
            }
        };
        if outcome.decision != privacy::Decision::Allow
            && state
                .store
                .set_request_privacy(&request_id, outcome.decision_name(), &json!(outcome.counts))
                .await
                .is_err()
        {
            eprintln!("set_request_privacy failed for {request_id}");
        }
        match outcome.decision {
            privacy::Decision::Block => {
                guard.reject("denied").await;
                return error(StatusCode::BAD_REQUEST, outcome.block_message());
            }
            privacy::Decision::Warn => {
                *warning = Some(outcome.warning_summary());
                // An upstream reply or error may echo the unmodified input.
                log_bodies = false;
            }
            privacy::Decision::Redact => redact = true,
            privacy::Decision::Allow => {}
        }
    }
    match prepared.finalize_payload(redact, log_bodies, &task_mappings) {
        Ok(Some(body)) => {
            let _ = state.store.save_request_body(&request_id, &body).await;
        }
        Ok(None) => {}
        Err(_) => {
            guard.reject("failed").await;
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request serialization failed",
            );
        }
    }
    let route_label = route
        .map(|route| route.slug.clone())
        .unwrap_or(model.clone());
    let input_estimate = i64::try_from(prepared.payload.size().div_ceil(4))
        .unwrap_or(i64::MAX)
        .max(1);
    let targets: Vec<(i64, String, Option<i64>)> = match &pinned {
        Some(task) => vec![(task.provider_id, task.model.clone(), task.provider_key_id)],
        None => {
            let route = route.unwrap();
            let pairs: Vec<(i64, String)> = route
                .candidates
                .iter()
                .filter(|(provider_id, _)| {
                    !snapshot
                        .provider_monitors
                        .get(provider_id)
                        .is_some_and(|monitor| monitor.enabled && monitor.status == "offline")
                })
                .cloned()
                .collect();
            if pairs.is_empty() {
                guard.reject("failed").await;
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "no upstream candidate available",
                );
            }
            let ordered = crate::strategy::order(
                &route.strategy,
                route.id,
                &pairs,
                &route.weights,
                &state.routing_stats,
                &crate::strategy::OrderContext {
                    route_id: route.id,
                    conversation: None,
                    prices: &snapshot.prices,
                    contexts: &snapshot.contexts,
                    estimated_tokens: input_estimate,
                },
            );
            ordered
                .into_iter()
                .map(|(provider_id, model)| (provider_id, model, None))
                .collect()
        }
    };
    // Route attribution is observability metadata: losing it must not fail
    // an otherwise servable request (same semantics as the streaming path).
    if let Err(cause) = state
        .store
        .set_request_route(&request_id, &route_label)
        .await
    {
        eprintln!("set_request_route failed for {request_id}: {cause}");
    }
    if let Err(message) = guard.reserve(client.id, input_estimate, 1024).await {
        if crate::quota::is_quota_denial(&message) {
            guard.reject("quota_denied").await;
            return error(StatusCode::TOO_MANY_REQUESTS, message);
        }
        guard.reject("failed").await;
        return error(StatusCode::INTERNAL_SERVER_ERROR, "quota unavailable");
    }
    let providers = &snapshot.providers;
    let mut attempts_used = 0;
    let mut quota_error = None;
    // Other candidates can still serve an unpinned request. Don't turn a
    // failed lookup into an empty channel or a legacy address fallback.
    let mut lookup_error;
    // A transient failure elsewhere can start another round. Remember only
    // this request's rejected keys for the same provider, address, model and path.
    let mut rejected_keys = std::collections::HashMap::<_, Vec<i64>>::new();
    // 0 = unlimited: walk every candidate in rounds until one succeeds. Pinned
    // async polls always stay on one bounded pass over the submitting provider
    // (gateway 0 falls back to 3); the per-route override wins otherwise.
    let max_attempts = if pinned.is_some() {
        if snapshot.max_attempts == 0 {
            3
        } else {
            snapshot.max_attempts
        }
    } else {
        route
            .and_then(|route| route.max_attempts)
            .map(|number| number as usize)
            .unwrap_or(snapshot.max_attempts)
    };
    loop {
        // Every round repeats live lookups. Only a failure in this round
        // takes precedence over a model quota denial.
        lookup_error = None;
        let attempts_before_round = attempts_used;
        let mut next_ready = None;
        // Mirror of inference: a round of purely terminal outcomes (every
        // endpoint unsupported) must not loop forever in unlimited mode.
        let mut retryable_failure = false;
        'candidates: for (provider_id, model, pinned_key) in &targets {
            let Some(provider) = providers
                .iter()
                .find(|provider| provider.id == *provider_id)
            else {
                continue;
            };
            // Built-in rewrite: provider rules under the matched route's rules.
            // Pinned async polls keep the provider rules (the submitting route may
            // no longer match); the model rewrite only changes the outbound body.
            let rewrite = match route {
                Some(route) => crate::rewrite::merge(&provider.rewrite, &route.rewrite),
                None => provider.rewrite.clone(),
            };
            if !provider.protocol.is_openai() {
                continue;
            }
            match state
                .store
                .provider_policy_decision(client.id, provider.id)
                .await
            {
                Ok(Some(true)) => {}
                Ok(Some(false) | None) => continue,
                Err(cause) => {
                    lookup_error = Some(storage_failure("provider policy unavailable", &cause));
                    continue;
                }
            }
            // New tasks retain the exact submitting address, even after edits.
            // Legacy rows have no snapshot and retain their key/address lookup.
            let addresses = match pinned.as_ref().and_then(|task| task.endpoint.as_ref()) {
                Some(endpoint) => vec![crate::store::ProviderEndpoint {
                    id: 0,
                    endpoint: endpoint.clone(),
                }],
                None => match state.store.provider_endpoints(provider.id).await {
                    Ok(addresses) if !addresses.is_empty() => addresses,
                    Ok(_) => vec![crate::store::ProviderEndpoint {
                        id: 0,
                        endpoint: provider.endpoint.clone(),
                    }],
                    Err(cause) => {
                        lookup_error =
                            Some(storage_failure("provider endpoints unavailable", &cause));
                        continue;
                    }
                },
            };
            let addresses: Vec<_> = match pinned_key
                .as_ref()
                .filter(|_| pinned.as_ref().is_none_or(|task| task.endpoint.is_none()))
            {
                Some(key_id) => {
                    let keys = match state.store.provider_keys(provider.id).await {
                        Ok(keys) => keys,
                        Err(cause) => {
                            lookup_error =
                                Some(storage_failure("provider keys unavailable", &cause));
                            continue;
                        }
                    };
                    let owner = keys
                        .into_iter()
                        .find(|key| key.id == *key_id)
                        .and_then(|key| key.endpoint_id);
                    addresses
                        .into_iter()
                        .filter(|address| owner.is_none_or(|owner| owner == address.id))
                        .collect()
                }
                None => addresses,
            };
            'addresses: for (address_index, address) in addresses.iter().enumerate() {
                let last_address = address_index + 1 == addresses.len();
                let target = crate::Provider {
                    endpoint: address.endpoint.clone(),
                    ..provider.clone()
                };
                let scope = (
                    provider.id,
                    address.id,
                    model.as_str(),
                    prepared.path.as_str(),
                );
                let mut attempted_keys = rejected_keys.get(&scope).cloned().unwrap_or_default();
                loop {
                    if max_attempts != 0 && attempts_used >= max_attempts {
                        break 'candidates;
                    }
                    let selected = match pinned_key {
                        Some(key_id) => state
                            .store
                            .find_upstream_key_by_id(provider.id, *key_id, &state.keys)
                            .await
                            .map(|secret| secret.map(|secret| (*key_id, secret))),
                        None => {
                            let health = state.key_health.lock().await;
                            state
                                .store
                                .upstream_key_for_attempt_excluding(
                                    provider.id,
                                    Some(address.id),
                                    model,
                                    0,
                                    &attempted_keys,
                                    &health.cooldowns,
                                    &mut next_ready,
                                    &state.keys,
                                )
                                .await
                        }
                    };
                    let (key_id, secret) = match selected {
                        Ok(Some(key)) => key,
                        Ok(None) => continue 'addresses,
                        Err(cause) => {
                            lookup_error =
                                Some(storage_failure("provider key unavailable", &cause));
                            continue 'addresses;
                        }
                    };
                    attempted_keys.push(key_id);
                    let pricing = match state
                        .store
                        .reassign_quota_model(guard.reservation(), provider.id, model)
                        .await
                    {
                        Ok(pricing) => pricing,
                        Err(message) => {
                            if crate::quota::is_quota_denial(&message) {
                                quota_error = Some(message);
                                continue 'candidates;
                            }
                            let _ = guard.complete("failed", 0, 0, None).await;
                            return error(StatusCode::INTERNAL_SERVER_ERROR, "quota unavailable");
                        }
                    };
                    attempts_used += 1;
                    let attempt_started = Instant::now();
                    let _inflight = state.routing_stats.inflight_slot(provider.id);
                    // Outbound proxy selection mirrors inference: a bound, enabled
                    // pool with a healthy entry routes this attempt through it.
                    let selection = state
                        .proxies
                        .select(
                            &state.store,
                            &state.keys,
                            provider.proxy_pool_id,
                            snapshot.proxy_pool_enabled,
                            snapshot.connect_timeout_seconds,
                            state.http(),
                        )
                        .await;
                    // The forwarded payload is the gateway→upstream byte count;
                    // a counter accumulates the bytes read back.
                    let sent_bytes = prepared.payload.size() as u64;
                    state
                        .traffic
                        .record_business(crate::traffic::Direction::ToUpstream, sent_bytes);
                    let upstream_bytes =
                        crate::traffic::UpstreamCounter::new(state.traffic.clone());
                    let upstream = build_request(
                        &selection.client,
                        &target,
                        &secret,
                        &prepared,
                        &rewrite,
                        model,
                    )
                    .send()
                    .await;
                    let proxy_latency = attempt_started.elapsed().as_millis() as i64;
                    match &upstream {
                        Ok(response) => {
                            let proxy_ok =
                                response.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED;
                            state
                                .proxies
                                .record(
                                    &state.store,
                                    &selection,
                                    proxy_ok,
                                    proxy_latency,
                                    "proxy authentication required",
                                )
                                .await;
                        }
                        Err(error) => {
                            // Only a connection-level failure (proxy/upstream
                            // unreachable) counts against the proxy; a timeout
                            // means the proxy forwarded and the upstream was slow.
                            if error.is_connect() {
                                state
                                    .proxies
                                    .record(
                                        &state.store,
                                        &selection,
                                        false,
                                        proxy_latency,
                                        &error.to_string(),
                                    )
                                    .await;
                            }
                        }
                    }
                    let response = match upstream {
                        Ok(response) => response,
                        Err(error) => {
                            // A submission the gateway managed to send may have
                            // been accepted (and billed) before the attempt failed:
                            // a timeout waiting for headers, or any failure other
                            // than connecting. Replaying it would create a second
                            // task, so report the unknown outcome instead.
                            let outcome_unknown = prepared.is_submission() && !error.is_connect();
                            retryable_failure = !outcome_unknown;
                            if let Some(route) = route {
                                state.routing_stats.record(
                                    route.id,
                                    provider.id,
                                    model,
                                    false,
                                    attempt_started.elapsed().as_millis() as i64,
                                );
                            }
                            // Same gate as inference: a connect failure via a
                            // selected proxy entry must not cool the key, and a
                            // timeout means the upstream was slow, not that the
                            // key is bad.
                            if !(error.is_timeout()
                                || selection.entry_id.is_some() && error.is_connect())
                            {
                                state.key_health.lock().await.cooldowns.insert(
                                    key_id,
                                    chrono::Utc::now() + chrono::Duration::seconds(60),
                                );
                            }
                            record_attempt(
                                &state,
                                crate::observability::NewAttempt {
                                    request_id: &request_id,
                                    provider_id: Some(provider.id),
                                    provider_key_id: Some(key_id),
                                    model,
                                    protocol: Some(
                                        crate::relay::outbound_protocol(provider).as_str(),
                                    ),
                                    status: if outcome_unknown { "failed" } else { "retry" },
                                    error: Some(if outcome_unknown {
                                        OUTCOME_UNKNOWN
                                    } else if error.is_timeout() {
                                        "upstream timed out"
                                    } else {
                                        "upstream unavailable"
                                    }),
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: attempt_started.elapsed().as_millis() as i64,
                                    bytes_to_upstream: sent_bytes,
                                    bytes_from_upstream: upstream_bytes.total(),
                                },
                            )
                            .await;
                            if outcome_unknown {
                                let _ = guard.complete("failed", 0, 0, None).await;
                                return prepared
                                    .error_after_success(StatusCode::BAD_GATEWAY, OUTCOME_UNKNOWN);
                            }
                            continue 'addresses;
                        }
                    };
                    let first_byte_ms = attempt_started.elapsed().as_millis() as i64;
                    let request_first_byte_ms = guard.elapsed_ms();
                    let status = response.status();
                    if !status.is_success()
                        && let Some(route) = route
                    {
                        state.routing_stats.record(
                            route.id,
                            provider.id,
                            model,
                            false,
                            first_byte_ms,
                        );
                    }
                    let content_type = response
                        .headers()
                        .get(reqwest::header::CONTENT_TYPE)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    if !status.is_success() {
                        let retry_after = response
                            .headers()
                            .get("retry-after")
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.parse::<u64>().ok())
                            .unwrap_or(0)
                            .min(snapshot.retry_after_cap_seconds);
                        let rejected = crate::relay::is_key_rejection(status);
                        let retry = matches!(status.as_u16(), 429 | 408 | 500 | 502 | 503 | 504)
                            || (selection.entry_id.is_some() && status.as_u16() == 407);
                        let endpoint_unsupported = matches!(status.as_u16(), 404 | 405 | 501);
                        if !retry && !rejected && !endpoint_unsupported {
                            // The provider's own status and (bounded) error
                            // body pass through verbatim.
                            let bytes = crate::relay::read_http_error_body(response)
                                .await
                                .unwrap_or_default();
                            upstream_bytes.record(bytes.len() as u64);
                            let error = crate::relay::http_attempt_error(
                                status,
                                &prepared.path,
                                (log_bodies && !redact).then_some(bytes.as_slice()),
                                [&secret, &token],
                            );
                            record_attempt(
                                &state,
                                crate::observability::NewAttempt {
                                    request_id: &request_id,
                                    provider_id: Some(provider.id),
                                    provider_key_id: Some(key_id),
                                    model,
                                    protocol: Some(
                                        crate::relay::outbound_protocol(provider).as_str(),
                                    ),
                                    status: "failed",
                                    error: Some(&error),
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: attempt_started.elapsed().as_millis() as i64,
                                    bytes_to_upstream: sent_bytes,
                                    bytes_from_upstream: upstream_bytes.total(),
                                },
                            )
                            .await;
                            let _ = guard.complete("failed", 0, 0, None).await;
                            return passthrough(status, content_type.as_deref(), bytes);
                        }
                        let bytes = crate::relay::read_http_error_body(response)
                            .await
                            .unwrap_or_default();
                        // 407 is retryable only through a pool entry (proxy-auth
                        // fault → rotate nodes); a direct upstream's 407 keeps
                        // passing through verbatim.
                        let diagnostic = crate::relay::http_attempt_error(
                            status,
                            &prepared.path,
                            (log_bodies && !redact).then_some(bytes.as_slice()),
                            [&secret, &token],
                        );
                        record_attempt(
                            &state,
                            crate::observability::NewAttempt {
                                request_id: &request_id,
                                provider_id: Some(provider.id),
                                provider_key_id: Some(key_id),
                                model,
                                protocol: Some(crate::relay::outbound_protocol(provider).as_str()),
                                status: if retry
                                    || rejected
                                    || endpoint_unsupported
                                    || !last_address
                                {
                                    "retry"
                                } else {
                                    "failed"
                                },
                                error: Some(&diagnostic),
                                input_tokens: 0,
                                output_tokens: 0,
                                latency_ms: attempt_started.elapsed().as_millis() as i64,
                                bytes_to_upstream: sent_bytes,
                                bytes_from_upstream: upstream_bytes.total(),
                            },
                        )
                        .await;
                        if rejected {
                            if pinned_key.is_some() {
                                continue 'addresses;
                            }
                            rejected_keys.entry(scope).or_default().push(key_id);
                            continue;
                        }
                        if retry {
                            retryable_failure = true;
                            if status == StatusCode::TOO_MANY_REQUESTS {
                                state.key_health.lock().await.cooldowns.insert(
                                    key_id,
                                    chrono::Utc::now() + chrono::Duration::seconds(60),
                                );
                                if retry_after > 0 {
                                    tokio::time::sleep(std::time::Duration::from_secs(retry_after))
                                        .await;
                                }
                            }
                            if pinned_key.is_none() && status == StatusCode::TOO_MANY_REQUESTS {
                                continue;
                            }
                            continue 'addresses;
                        }
                        // Unsupported endpoints move on to the next address;
                        // every other status returned above as a terminal error.
                        continue 'addresses;
                    }
                    if prepared.task_kind.is_none()
                        && status != StatusCode::NO_CONTENT
                        && status != StatusCode::RESET_CONTENT
                        && !content_type
                            .as_deref()
                            .is_some_and(|kind| kind.contains("json") || kind.starts_with("text/"))
                    {
                        let _ = state
                            .store
                            .set_request_details(&request_id, request_first_byte_ms, 0, 0, 0)
                            .await;
                        return stream_binary_response(
                            status,
                            content_type.as_deref(),
                            response,
                            _inflight,
                            BinaryReply {
                                state: state.clone(),
                                request_id: request_id.clone(),
                                guard,
                                route_id: route.map(|route| route.id),
                                provider_id: provider.id,
                                provider_key_id: key_id,
                                model: model.to_string(),
                                protocol: crate::relay::outbound_protocol(provider).as_str(),
                                first_byte_ms,
                                attempt_started,
                                client_in,
                                sent_bytes,
                                upstream_bytes: upstream_bytes.clone(),
                            },
                        );
                    }
                    let bytes = match read_bounded_body(
                        response,
                        crate::stream_capture::RESPONSE_LIMIT,
                    )
                    .await
                    {
                        Ok(bytes) => {
                            upstream_bytes.record(bytes.len() as u64);
                            bytes
                        }
                        Err(cause) => {
                            if prepared.task_kind.is_some() {
                                let reason = match cause {
                                    BoundedBodyError::Read => {
                                        "upstream task response body was interrupted; task may already exist"
                                    }
                                    BoundedBodyError::TooLarge => {
                                        "upstream task response exceeded the size limit; task may already exist"
                                    }
                                };
                                record_attempt(
                                    &state,
                                    crate::observability::NewAttempt {
                                        request_id: &request_id,
                                        provider_id: Some(provider.id),
                                        provider_key_id: Some(key_id),
                                        model,
                                        protocol: Some(
                                            crate::relay::outbound_protocol(provider).as_str(),
                                        ),
                                        status: "failed",
                                        error: Some(reason),
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        latency_ms: attempt_started.elapsed().as_millis() as i64,
                                        bytes_to_upstream: sent_bytes,
                                        bytes_from_upstream: upstream_bytes.total(),
                                    },
                                )
                                .await;
                                let _ = guard.complete("failed", 0, 0, None).await;
                                return prepared
                                    .error_after_success(StatusCode::BAD_GATEWAY, reason);
                            }
                            let reason = match cause {
                                BoundedBodyError::Read => "upstream response body was interrupted",
                                BoundedBodyError::TooLarge => {
                                    "upstream response exceeded the size limit"
                                }
                            };
                            if let Some(route) = route {
                                state.routing_stats.record(
                                    route.id,
                                    provider.id,
                                    model,
                                    false,
                                    first_byte_ms,
                                );
                            }
                            record_attempt(
                                &state,
                                crate::observability::NewAttempt {
                                    request_id: &request_id,
                                    provider_id: Some(provider.id),
                                    provider_key_id: Some(key_id),
                                    model,
                                    protocol: Some(
                                        crate::relay::outbound_protocol(provider).as_str(),
                                    ),
                                    status: "failed",
                                    error: Some(reason),
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: attempt_started.elapsed().as_millis() as i64,
                                    bytes_to_upstream: sent_bytes,
                                    bytes_from_upstream: upstream_bytes.total(),
                                },
                            )
                            .await;
                            let _ = guard.complete("failed", 0, 0, None).await;
                            return prepared.error_after_success(StatusCode::BAD_GATEWAY, reason);
                        }
                    };
                    let mut value: Option<Value> = serde_json::from_slice(&bytes).ok();
                    // The upstream may already have started a billable job. A
                    // binding error is terminal and must never resubmit it.
                    let mut binding_guard = None;
                    // The gateway handle of the bound upstream task. Once the
                    // binding row exists the task is pollable and billable, so
                    // a later local failure keeps this handle for the client.
                    let mut task_mapping: Option<(String, String)> = None;
                    let mut binding = if let Some(kind) = prepared.task_kind {
                        match value.as_ref().and_then(extract_task_id) {
                            None => Err((
                                StatusCode::BAD_GATEWAY,
                                "upstream task response has no task identifier; upstream task may already exist",
                            )),
                            Some(id) if matches!(id.as_str(), "." | "..") => Err((
                                StatusCode::BAD_GATEWAY,
                                "upstream task identifier cannot be polled; upstream task may already exist",
                            )),
                            Some(id) => insert_task(
                                &state.store,
                                &id,
                                client.id,
                                &target,
                                key_id,
                                kind,
                                model,
                            )
                            .await
                            .map(|task_id| {
                                binding_guard = Some(TaskBindingGuard::new(
                                    state.store.clone(),
                                    task_id.clone(),
                                ));
                                task_mapping = Some((id, task_id));
                            })
                            .map_err(|cause| {
                                eprintln!("task binding failed for {request_id}: {cause}");
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "task binding unavailable; upstream task may already exist",
                                )
                            }),
                        }
                    } else {
                        Ok(())
                    };
                    let (usage_tokens, usage_error) =
                        match value.as_ref().map(usage_tokens).transpose() {
                            Ok(tokens) => (tokens.unwrap_or((0, 0, 0, 0)), None),
                            Err(message) => {
                                eprintln!("invalid upstream usage for {request_id}: {message}");
                                ((0, 0, 0, 0), Some("upstream usage is invalid"))
                            }
                        };
                    if let Some(message) = usage_error {
                        binding = Err((StatusCode::BAD_GATEWAY, message));
                    }
                    let (input_tokens, output_tokens, cached_tokens, cache_write_tokens) =
                        usage_tokens;
                    let _ = state
                        .store
                        .set_request_details(
                            &request_id,
                            request_first_byte_ms,
                            cached_tokens,
                            cache_write_tokens,
                            0,
                        )
                        .await;
                    let cost = pricing.charge(
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        cache_write_tokens,
                    );
                    guard.remember_client_bytes(client_in, bytes.len() as u64);
                    state
                        .traffic
                        .record_business(crate::traffic::Direction::ToClient, bytes.len() as u64);
                    let settled = guard
                        .complete(
                            if binding.is_ok() { "success" } else { "failed" },
                            input_tokens,
                            output_tokens,
                            cost,
                        )
                        .await;
                    // A local failure after the upstream's 2xx: the binding
                    // is unusable or the charge could not be settled.
                    let settlement_failure = settled.err().map(|cause| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            storage_failure("request settlement unavailable", &cause),
                        )
                    });
                    let local_failure = binding.err().or(settlement_failure);
                    let outcome = if local_failure.is_some() {
                        "failed"
                    } else {
                        "success"
                    };
                    if let Some(route) = route {
                        state.routing_stats.record(
                            route.id,
                            provider.id,
                            model,
                            local_failure.is_none(),
                            first_byte_ms,
                        );
                    }
                    record_attempt(
                        &state,
                        crate::observability::NewAttempt {
                            request_id: &request_id,
                            provider_id: Some(provider.id),
                            provider_key_id: Some(key_id),
                            model,
                            protocol: Some(crate::relay::outbound_protocol(provider).as_str()),
                            status: outcome,
                            error: local_failure.as_ref().map(|(_, message)| *message),
                            input_tokens,
                            output_tokens,
                            latency_ms: attempt_started.elapsed().as_millis() as i64,
                            bytes_to_upstream: sent_bytes,
                            bytes_from_upstream: upstream_bytes.total(),
                        },
                    )
                    .await;
                    // Without a task handle nothing can be polled later, so the
                    // failure is reported and SDK replays are discouraged. With
                    // one, the client keeps the gateway task id: the upstream
                    // task exists and is billable whatever failed locally.
                    let kept_after_failure = match local_failure {
                        Some((status, message)) if task_mapping.is_none() => {
                            return prepared.error_after_success(status, message);
                        }
                        Some(_) => true,
                        None => false,
                    };
                    let bytes = if let Some(mapping) = &task_mapping {
                        let value = value.as_mut().expect("task response JSON");
                        map_task_response(value, std::slice::from_ref(mapping), false);
                        value.to_string().into_bytes()
                    } else if !task_mappings.is_empty() {
                        if let Some(value) = value.as_mut() {
                            map_task_response(
                                value,
                                &task_mappings,
                                !prepared.batch_tasks.is_empty(),
                            );
                            value.to_string().into_bytes()
                        } else {
                            bytes
                        }
                    } else {
                        bytes
                    };
                    if log_bodies
                        && content_type
                            .as_deref()
                            .is_some_and(|kind| kind.contains("json") || kind.starts_with("text/"))
                    {
                        let _ = state
                            .store
                            .save_response_body(
                                &request_id,
                                &crate::relay::capped_body(&String::from_utf8_lossy(&bytes)),
                            )
                            .await;
                    }
                    if let Some(binding_guard) = binding_guard.as_mut() {
                        binding_guard.keep();
                    }
                    let mut response = passthrough(status, content_type.as_deref(), bytes);
                    if kept_after_failure {
                        response.headers_mut().insert(
                            "x-should-retry",
                            axum::http::HeaderValue::from_static("false"),
                        );
                    }
                    return response;
                }
            }
        }
        // A lookup error affects the final response, not another candidate's
        // retry or cooldown. On its own it schedules neither.
        if max_attempts != 0 {
            break;
        }
        if quota_error.is_some() {
            break;
        }
        if attempts_used > attempts_before_round {
            if !retryable_failure {
                break;
            }
            // Every candidate failed this round; wait before the next round so
            // an all-down upstream is not hammered.
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            continue;
        }
        // No attempt ran: every key is cooling down. Wait for the earliest
        // cooldown to expire; without any cooldown the candidates are
        // permanently unavailable (no key / all excluded).
        match next_ready {
            Some(until) => {
                let wait = (until - chrono::Utc::now())
                    .to_std()
                    .unwrap_or(std::time::Duration::from_secs(1))
                    .clamp(
                        std::time::Duration::from_secs(1),
                        std::time::Duration::from_secs(60),
                    );
                tokio::time::sleep(wait).await;
            }
            None => break,
        }
    }
    let (outcome, status, message) = if let Some(message) = lookup_error {
        ("failed", StatusCode::INTERNAL_SERVER_ERROR, message)
    } else if let Some(message) = quota_error.as_deref() {
        ("quota_denied", StatusCode::TOO_MANY_REQUESTS, message)
    } else {
        (
            "failed",
            StatusCode::SERVICE_UNAVAILABLE,
            "no upstream candidate available",
        )
    };
    if let Err(cause) = guard.complete(outcome, 0, 0, None).await {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            storage_failure("request settlement unavailable", &cause),
        );
    }
    error(status, message)
}
/// Attempt records are observability: a write failure is logged and the
/// request continues, exactly like the streaming path. Returning 500 here
/// used to discard already-successful upstream replies.
async fn record_attempt(state: &AppState, attempt: crate::observability::NewAttempt<'_>) {
    if let Err(cause) = state.store.record_attempt(attempt).await {
        eprintln!("record_attempt failed: {cause}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn built_request(
        prepared: &Prepared,
        rewrite: &crate::rewrite::RewriteConfig,
    ) -> reqwest::Request {
        let provider = crate::Provider {
            id: 1,
            name: "test".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint: "https://example.invalid".into(),
            models: vec![],
            key_count: 1,
            group_id: String::new(),
            enabled: true,
            plugin_id: None,
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        build_request(
            &reqwest::Client::new(),
            &provider,
            "",
            prepared,
            rewrite,
            "target",
        )
        .build()
        .unwrap()
    }

    #[test]
    fn suno_preserves_prepared_json_despite_chat_parameter_rules() {
        let rewrite = crate::rewrite::RewriteConfig {
            param_replace: vec![crate::rewrite::ParamReplaceRule {
                field: "prompt".into(),
                pattern: "original".into(),
                replacement: "changed".into(),
            }],
            param_defaults: vec![crate::rewrite::ParamDefaultRule {
                field: "temperature".into(),
                value: json!(0.5),
            }],
            ..Default::default()
        };
        let body = Bytes::from_static(br#"{ "prompt": "original", "tags": "jazz" }"#);
        let value = serde_json::from_slice(&body).unwrap();
        let mut submit = json_prepared("suno/submit/music", Some("suno"), body.clone(), value);
        submit.suno = true;
        submit.model = Some("suno_music".into());
        let request = built_request(&submit, &rewrite);
        assert_eq!(request.body().unwrap().as_bytes().unwrap(), &body[..]);

        let batch = Bytes::from_static(br#"{ "ids": ["upstream-id"] }"#);
        let value = serde_json::from_slice(&batch).unwrap();
        let mut fetch = json_prepared("suno/fetch", None, batch.clone(), value);
        fetch.suno = true;
        let request = built_request(&fetch, &rewrite);
        assert_eq!(request.body().unwrap().as_bytes().unwrap(), &batch[..]);

        let value = serde_json::from_slice(&body).unwrap();
        let image = json_prepared("images/generations", None, body, value);
        let request = built_request(&image, &rewrite);
        let bytes = request.body().unwrap().as_bytes().unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(bytes).unwrap(),
            json!({"model": "target", "prompt": "changed", "tags": "jazz", "temperature": 0.5})
        );
    }

    #[test]
    fn batch_logs_client_ids_and_sends_only_upstream_ids() {
        let body = Bytes::from_static(br#"{ "ids": ["local"] }"#);
        let value = serde_json::from_slice(&body).unwrap();
        let mut batch = json_prepared("suno/fetch", None, body, value);
        batch.batch_tasks.push("local".into());
        let logged = batch
            .finalize_payload(false, true, &[("remote".into(), "local".into())])
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&logged).unwrap(),
            json!({"ids":["local"]})
        );
        let Payload::Json { bytes, value } = batch.payload else {
            panic!("expected batch JSON")
        };
        assert_eq!(value, json!({"ids":["remote"]}));
        assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), value);
    }

    #[test]
    fn static_content_type_replaces_json_once_and_preserves_multipart_boundary() {
        let custom = "application/json; charset=utf-8";
        let rewrite = crate::rewrite::RewriteConfig {
            headers: vec![crate::rewrite::HeaderRule {
                name: "content-TYPE".into(),
                value: custom.into(),
            }],
            ..Default::default()
        };
        let body = Bytes::from_static(b"{}");
        let value = serde_json::from_slice(&body).unwrap();
        let mut prepared = json_prepared("embeddings", None, body, value);
        for suno in [false, true] {
            prepared.suno = suno;
            let request = built_request(&prepared, &rewrite);
            let types = request.headers().get_all(header::CONTENT_TYPE);
            assert_eq!(types.iter().count(), 1);
            assert_eq!(request.headers()[header::CONTENT_TYPE], custom);
        }

        prepared.suno = false;
        prepared.payload = Payload::Parts(vec![Part {
            name: "model".into(),
            file_name: None,
            content_type: None,
            bytes: b"input".to_vec(),
        }]);
        let request = built_request(&prepared, &rewrite);
        let types = request.headers().get_all(header::CONTENT_TYPE);
        assert_eq!(types.iter().count(), 1);
        assert!(
            request.headers()[header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with("multipart/form-data; boundary=")
        );
    }

    #[test]
    fn context_fit_estimate_uses_wire_payload_not_log_text() {
        // GET polls carry no body. The estimate must still floor at 1.
        let mut poll = Prepared {
            path: "videos/task".into(),
            suno: false,
            get: true,
            payload: Payload::None,
            model: None,
            task_kind: None,
            required_task: Some("task".into()),
            batch_tasks: Vec::new(),
        };
        assert!(poll.finalize_payload(false, true, &[]).unwrap().is_none());
        assert_eq!(poll.payload.size(), 0);
        assert_eq!(((poll.payload.size() as i64 + 3) / 4).max(1), 1);

        let body = Bytes::from_static(b"{\"model\":\"m\",\"input\":\"0123456789ab\"}");
        let prepared = json_prepared(
            "embeddings",
            None,
            body.clone(),
            serde_json::from_slice(&body).unwrap(),
        );
        assert_eq!(prepared.payload.size(), body.len());
        assert_eq!(
            ((prepared.payload.size() as i64 + 3) / 4).max(1),
            ((body.len() as i64 + 3) / 4).max(1)
        );

        let parts = Payload::Parts(vec![
            Part {
                name: "file".into(),
                file_name: Some("a.bin".into()),
                content_type: None,
                bytes: vec![0; 100],
            },
            Part {
                name: "model".into(),
                file_name: None,
                content_type: None,
                bytes: vec![0; 8],
            },
        ]);
        assert_eq!(parts.size(), 108);
    }
}

#[cfg(test)]
mod usage_tokens_tests {
    use super::usage_tokens;
    use serde_json::json;

    #[test]
    fn openai_usage_stays_inclusive() {
        let value = json!({"usage": {
            "prompt_tokens": 100, "completion_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 40}
        }});
        assert_eq!(usage_tokens(&value).unwrap(), (100, 20, 40, 0));
    }

    #[test]
    fn anthropic_native_usage_normalizes_to_inclusive_input() {
        // A relay passing Anthropic usage through verbatim: input EXCLUDES
        // cache reads/writes; billing passes cached_included=true, so the
        // bare input must be folded in here or it would be clamped away.
        let value = json!({"usage": {
            "input_tokens": 100, "output_tokens": 20,
            "cache_read_input_tokens": 30, "cache_creation_input_tokens": 10
        }});
        assert_eq!(usage_tokens(&value).unwrap(), (140, 20, 30, 10));
    }

    #[test]
    fn total_only_usage_falls_back_without_cache_parts() {
        let value = json!({"usage": {"total_tokens": 55}});
        assert_eq!(usage_tokens(&value).unwrap(), (55, 0, 0, 0));
    }
}
