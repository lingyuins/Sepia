//! OpenAI-compatible auxiliary endpoints: embeddings, rerank, moderations,
//! image generation/editing, speech, transcription/translation, video and
//! music generation, and search. Bodies otherwise pass through verbatim;
//! routing, key scopes, quotas and observation match inference.
//! Only OpenAI/OpenAIResponses providers serve these endpoints. Async video
//! and Suno tasks expose gateway IDs mapped to their submitting endpoint/key
//! and upstream ID, so independent upstream task counters never alias.
use crate::{
    ProviderProtocol, Store,
    server::{
        AppState, ProtocolCredential, error, extract_credential, model_allowed, route_for_model,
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
use sqlx::Row;
use std::{net::SocketAddr, time::Instant};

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
    log_request: String,
}
enum Payload {
    None,
    Raw {
        bytes: Vec<u8>,
        content_type: String,
    },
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
            Payload::Raw { bytes, .. } => bytes.len(),
            Payload::Parts(parts) => parts.iter().map(|part| part.bytes.len()).sum(),
        }
    }
}
struct TaskRow {
    provider_id: i64,
    provider_key_id: Option<i64>,
    model: String,
    upstream_task_id: String,
    endpoint: Option<String>,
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
fn raw_prepared(path: &str, task_kind: Option<&'static str>, body: Bytes) -> Prepared {
    Prepared {
        path: path.into(),
        suno: false,
        get: false,
        payload: Payload::Raw {
            bytes: body.to_vec(),
            content_type: "application/json".into(),
        },
        model: None,
        task_kind,
        required_task: None,
        batch_tasks: Vec::new(),
        log_request: String::from_utf8_lossy(&body).into_owned(),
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
    let mut prepared = raw_prepared("embeddings", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("rerank", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("moderations", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("images/generations", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("audio/speech", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("search", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("alpha/search", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("tools/search", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("tools/fetch", None, body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("videos", Some("video"), body);
    prepared.model = body_model(&value);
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
    let mut prepared = raw_prepared("video/generations", Some("video"), body);
    prepared.model = body_model(&value);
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
        log_request: String::new(),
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
        log_request: String::new(),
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
    if let Err(response) = json_body(body.clone()).await {
        return *response;
    }
    let mut prepared = raw_prepared(&format!("suno/submit/{action}"), Some("suno"), body);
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
    let mut prepared = raw_prepared("suno/fetch", None, body);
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
        log_request: String::new(),
    };
    forward(state, headers, peer.ip(), prepared).await
}

async fn multipart_prepared(
    path: &str,
    mut multipart: Multipart,
) -> Result<Prepared, Box<Response>> {
    let mut parts = Vec::new();
    let mut model = None;
    let mut fields = Vec::new();
    while let Ok(Some(field)) = multipart.next_field().await {
        let name = field.name().unwrap_or_default().to_string();
        let file_name = field.file_name().map(str::to_owned);
        let content_type = field.content_type().map(str::to_owned);
        let bytes = match field.bytes().await {
            Ok(bytes) => bytes.to_vec(),
            Err(_) => {
                return Err(Box::new(error(
                    StatusCode::BAD_REQUEST,
                    "invalid multipart field",
                )));
            }
        };
        if name == "model" && file_name.is_none() {
            model = String::from_utf8(bytes.clone())
                .ok()
                .filter(|m| !m.is_empty());
        }
        fields.push(name.clone());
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
        model: model.clone(),
        task_kind: None,
        required_task: None,
        batch_tasks: Vec::new(),
        log_request: json!({"model":model,"fields":fields}).to_string(),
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

async fn task_row(store: &Store, client_key_id: i64, task_id: &str, kind: &str) -> Option<TaskRow> {
    let row = sqlx::query(
        "SELECT provider_id, provider_key_id, model, COALESCE(upstream_task_id, task_id) AS upstream_task_id, endpoint FROM auxiliary_tasks WHERE task_id = ? AND client_key_id = ? AND kind = ?",
    )
    .bind(task_id)
    .bind(client_key_id)
    .bind(kind)
    .fetch_optional(&store.pool)
    .await
    .ok()??;
    Some(TaskRow {
        provider_id: row.get("provider_id"),
        provider_key_id: row.get("provider_key_id"),
        model: row.get("model"),
        upstream_task_id: row.get("upstream_task_id"),
        endpoint: row.get("endpoint"),
    })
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
    let candidate = value
        .get("id")
        .or_else(|| value.get("task_id"))
        .or_else(|| value.get("data"));
    match candidate {
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        Some(data) => data
            .get("task_id")
            .or_else(|| data.get("id"))
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        _ => None,
    }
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
    let mut builder = if prepared.get {
        http.get(url)
    } else {
        let builder = http.post(url);
        match &prepared.payload {
            Payload::None => builder,
            Payload::Raw {
                bytes,
                content_type,
            } => {
                let builder = builder.header(reqwest::header::CONTENT_TYPE, content_type);
                // Built-in parameter rewriting applies to verbatim JSON bodies
                // only; non-JSON payloads pass through untouched.
                let is_json = content_type
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .eq_ignore_ascii_case("application/json");
                if is_json
                    && ((!prepared.suno && prepared.model.as_deref() != Some(model))
                        || !rewrite.param_replace.is_empty()
                        || !rewrite.param_defaults.is_empty())
                {
                    if let Ok(mut value) = serde_json::from_slice::<Value>(bytes) {
                        if !prepared.suno
                            && let Some(object) = value.as_object_mut()
                        {
                            object.insert("model".into(), json!(model));
                        }
                        let rewritten = crate::rewrite::apply_raw_params(value, rewrite);
                        builder.json(&rewritten)
                    } else {
                        builder.body(bytes.clone())
                    }
                } else {
                    builder.body(bytes.clone())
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
    for (name, value) in crate::rewrite::header_pairs(rewrite) {
        builder = builder.header(name.as_str(), value.as_str());
    }
    crate::relay::authorize(builder, crate::protocol::Protocol::OpenAI, secret)
        // Auxiliary tasks (image/video generation) legitimately run far longer
        // than inference first-byte budgets; keep their own total budget.
        .timeout(std::time::Duration::from_secs(300))
}

async fn forward(
    state: AppState,
    headers: HeaderMap,
    peer: std::net::IpAddr,
    mut prepared: Prepared,
) -> Response {
    let peer = crate::client_ip::client_ip(&headers, peer, state.trusted_proxy);
    let token = match extract_credential(&headers, ProtocolCredential::OpenAI, None) {
        Ok(token) => token,
        Err(status) => return error(status, "invalid or missing API credentials"),
    };
    let client = match state.store.authenticate_client(&token).await {
        Ok(Some(client)) => client,
        _ => return error(StatusCode::UNAUTHORIZED, "invalid API key"),
    };
    let policy = match state.store.client_policy(client.id).await {
        Ok(policy) => policy,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "client policy unavailable",
            );
        }
    };
    if !Store::ip_allowed(&policy, peer) {
        return error(StatusCode::FORBIDDEN, "client IP is not allowed");
    }
    // Every task is authorized before any upstream request. Batches may not
    // mix submitting channels because a single upstream cannot serve them.
    let mut pinned = None;
    let mut task_mappings = Vec::new();
    if let Some(task_id) = &prepared.required_task {
        let kind = if prepared.suno { "suno" } else { "video" };
        let Some(task) = task_row(&state.store, client.id, task_id, kind).await else {
            return error(StatusCode::NOT_FOUND, "unknown task");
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
            let Some(task) = task_row(&state.store, client.id, task_id, "suno").await else {
                return error(StatusCode::NOT_FOUND, "unknown task");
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
        if !task_mappings.is_empty()
            && let Payload::Raw { bytes, .. } = &mut prepared.payload
        {
            // The batch handler already validated this JSON and its ids array.
            let mut value: Value = serde_json::from_slice(bytes).expect("validated Suno batch");
            value["ids"] = json!(task_mappings.iter().map(|(id, _)| id).collect::<Vec<_>>());
            *bytes = value.to_string().into_bytes();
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
    if snapshot.log_bodies && !prepared.log_request.is_empty() {
        let _ = state
            .store
            .save_request_body(
                &request_id,
                &crate::relay::capped_body(&prepared.log_request),
            )
            .await;
    }
    if pinned.is_none() && !model_allowed(&client, &snapshot.routes, &model) {
        guard.reject("denied").await;
        return error(StatusCode::FORBIDDEN, "model is not allowed by this key");
    }
    let route = route_for_model(&snapshot.routes, &model);
    if pinned.is_none() && route.is_none() {
        guard.reject("no_route").await;
        return error(StatusCode::NOT_FOUND, "no route for model");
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
        if message.contains("quota") || message.contains("pricing") {
            guard.reject("quota_denied").await;
            return error(StatusCode::TOO_MANY_REQUESTS, message);
        }
        guard.reject("failed").await;
        return error(StatusCode::INTERNAL_SERVER_ERROR, "quota unavailable");
    }
    let providers = &snapshot.providers;
    let mut attempts_used = 0;
    let mut quota_error = None;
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
            if !state
                .store
                .provider_allowed(client.id, provider.id)
                .await
                .unwrap_or(false)
            {
                continue;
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
                    _ => vec![crate::store::ProviderEndpoint {
                        id: 0,
                        endpoint: provider.endpoint.clone(),
                    }],
                },
            };
            let addresses: Vec<_> = match pinned_key
                .as_ref()
                .filter(|_| pinned.as_ref().is_none_or(|task| task.endpoint.is_none()))
            {
                Some(key_id) => {
                    let owner = state
                        .store
                        .provider_keys(provider.id)
                        .await
                        .unwrap_or_default()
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
                let mut attempted_keys = Vec::new();
                loop {
                    if max_attempts != 0 && attempts_used >= max_attempts {
                        break 'candidates;
                    }
                    let (key_id, secret) = match pinned_key {
                        Some(key_id) => match state
                            .store
                            .upstream_key_by_id(provider.id, *key_id, &state.keys)
                            .await
                        {
                            Ok(secret) => (*key_id, secret),
                            Err(_) => continue 'addresses,
                        },
                        None => {
                            let health = state.key_health.lock().await;
                            match state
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
                            {
                                Ok(Some(key)) => key,
                                _ => continue 'addresses,
                            }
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
                            if message.contains("quota") || message.contains("pricing") {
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
                            retryable_failure = true;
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
                            // selected proxy entry must not cool the key.
                            if !(selection.entry_id.is_some() && error.is_connect()) {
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
                                    status: "retry",
                                    error: Some("upstream unavailable"),
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: attempt_started.elapsed().as_millis() as i64,
                                },
                            )
                            .await;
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
                        let bytes = response.bytes().await.unwrap_or_default().to_vec();
                        // 407 is retryable only through a pool entry (proxy-auth
                        // fault → rotate nodes); a direct upstream's 407 keeps
                        // passing through verbatim.
                        let retry = matches!(
                            status.as_u16(),
                            429 | 408 | 500 | 502 | 503 | 504 | 401 | 403
                        ) || (selection.entry_id.is_some() && status.as_u16() == 407);
                        let endpoint_unsupported = matches!(status.as_u16(), 404 | 405 | 501);
                        let error = crate::relay::http_attempt_error(
                            status,
                            &prepared.path,
                            snapshot.log_bodies.then_some(bytes.as_slice()),
                            [&secret, &token],
                        );
                        record_attempt(
                            &state,
                            crate::observability::NewAttempt {
                                request_id: &request_id,
                                provider_id: Some(provider.id),
                                provider_key_id: Some(key_id),
                                model,
                                status: if retry || endpoint_unsupported || !last_address {
                                    "retry"
                                } else {
                                    "failed"
                                },
                                error: Some(&error),
                                input_tokens: 0,
                                output_tokens: 0,
                                latency_ms: attempt_started.elapsed().as_millis() as i64,
                            },
                        )
                        .await;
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
                            if pinned_key.is_none()
                                && matches!(
                                    status,
                                    StatusCode::UNAUTHORIZED
                                        | StatusCode::FORBIDDEN
                                        | StatusCode::TOO_MANY_REQUESTS
                                )
                            {
                                continue;
                            }
                            continue 'addresses;
                        }
                        if endpoint_unsupported {
                            continue 'addresses;
                        }
                        // Terminal upstream errors pass through verbatim so clients
                        // see the provider's own status and error body.
                        let _ = guard.complete("failed", 0, 0, None).await;
                        return passthrough(status, content_type.as_deref(), bytes);
                    }
                    let bytes = match response.bytes().await {
                        Ok(bytes) => bytes.to_vec(),
                        Err(_) => {
                            retryable_failure = true;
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
                                    status: "retry",
                                    error: Some("upstream body unavailable"),
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: attempt_started.elapsed().as_millis() as i64,
                                },
                            )
                            .await;
                            continue 'addresses;
                        }
                    };
                    let mut value: Option<Value> = serde_json::from_slice(&bytes).ok();
                    // The upstream may already have started a billable job. A
                    // binding error is terminal and must never resubmit it.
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
                            .map(|task_id| Some((id, task_id)))
                            .map_err(|cause| {
                                eprintln!("task binding failed for {request_id}: {cause}");
                                (
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "task binding unavailable; upstream task may already exist",
                                )
                            }),
                        }
                    } else {
                        Ok(None)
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
                    let outcome = if binding.is_ok() { "success" } else { "failed" };
                    if let Some(route) = route {
                        state.routing_stats.record(
                            route.id,
                            provider.id,
                            model,
                            binding.is_ok(),
                            first_byte_ms,
                        );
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
                    record_attempt(
                        &state,
                        crate::observability::NewAttempt {
                            request_id: &request_id,
                            provider_id: Some(provider.id),
                            provider_key_id: Some(key_id),
                            model,
                            status: outcome,
                            error: binding.as_ref().err().map(|(_, message)| *message),
                            input_tokens,
                            output_tokens,
                            latency_ms: attempt_started.elapsed().as_millis() as i64,
                        },
                    )
                    .await;
                    let cost = pricing.charge(
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        cache_write_tokens,
                    );
                    if guard
                        .complete(outcome, input_tokens, output_tokens, cost)
                        .await
                        .is_err()
                    {
                        return error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "request settlement unavailable",
                        );
                    }
                    let mapping = match binding {
                        Ok(mapping) => mapping,
                        Err((status, message)) => return error(status, message),
                    };
                    let bytes = if let Some(mapping) = mapping {
                        let value = value.as_mut().expect("task response JSON");
                        map_task_response(value, &[mapping], false);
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
                    if snapshot.log_bodies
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
                    return passthrough(StatusCode::OK, content_type.as_deref(), bytes);
                }
            }
        }
        if max_attempts != 0 {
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
        if quota_error.is_some() {
            break;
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
    if let Some(message) = quota_error {
        let _ = guard.complete("quota_denied", 0, 0, None).await;
        return error(StatusCode::TOO_MANY_REQUESTS, message);
    }
    let _ = guard.complete("failed", 0, 0, None).await;
    error(
        StatusCode::SERVICE_UNAVAILABLE,
        "no upstream candidate available",
    )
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

    #[test]
    fn context_fit_estimate_uses_wire_payload_not_log_text() {
        // GET polls carry no body and an empty log string; the estimate must
        // still floor at 1 instead of collapsing to the empty-log length.
        let poll = Prepared {
            path: "videos/task".into(),
            suno: false,
            get: true,
            payload: Payload::None,
            model: None,
            task_kind: None,
            required_task: Some("task".into()),
            batch_tasks: Vec::new(),
            log_request: String::new(),
        };
        assert_eq!(poll.payload.size(), 0);
        assert_eq!(((poll.payload.size() as i64 + 3) / 4).max(1), 1);

        let body = Bytes::from_static(b"{\"model\":\"m\",\"input\":\"0123456789ab\"}");
        let prepared = raw_prepared("embeddings", None, body.clone());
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
