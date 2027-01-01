use crate::{
    Provider, Store,
    protocol::{
        ChatRequest, ChatResponse, Protocol, SseDecoder, SseEncoder, StreamEvent, encode_request,
        encode_response,
    },
};
use axum::{
    body::Body,
    http::{HeaderMap, Response, StatusCode, header},
};
use futures_util::StreamExt;
use serde_json::json;
use std::{convert::Infallible, time::Instant};

pub fn protected_http_client(connect_seconds: u64) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(connect_seconds))
        .user_agent(concat!("Sepia/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|e| e.to_string())
}
pub fn outbound_protocol(provider: &Provider) -> Protocol {
    match provider.protocol {
        crate::ProviderProtocol::OpenAI
        | crate::ProviderProtocol::OpenAIChatFirst
        | crate::ProviderProtocol::OpenAIChatOnly => Protocol::OpenAI,
        crate::ProviderProtocol::Anthropic => Protocol::Anthropic,
        crate::ProviderProtocol::Gemini => Protocol::Gemini,
        crate::ProviderProtocol::OpenAIResponses | crate::ProviderProtocol::OpenAIResponsesOnly => {
            Protocol::OpenAIResponses
        }
    }
}
/// The protocol version segment a provider endpoint may already carry.
/// Operators paste either the raw host (`https://api.example.com`) or the
/// versioned base (`https://api.example.com/v1`); both must reach the same
/// upstream paths, so a trailing version segment is stripped before the
/// protocol path (which carries its own version where the protocol needs it)
/// is appended. Gemini endpoints conventionally end in `/v1beta`.
fn version_suffix(protocol: Protocol) -> &'static [&'static str] {
    match protocol {
        Protocol::OpenAI | Protocol::OpenAIResponses | Protocol::Anthropic => &["/v1"],
        Protocol::Gemini => &["/v1beta", "/v1"],
    }
}
/// Trim trailing slashes and one trailing protocol version segment.
pub fn api_base(endpoint: &str, protocol: Protocol) -> String {
    let mut base = endpoint.trim_end_matches('/');
    for suffix in version_suffix(protocol) {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped;
            break;
        }
    }
    base.trim_end_matches('/').to_string()
}
pub fn upstream_url(protocol: Protocol, provider: &Provider, model: &str, stream: bool) -> String {
    let path = match protocol {
        Protocol::OpenAI => "v1/chat/completions".into(),
        Protocol::Anthropic => "v1/messages".into(),
        Protocol::Gemini => format!(
            "v1beta/models/{}:{}",
            url::form_urlencoded::byte_serialize(model.as_bytes()).collect::<String>(),
            if stream {
                "streamGenerateContent?alt=sse"
            } else {
                "generateContent"
            }
        ),
        Protocol::OpenAIResponses => "v1/responses".into(),
    };
    format!("{}/{path}", api_base(&provider.endpoint, protocol))
}
pub fn endpoint_label(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::OpenAI => "chat/completions",
        Protocol::Anthropic => "messages",
        Protocol::Gemini => "generateContent",
        Protocol::OpenAIResponses => "responses",
    }
}
/// Try another key in this leg, but never start a new round for this failure.
pub(crate) fn is_key_rejection(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

pub fn authorize(
    request: reqwest::RequestBuilder,
    protocol: Protocol,
    secret: &str,
) -> reqwest::RequestBuilder {
    match protocol {
        Protocol::OpenAI | Protocol::OpenAIResponses => request.bearer_auth(secret),
        Protocol::Anthropic => request
            .header("x-api-key", secret)
            .header("anthropic-version", "2023-06-01"),
        Protocol::Gemini => request.header("x-goog-api-key", secret),
    }
}
/// Per-attempt outbound budgets from the runtime settings snapshot. The TCP
/// connect budget lives on the shared reqwest client (`AppState::http()`
/// rebuilds it when the setting changes); these two bound the response wait.
#[derive(Clone, Copy)]
pub struct Timeouts {
    pub first_byte_seconds: u64,
    pub stream_idle_seconds: u64,
}
pub(crate) const PERSISTENT_TIMEOUT_SECONDS: u64 = 25 * 60 * 60;

/// Once an upstream job is stored, dropping the local worker (e.g. on client
/// cancellation) must also release the work on the submitting channel.
struct PersistentPoll {
    client: reqwest::Client,
    secret: zeroize::Zeroizing<String>,
    headers: HeaderMap,
    url: String,
    timeout: std::time::Duration,
    active: bool,
}

impl Drop for PersistentPoll {
    fn drop(&mut self) {
        if self.active {
            let client = self.client.clone();
            let url = format!("{}/cancel", self.url);
            let timeout = self.timeout;
            let secret = self.secret.clone();
            let headers = self.headers.clone();
            tokio::spawn(async move {
                let _ = client
                    .post(url)
                    .headers(headers)
                    .bearer_auth(secret.as_str())
                    .timeout(timeout)
                    .send()
                    .await;
            });
        }
    }
}

pub(crate) enum PersistentResult {
    Finished(serde_json::Value),
    InterruptedByMaintenance,
}

#[allow(clippy::too_many_arguments)] // Drain budget + the upstream byte counter for this attempt.
pub(crate) async fn poll_persistent_response(
    client: &reqwest::Client,
    provider: &Provider,
    secret: &str,
    headers: HeaderMap,
    response: reqwest::Response,
    timeout: std::time::Duration,
    drain: Option<&crate::maintenance::DrainWatch>,
    upstream_bytes: &crate::traffic::UpstreamCounter,
) -> PersistentResult {
    use crate::maintenance::DrainWatch;
    use PersistentResult::{Finished, InterruptedByMaintenance};
    use serde_json::{Value, json};
    let failed = |message: &str| {
        Finished(
            json!({"status":"failed","output":[],"error":{"code":"server_error","message":message}}),
        )
    };
    // The upstream has already accepted this submission: a maintenance freeze
    // must not discard the reply that names the task. Only a real read error
    // fails it; the freeze interrupts the polling that follows instead. The
    // read itself is bounded by the first-byte budget so a body that never
    // arrives cannot hold the request (and a drain) open forever.
    let mut value =
        match tokio::time::timeout(timeout, read_persistent_json(response, upstream_bytes)).await {
            Ok(Ok(value)) => value,
            Ok(Err(_)) => return failed("invalid upstream background submission response"),
            Err(_) => return failed("upstream background submission response timed out"),
        };
    let active = |value: &Value| matches!(value["status"].as_str(), Some("queued" | "in_progress"));
    if !active(&value) {
        return Finished(value);
    }
    let Some(id) = value["id"].as_str().filter(|id| {
        id.starts_with("resp_")
            && id.len() <= 256
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    }) else {
        return failed("invalid upstream background response id");
    };
    let mut poll = PersistentPoll {
        client: client.clone(),
        secret: zeroize::Zeroizing::new(secret.to_owned()),
        headers,
        url: format!(
            "{}/v1/responses/{id}",
            api_base(&provider.endpoint, Protocol::OpenAIResponses)
        ),
        timeout,
        active: true,
    };
    let wait = async {
        while active(&value) {
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            let result = poll
                .client
                .get(&poll.url)
                .headers(poll.headers.clone())
                .bearer_auth(poll.secret.as_str())
                .timeout(poll.timeout)
                .send()
                .await;
            let Ok(response) = result else {
                continue;
            };
            if response.status().is_server_error()
                || response.status() == StatusCode::TOO_MANY_REQUESTS
            {
                continue;
            }
            if !response.status().is_success() {
                return Err("upstream background polling rejected the request");
            }
            value = read_persistent_json(response, upstream_bytes).await?;
        }
        Ok(value)
    };
    let polling = tokio::time::timeout(
        std::time::Duration::from_secs(PERSISTENT_TIMEOUT_SECONDS),
        wait,
    );
    // The poll contains only sleeps and HTTP I/O. An interrupted poll leaves
    // the guard armed for one best-effort cancellation on the original channel.
    match DrainWatch::until(drain, polling).await {
        Some(Ok(Ok(value))) => {
            poll.active = false;
            Finished(value)
        }
        Some(Ok(Err(message))) => failed(message),
        Some(Err(_)) => failed("upstream background polling timed out"),
        None => InterruptedByMaintenance,
    }
}

pub(crate) async fn read_persistent_json(
    mut response: reqwest::Response,
    upstream_bytes: &crate::traffic::UpstreamCounter,
) -> Result<serde_json::Value, &'static str> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "upstream background response interrupted")?
    {
        if bytes.len().saturating_add(chunk.len()) > crate::stream_capture::RESPONSE_LIMIT {
            return Err("upstream background response exceeds 16 MiB");
        }
        upstream_bytes.record(chunk.len() as u64);
        bytes.extend_from_slice(&chunk);
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "invalid upstream background response")?;
    if !matches!(
        value["status"].as_str(),
        Some("queued" | "in_progress" | "completed" | "incomplete" | "failed" | "cancelled")
    ) {
        return Err("unknown upstream background response status");
    }
    Ok(value)
}
impl Default for Timeouts {
    fn default() -> Self {
        Self {
            first_byte_seconds: 60,
            stream_idle_seconds: 60,
        }
    }
}
/// Plugin upstream-rewrite hook output: an optional replacement outbound JSON
/// body and non-sensitive headers. Auth and URL always derive from the leg protocol.
#[derive(Default)]
pub struct Overrides {
    pub body: Option<serde_json::Value>,
    pub headers: Vec<(String, String)>,
}

/// Replace body defaults (especially Content-Type) instead of appending a
/// second value via RequestBuilder::header.
pub(crate) fn apply_request_headers(
    request: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    let mut overrides = HeaderMap::new();
    for (name, value) in headers {
        let (Ok(key), Ok(val)) = (
            name.parse::<header::HeaderName>(),
            value.parse::<header::HeaderValue>(),
        ) else {
            // Let reqwest report the invalid header as a builder error.
            return request.header(name.as_str(), value.as_str());
        };
        overrides.insert(key, val);
    }
    request.headers(overrides)
}

/// A relay leg failure with its proxy attribution. `proxy_fault` is true ONLY
/// for connection-level transport errors (the proxy or upstream could not be
/// reached); a first-byte timeout or an encode error means the proxy already
/// forwarded the request, so it must never count against proxy health.
#[derive(Debug)]
pub struct RelayError {
    pub message: String,
    pub proxy_fault: bool,
    /// A session is offline or busy. A reconnect can restore it immediately.
    pub session_unavailable: bool,
    /// The upstream did not start answering within the first-byte budget.
    /// That describes this request's upstream latency, not the key: a caller
    /// must never cool the key down for it.
    pub timed_out: bool,
}
impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl RelayError {
    pub fn upstream(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            proxy_fault: false,
            session_unavailable: false,
            timed_out: false,
        }
    }
    /// A streaming leg whose response headers did not arrive within the
    /// first-byte budget.
    pub fn timeout() -> Self {
        Self {
            message: "upstream timed out".into(),
            proxy_fault: false,
            session_unavailable: false,
            timed_out: true,
        }
    }
    pub fn transport(error: &reqwest::Error) -> Self {
        Self {
            message: if error.is_timeout() {
                "upstream timed out".into()
            } else {
                "upstream unavailable".into()
            },
            proxy_fault: error.is_connect(),
            session_unavailable: false,
            timed_out: error.is_timeout(),
        }
    }
}
#[allow(clippy::too_many_arguments)] // One outbound leg: target, credentials, request, protocol, plugin overrides, budgets.
pub async fn call_with_overrides(
    client: &reqwest::Client,
    provider: &Provider,
    secret: &str,
    request: &ChatRequest,
    model: &str,
    protocol: Protocol,
    overrides: &Overrides,
    timeouts: Timeouts,
) -> Result<(reqwest::Response, u64), RelayError> {
    let body = match &overrides.body {
        Some(value) => value.clone(),
        None => encode_request(protocol, request, model).map_err(RelayError::upstream)?,
    };
    // `.json` serializes compactly, so the string length is the exact wire
    // body length sent to the upstream (application-layer bytes).
    let sent_bytes = body.to_string().len() as u64;
    let outgoing = client
        .post(upstream_url(protocol, provider, model, request.stream))
        .json(&body);
    let outgoing = apply_request_headers(outgoing, &overrides.headers);
    let outgoing = authorize(outgoing, protocol, secret);
    let sent = if request.stream {
        // A reqwest total timeout would also bound the SSE body and cut long
        // streams; bound only the header wait here. The chunk gap is bounded
        // by `stream_idle_seconds` inside `stream_response`.
        tokio::time::timeout(
            std::time::Duration::from_secs(timeouts.first_byte_seconds),
            outgoing.send(),
        )
        .await
        .map_err(|_| RelayError::timeout())?
    } else {
        outgoing
            .timeout(std::time::Duration::from_secs(timeouts.first_byte_seconds))
            .send()
            .await
    };
    sent.map(|response| (response, sent_bytes))
        .map_err(|error| RelayError::transport(&error))
}
/// Bodies are stored verbatim up to a hard cap so one huge multimodal payload
/// cannot bloat the log database; truncation is explicit, never silent.
pub fn capped_body(body: &str) -> String {
    const LIMIT: usize = crate::stream_capture::BODY_LIMIT;
    if body.len() <= LIMIT {
        return body.to_string();
    }
    let mut end = LIMIT;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…[truncated, {} bytes total]", &body[..end], body.len())
}

const ERROR_BODY_LIMIT: usize = 16 * 1024;

/// Read only small error replies, and never delay failover indefinitely for logs.
pub(crate) async fn read_http_error_body(mut response: reqwest::Response) -> Option<Vec<u8>> {
    tokio::time::timeout(std::time::Duration::from_millis(250), async {
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if chunk.len() > ERROR_BODY_LIMIT - body.len() {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some(body)
    })
    .await
    .ok()
    .flatten()
}

pub(crate) fn http_attempt_error(
    status: StatusCode,
    endpoint: &str,
    body: Option<&[u8]>,
    secrets: [&str; 2],
) -> String {
    let mut diagnostic = format!("upstream HTTP {status} ({endpoint})");
    // Proxy authentication responses can include credentials not known here.
    let Some(text) = body
        .filter(|body| status.as_u16() != 407 && body.len() <= ERROR_BODY_LIMIT)
        .and_then(|body| std::str::from_utf8(body).ok())
        .map(str::trim)
    else {
        return diagnostic;
    };
    let json = serde_json::from_str::<serde_json::Value>(text).ok();
    let message = match &json {
        Some(value) => value["error"]["message"]
            .as_str()
            .or_else(|| value["error"].as_str())
            .or_else(|| value["message"].as_str())
            .or_else(|| value.as_str()),
        None if !text.starts_with(['<', '{', '[']) => Some(text),
        None => None,
    };
    if let Some(message) = message {
        // Redact before truncating so no partial key is left at the boundary.
        let mut message = message.to_owned();
        for secret in secrets.into_iter().filter(|secret| !secret.is_empty()) {
            message = message.replace(secret, "[redacted]");
        }
        let mut chars = message
            .trim()
            .chars()
            .filter(|ch| !ch.is_control() || *ch == '\n');
        let mut preview: String = chars.by_ref().take(500).collect();
        if chars.next().is_some() {
            preview.push('…');
        }
        if !preview.is_empty() {
            diagnostic.push('\n');
            diagnostic.push_str(&preview);
        }
    }
    diagnostic
}
pub async fn json_response(
    inbound: crate::server::InboundProtocol,
    response: ChatResponse,
    context: Option<&crate::responses::ResponseContext>,
    response_state: Option<(i64, String)>,
    state: &crate::server::AppState,
) -> (Response<Body>, u64) {
    let value = match inbound {
        crate::server::InboundProtocol::Gemini { .. } => {
            encode_response(Protocol::Gemini, &response)
        }
        crate::server::InboundProtocol::Provider(protocol) => encode_response(protocol, &response),
        crate::server::InboundProtocol::OpenAIResponses => {
            let value = context
                .map(|context| crate::responses::encode_response_with_context(&response, context))
                .unwrap_or_else(|| crate::responses::encode_response(&response));
            if let (Some((client_key, id)), Some(context)) = (&response_state, context)
                && (context.store || context.background)
            {
                let id = id.strip_prefix("resp_").unwrap_or(id);
                let output = crate::responses::output_items(&response);
                let status = value
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("failed");
                let mut recorded = Vec::new();
                if context.background && response.native_responses_output.is_some() {
                    // Reconstruct one terminal replay event from the native
                    // snapshot, including hosted tools and reasoning state.
                    let event = format!("response.{status}");
                    recorded.push(
                        serde_json::json!({"type":event,"sequence_number":0,"response":value}),
                    );
                } else if context.background {
                    let mut encoder = crate::responses::StreamEncoder::with_context(
                        response.id.clone(),
                        response.model.clone(),
                        Some(context.clone()),
                    );
                    let mut events = vec![StreamEvent::Start {
                        id: response.id.clone(),
                        model: response.model.clone(),
                    }];
                    events.extend(response.content.iter().cloned().map(StreamEvent::Content));
                    events.push(StreamEvent::Usage {
                        input_tokens: response.input_tokens,
                        output_tokens: response.output_tokens,
                        cached_tokens: response.cached_tokens,
                        cache_write_tokens: response.cache_write_tokens,
                        reasoning_tokens: response.reasoning_tokens,
                    });
                    events.push(StreamEvent::Stop(response.finish_reason));
                    record_response_events(&mut recorded, &encoder.encode(&events));
                    // Reconstruction may cross a second boundary after the snapshot.
                    if let Some(event) = recorded.last_mut()
                        && event["type"] == "response.completed"
                    {
                        event["response"]["completed_at"] = value["completed_at"].clone();
                    }
                }
                match state
                    .store
                    .update_response(*client_key, id, status, &value, &output, &recorded)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return (
                            crate::server::error(StatusCode::CONFLICT, "response was cancelled"),
                            0,
                        );
                    }
                    Err(_) => {
                        let _ = state.store.fail_active_response(*client_key, id).await;
                        return (
                            crate::server::error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "response state unavailable",
                            ),
                            0,
                        );
                    }
                }
            }
            value
        }
    };
    let encoded = value.to_string();
    let bytes = encoded.len() as u64;
    if state.snapshots.get().log_bodies {
        let _ = state
            .store
            .save_response_body(&response.id, &capped_body(&encoded))
            .await;
    }
    (
        Response::builder()
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(encoded))
            .unwrap(),
        bytes,
    )
}
pub struct StreamContext {
    pub store: Store,
    /// Live progress fan-out for the console's log cards (Issue #10).
    pub live: crate::live::LiveRequests,
    /// The in-flight `streaming` attempt row inserted before the stream opened;
    /// concluded in place with the terminal outcome. `None` when the insert
    /// failed (observability is best-effort) — the legacy insert path runs.
    pub attempt_id: Option<i64>,
    pub routing_stats: std::sync::Arc<crate::strategy::RoutingStats>,
    /// Conversation the request belongs to, when the route's strategy keeps
    /// a conversation memory.
    pub conversation: Option<crate::strategy::Conversation>,
    pub route_id: i64,
    pub request_id: String,
    pub provider_id: i64,
    pub provider_key_id: i64,
    pub model: String,
    /// The upstream protocol leg this stream reads; recorded on the attempt
    /// row when the streaming placeholder insert failed and the legacy
    /// single-insert path runs instead.
    pub protocol: Protocol,
    pub pricing: crate::quota::ModelPricing,
    pub guard: crate::lifecycle::RequestGuard,
    pub started: Instant,
    pub first_byte_ms: i64,
    pub request_first_byte_ms: i64,
    /// Inflight slot held for the whole stream; dropped at stream end or on
    /// client disconnect (the stream is dropped mid-flight).
    pub inflight: Option<crate::strategy::InflightGuard>,
    pub log_bodies: bool,
    /// Placeholders the privacy policy put into the request and the values
    /// they stand for; empty when nothing was redacted.
    pub redactions: Vec<crate::privacy::Redaction>,
    pub inbound_protocol: Protocol,
    pub response_context: Option<crate::responses::ResponseContext>,
    pub response_state: Option<(i64, String)>,
    /// Live traffic meter (business client-out rate) and the raw inbound body
    /// length the middleware counted for this request.
    pub traffic: crate::traffic::TrafficMeter,
    pub client_in: u64,
    /// Bytes sent to the upstream on this leg (from `call_with_overrides`).
    pub upstream_sent: u64,
    /// Bytes read from the upstream across admission and the stream.
    pub upstream_bytes: crate::traffic::UpstreamCounter,
}
fn record_response_events(recorded: &mut Vec<serde_json::Value>, encoded: &str) {
    for frame in encoded.split("\n\n") {
        let Some(data) = frame.lines().find_map(|line| line.strip_prefix("data: ")) else {
            continue;
        };
        if let Ok(event) = serde_json::from_str(data) {
            recorded.push(event);
        }
    }
}
fn record_bounded_response_events(
    recorded: &mut Vec<serde_json::Value>,
    encoded: &str,
    budget: &crate::stream_capture::ResponseBudget,
) -> bool {
    // Account for parsed JSON nodes as well as bytes; tiny events are not free.
    let cost = encoded
        .len()
        .saturating_mul(2)
        .saturating_add(encoded.matches("\n\n").count().saturating_mul(512));
    if !budget.charge(cost) {
        return false;
    }
    record_response_events(recorded, encoded);
    true
}

pub(crate) struct ResponseGuard {
    store: Store,
    identity: Option<(i64, String)>,
}
impl ResponseGuard {
    pub(crate) fn new(store: Store, identity: Option<(i64, String)>) -> Self {
        Self { store, identity }
    }

    // A successful relay has either committed the JSON response or handed
    // ownership to the stream. Persist a rejection before returning its HTTP error.
    pub(crate) async fn finish_admission(mut self, status: StatusCode) {
        if !status.is_success()
            && let Some((client_key, id)) = &self.identity
            && let Err(error) = self.store.fail_active_response(*client_key, id).await
        {
            eprintln!("failed to finalize rejected response {id}: {error}");
            return;
        }
        self.identity = None;
    }
}
impl Drop for ResponseGuard {
    fn drop(&mut self) {
        if let Some((client_key, id)) = self.identity.take() {
            let store = self.store.clone();
            let activity = store.maintenance().track_finalization();
            let Ok(runtime) = tokio::runtime::Handle::try_current() else {
                return;
            };
            runtime.spawn(async move {
                let id = id.strip_prefix("resp_").unwrap_or(&id);
                if let Err(error) = store.fail_active_response(client_key, id).await {
                    eprintln!("failed to finalize disconnected response {id}: {error}");
                    return;
                }
                activity.finish_write();
            });
        }
    }
}

pub(crate) type StreamFeed =
    std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<Vec<StreamEvent>, String>> + Send>>;

fn text_tool_call(
    text: &str,
    tools: &[crate::protocol::Tool],
    allowed_tools: &[String],
    choice: crate::protocol::ToolChoice,
) -> Option<crate::protocol::ContentBlock> {
    if choice == crate::protocol::ToolChoice::None {
        return None;
    }
    let payload = text
        .trim()
        .strip_prefix("<tool_call>")?
        .strip_suffix("</tool_call>")?;
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let name = value.get("name")?.as_str()?;
    if !tools.iter().any(|tool| tool.name == name)
        || (!allowed_tools.is_empty() && !allowed_tools.iter().any(|allowed| allowed == name))
    {
        return None;
    }
    let arguments = value.get("arguments")?;
    arguments.as_object()?;
    Some(crate::protocol::ContentBlock::ToolCall {
        id: format!("call_{}", uuid::Uuid::new_v4().simple()),
        name: name.into(),
        arguments: arguments.to_string(),
    })
}

pub(crate) fn normalize_text_response(response: &mut ChatResponse, request: &ChatRequest) {
    use crate::protocol::{ContentBlock, FinishReason};
    if response.finish_reason != FinishReason::Stop
        || !response
            .content
            .iter()
            .all(|block| matches!(block, ContentBlock::Text(_)))
    {
        return;
    }
    if let Some(call) = text_tool_call(
        &response.text,
        &request.tools,
        &request.allowed_tools,
        request.tool_choice,
    ) {
        response.text.clear();
        response.content = vec![call];
        response.finish_reason = FinishReason::ToolUse;
    }
}

pub(crate) fn normalize_text_stream(
    mut feed: StreamFeed,
    tools: Vec<crate::protocol::Tool>,
    allowed_tools: Vec<String>,
    choice: crate::protocol::ToolChoice,
) -> StreamFeed {
    use crate::protocol::{ContentBlock, FinishReason};
    use StreamEvent::*;
    const TAG: &str = "<tool_call>";
    const LIMIT: usize = 64 * 1024;
    Box::pin(async_stream::stream! {
        let mut pending = Vec::new();
        let mut text = String::new();
        let mut eligible = true;
        let mut stopped = false;
        while let Some(result) = feed.next().await {
            if !eligible { yield result; continue; }
            let batch = match result {
                Ok(batch) => batch,
                Err(error) => {
                    yield Err(error);
                    return;
                }
            };
            for event in &batch {
                match event {
                    Delta(part) | Content(ContentBlock::Text(part)) => {
                        if text.len().saturating_add(part.len()) > LIMIT { eligible = false; break; }
                        text.push_str(part);
                        let prefix = text.trim_start();
                        if !TAG.starts_with(prefix) && !prefix.starts_with(TAG) { eligible = false; break; }
                    }
                    Stop(FinishReason::Stop) => stopped = true,
                    Start { .. } | Usage { .. } => {}
                    _ => { eligible = false; break; }
                }
            }
            if !eligible || pending.len() >= 256 {
                eligible = false;
                for batch in std::mem::take(&mut pending) { yield Ok(batch); }
                yield Ok(batch);
            } else {
                pending.push(batch);
            }
        }
        if eligible && stopped && let Some(call) = text_tool_call(&text, &tools, &allowed_tools, choice) {
            let mut events: Vec<_> = pending.into_iter().flatten().filter(|event| matches!(event, Usage { .. })).collect();
            events.push(Content(call));
            events.push(Stop(FinishReason::ToolUse));
            yield Ok(events);
        } else {
            for batch in pending { yield Ok(batch); }
        }
    })
}

// Preserve accounting data on local policy failures without retaining or
// passing the unprocessed upstream payload through an error.
pub(crate) struct ResponseUsage {
    pub input: u64,
    pub output: u64,
    pub cached: u64,
    pub written: u64,
}

impl From<ChatResponse> for ResponseUsage {
    fn from(reply: ChatResponse) -> Self {
        Self {
            input: reply.input_tokens,
            output: reply.output_tokens,
            cached: reply.cached_tokens,
            written: reply.cache_write_tokens,
        }
    }
}

pub(crate) enum StreamPreparationError {
    SubscriptionsUnavailable(&'static str, Option<ResponseUsage>),
    Other(String),
}

impl From<String> for StreamPreparationError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

pub(crate) async fn anthropic_replay(
    mut response: reqwest::Response,
    state: &crate::server::AppState,
    model: &str,
    upstream_bytes: &crate::traffic::UpstreamCounter,
) -> Result<StreamFeed, StreamPreparationError> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("upstream body error: {error}"))?
    {
        if bytes.len().saturating_add(chunk.len()) > crate::stream_capture::RESPONSE_LIMIT {
            return Err(StreamPreparationError::Other(
                "Anthropic fake-stream body exceeds 16 MiB".into(),
            ));
        }
        upstream_bytes.record(chunk.len() as u64);
        bytes.extend_from_slice(&chunk);
    }
    let value = serde_json::from_slice(&bytes)
        .map_err(|error| format!("invalid upstream JSON: {error}"))?;
    let value = match crate::plugin::rewrite_response(state, model, &value).await {
        Ok(value) => value,
        Err(crate::plugin::HookError::SubscriptionsUnavailable(event)) => {
            let usage = crate::protocol::decode_response(Protocol::Anthropic, value)
                .ok()
                .map(ResponseUsage::from);
            return Err(StreamPreparationError::SubscriptionsUnavailable(
                event, usage,
            ));
        }
        Err(crate::plugin::HookError::Execution(message)) => return Err(message.into()),
    };
    let decoded = crate::protocol::decode_response(Protocol::Anthropic, value)?;
    let mut events: Vec<_> = decoded
        .content
        .into_iter()
        .map(StreamEvent::Content)
        .collect();
    events.push(StreamEvent::Usage {
        input_tokens: decoded.input_tokens,
        output_tokens: decoded.output_tokens,
        cached_tokens: decoded.cached_tokens,
        cache_write_tokens: decoded.cache_write_tokens,
        reasoning_tokens: decoded.reasoning_tokens,
    });
    events.push(StreamEvent::Stop(decoded.finish_reason));
    Ok(Box::pin(futures_util::stream::iter([Ok(events)])))
}

const STREAM_DECODE_PREFIX: &str = "upstream stream decode error: ";

pub(crate) fn retryable_decode_error(protocol: Protocol, message: &str) -> bool {
    let reason = message
        .strip_prefix(STREAM_DECODE_PREFIX)
        .unwrap_or(message);
    protocol != Protocol::Gemini || reason != crate::protocol::UNSUPPORTED_GEMINI_SIGNATURE
}

pub(crate) fn upstream_events(
    response: reqwest::Response,
    protocol: Protocol,
    idle: u64,
    upstream_bytes: crate::traffic::UpstreamCounter,
) -> StreamFeed {
    Box::pin(async_stream::try_stream! {
        let mut bytes = response.bytes_stream();
        let mut buffer = crate::stream_capture::FrameBuffer::default();
        let mut decoder = SseDecoder::new(protocol);
        loop {
            let next = tokio::time::timeout(std::time::Duration::from_secs(idle), bytes.next())
                .await.map_err(|_| "upstream stream idle timeout".to_string())?;
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|error| format!("upstream stream error: {error}"))?;
            upstream_bytes.record(chunk.len() as u64);
            let mut remaining = chunk.as_ref();
            while let Some(frame) = buffer.next(&mut remaining).map_err(str::to_owned)? {
                let events = decoder.decode(&frame).map_err(|error| format!("{STREAM_DECODE_PREFIX}{error}"))?;
                if !events.is_empty() { yield events; }
            }
        }
    })
}

pub(crate) async fn admit_stream(
    mut feed: StreamFeed,
    retry_empty: bool,
) -> Result<StreamFeed, String> {
    use crate::protocol::{ContentBlock, FinishReason};
    use StreamEvent::*;
    // A whitespace-only delta can be indentation. Keep the prefix until the
    // upstream produces output or a definitive terminal, under a bounded budget.
    const PREFIX_LIMIT: usize = 64 * 1024;
    let mut prefix = Vec::new();
    let mut prefix_bytes = 0usize;
    let mut usage = None;
    while let Some(batch) = feed.next().await {
        let batch = batch?;
        if batch.iter().any(|event| match event {
            Delta(text) | Content(ContentBlock::Text(text)) => !text.trim().is_empty(),
            Content(_) | ToolCallStart { .. } | ToolCallDelta { .. } => true,
            Stop(FinishReason::Length | FinishReason::ContentFilter) => true,
            Stop(FinishReason::Stop | FinishReason::ToolUse) => !retry_empty,
            _ => false,
        }) {
            // Chat can send usage in a separate frame after finish_reason.
            prefix.extend(usage);
            prefix.extend(batch);
            return Ok(Box::pin(
                futures_util::stream::iter([Ok(prefix)]).chain(feed),
            ));
        }
        for event in batch {
            match &event {
                Delta(text) | Content(ContentBlock::Text(text)) => {
                    prefix_bytes = prefix_bytes.saturating_add(text.len());
                    if prefix_bytes > PREFIX_LIMIT || prefix.len() >= 256 {
                        return Err("upstream stream exceeded the pre-output buffer limit".into());
                    }
                    prefix.push(event);
                }
                Usage { .. } => usage = Some(event),
                Stop(_) => {
                    return Err(
                        "upstream stream ended without text, reasoning or tool calls".into(),
                    );
                }
                _ => {}
            }
        }
    }
    Err("upstream stream ended without text, reasoning or tool calls".into())
}

fn stream_error(inbound: &crate::server::InboundProtocol, message: &str) -> String {
    if matches!(
        inbound,
        crate::server::InboundProtocol::Provider(Protocol::Anthropic)
    ) {
        format!(
            "event: error\ndata: {}\n\n",
            json!({"type":"error","error":{"type":"api_error","message":message}})
        )
    } else {
        format!(
            "data: {}\n\n",
            json!({"error":{"type":"server_error","message":message}})
        )
    }
}

pub(crate) fn stream_response(
    inbound: crate::server::InboundProtocol,
    mut feed: StreamFeed,
    start: StreamEvent,
    mut context: StreamContext,
) -> Response<Body> {
    let routing_stats = context.routing_stats.clone();
    let route_id = context.route_id;
    let provider_id = context.provider_id;
    let model = context.model.clone();
    let first_byte_ms = context.first_byte_ms;
    let response_guard = ResponseGuard::new(context.store.clone(), context.response_state.clone());
    let stream = async_stream::stream! {
        let mut response_guard = response_guard;
        if let Some((client_key, id)) = &context.response_state {
            let _ = context.store.response_status(*client_key, id.strip_prefix("resp_").unwrap_or(id), "in_progress").await;
        }
        let _inflight = context.inflight.take();
        // Dropped at stream end AND on client disconnect: the live snapshot
        // must never outlive the stream it describes.
        let _live_guard = crate::live::LiveGuard::new(context.live.clone(), context.request_id.clone());
        // Placeholders the request carried are restored before any protocol
        // encoder sees the text; a tail that could still start a placeholder
        // is held back until the next frame or the terminal frame.
        let mut restorer = crate::privacy::Restorer::new(&context.redactions);
        let is_responses = inbound == crate::server::InboundProtocol::OpenAIResponses;
        let response_budget = is_responses.then(crate::stream_capture::ResponseBudget::new);
        let mut responses = match inbound {
            crate::server::InboundProtocol::OpenAIResponses => match &start {
                StreamEvent::Start { id, model } => Some(crate::responses::StreamEncoder::with_budget(id.clone(), model.clone(), context.response_context.clone(), response_budget.as_ref().unwrap().clone())),
                _ => None,
            },
            _ => None,
        };
        let mut provider_encoder = SseEncoder::new(match inbound {
            crate::server::InboundProtocol::Provider(protocol) => protocol,
            _ => Protocol::Gemini,
        });
        let mut encode = |inbound: &crate::server::InboundProtocol, events: &[StreamEvent], responses: &mut Option<crate::responses::StreamEncoder>| {
            match (inbound, responses) {
                (crate::server::InboundProtocol::OpenAIResponses, Some(encoder)) => encoder.encode(events),
                (crate::server::InboundProtocol::Provider(_) | crate::server::InboundProtocol::Gemini { .. }, _) => provider_encoder.encode(events),
                _ => String::new(),
            }
        };
        let initial = encode(&inbound, std::slice::from_ref(&start), &mut responses);
        let mut recorded_events = Vec::new();
        let mut client_out: u64 = 0;
        let initial_retained = response_budget.as_ref().is_none_or(|budget| record_bounded_response_events(&mut recorded_events, &initial, budget));
        if initial_retained {
            context.traffic.record_business(crate::traffic::Direction::ToClient, initial.len() as u64);
            client_out += initial.len() as u64;
            yield Ok::<_, Infallible>(initial);
        }
        let mut capture = crate::stream_capture::ContentCapture::new(context.log_bodies);
        let mut terminal_reason = None;
        let mut stopped = false;
        let mut terminal = None;
        let mut usage = (0, 0, 0, 0, 0);
        // Keep the configured-price snapshot even for streams without a usage frame.
        context.guard.remember_stream_usage(0, 0, context.pricing.charge(0, 0, 0, 0));
        // Accumulated delta TEXT (Unicode code points), not tokens: OpenAI and
        // Responses upstreams report usage only in the final frame.
        let mut output_chars: u64 = 0;
        let mut live_dirty = false;
        let mut failed = !initial_retained;
        let mut failure_reason: Option<String> = (!initial_retained).then(|| crate::stream_capture::RETENTION_ERROR.into());
        while !failed {
            let Some(batch) = feed.next().await else { break };
                match batch {
                    Ok(decoded) => {
                        let mut events: Vec<_> = Vec::new();
                        for event in decoded {
                            if matches!(event, StreamEvent::Stop(_))
                                && let Some(restorer) = restorer.as_mut()
                            {
                                events.extend(restorer.finish());
                            }
                            match restorer.as_mut() {
                                Some(restorer) => events.extend(
                                    restorer
                                        .restore_event(event)
                                        .into_iter()
                                        .filter(|event| !matches!(event, StreamEvent::Start { .. })),
                                ),
                                None => {
                                    if !matches!(event, StreamEvent::Start { .. }) {
                                        events.push(event);
                                    }
                                }
                            }
                        }
                        let (stops, events): (Vec<_>, Vec<_>) = events.into_iter().partition(|event| matches!(event, StreamEvent::Stop(_)));
                        if let Some(stop) = stops.into_iter().next() {
                            terminal_reason = match stop { StreamEvent::Stop(reason) => Some(reason), _ => None };
                            terminal = Some(stop);
                        }
                        stopped |= terminal.is_some();
                        for event in &events {
                            match event {
                                StreamEvent::Usage { input_tokens, output_tokens, cached_tokens, cache_write_tokens, reasoning_tokens } => {
                                    usage = (*input_tokens, *output_tokens, *cached_tokens, *cache_write_tokens, *reasoning_tokens);
                                    // Save the admitted price and actual usage before yielding:
                                    // the client can disconnect even on this frame.
                                    let cost = context.pricing.charge(usage.0, usage.1, usage.2, usage.3);
                                    context.guard.remember_stream_usage(usage.0, usage.1, cost);
                                    live_dirty = true;
                                }
                                StreamEvent::Delta(text) | StreamEvent::Content(crate::protocol::ContentBlock::Text(text)) => { output_chars += text.chars().count() as u64; live_dirty = true; },
                                _ => {}
                            }
                        }
                        // One snapshot write per dirty frame batch; the store
                        // keeps only the latest, the console's 1 s poll reads it.
                        if live_dirty {
                            live_dirty = false;
                            context.live.update(crate::live::LiveRequest {
                                request_id: context.request_id.clone(),
                                input_tokens: usage.0,
                                output_tokens: usage.1,
                                cached_tokens: usage.2,
                                cache_write_tokens: usage.3,
                                reasoning_tokens: usage.4,
                                output_chars,
                            });
                        }
                        let encoded = encode(&inbound, &events, &mut responses);
                        if let Some(budget) = &response_budget
                            && (responses.as_ref().is_some_and(|encoder| encoder.retention_exceeded()) || !record_bounded_response_events(&mut recorded_events, &encoded, budget)) {
                            failed = true;
                            failure_reason = Some(crate::stream_capture::RETENTION_ERROR.into());
                            break;
                        }
                        for event in &events { capture.record(event); }
                        context.traffic.record_business(crate::traffic::Direction::ToClient, encoded.len() as u64);
                        client_out += encoded.len() as u64;
                        yield Ok(encoded);
                    },
                    Err(error) => { failed = true; failure_reason = Some(error); break; },
                }
        }
        let terminal_start = recorded_events.len();
        let mut terminal_output = String::new();
        if !failed {
            let stop = terminal.unwrap_or(StreamEvent::Stop(crate::protocol::FinishReason::Other));
            let encoded = encode(&inbound, &[stop], &mut responses);
            if let Some(budget) = &response_budget
                && !record_bounded_response_events(&mut recorded_events, &encoded, budget) {
                failed = true;
                failure_reason = Some(crate::stream_capture::RETENTION_ERROR.into());
            } else { terminal_output = encoded; }
        }
        if failed {
            let message = failure_reason.as_deref().unwrap_or("Upstream stream failed");
            terminal_output = match inbound {
                crate::server::InboundProtocol::OpenAIResponses => {
                    let encoded = responses.as_mut().map(|encoder| encoder.failure(message)).unwrap_or_default();
                    record_response_events(&mut recorded_events, &encoded);
                    encoded
                }
                _ => stream_error(&inbound, message),
            };
        }
        let mut status = if stopped && !failed && terminal_reason != Some(crate::protocol::FinishReason::Other) { "success" } else { "failed" };
        let attempt_error = if status == "failed" {
            Some(failure_reason.unwrap_or_else(|| if terminal_reason == Some(crate::protocol::FinishReason::Other) { "upstream stream reported failure".into() } else { "upstream stream ended without a stop frame".into() }))
        } else {
            None
        };
        // Sticky/latency telemetry only once the stream actually finished;
        // headers alone never marked this candidate successful.
        routing_stats.record(route_id, provider_id, &model, status == "success", first_byte_ms);
        routing_stats.record_conversation(
            context.conversation,
            provider_id,
            &model,
            status == "success",
        );
        let capture_truncation = capture.truncation();
        let response = capture.into_content().map(|content| {
            let mut response = crate::protocol::ChatResponse::from_content(context.request_id.clone(), context.model.clone(), content, if stopped && !failed { terminal_reason.unwrap_or(crate::protocol::FinishReason::Stop) } else { crate::protocol::FinishReason::Other }, usage.0, usage.1);
            response.cached_tokens = usage.2;
            response.cache_write_tokens = usage.3;
            response.reasoning_tokens = usage.4;
            response
        });
        // Attempt telemetry describes the upstream, not a local billing error.
        // Finish these independent writes before opening the Responses transaction.
        let _ = context.store.set_request_details(&context.request_id, context.request_first_byte_ms, usage.2, usage.3, usage.4).await;
        let attempt_latency = context.started.elapsed().as_millis() as i64;
        match context.attempt_id {
            Some(attempt_id) => { let _ = context.store.conclude_attempt(attempt_id, status, attempt_error.as_deref(), usage.0, usage.1, attempt_latency, context.upstream_sent, context.upstream_bytes.total()).await; },
            None => { let _ = context.store.record_attempt(crate::observability::NewAttempt { request_id: &context.request_id, provider_id: Some(context.provider_id), provider_key_id: Some(context.provider_key_id), model: &context.model, protocol: Some(context.protocol.as_str()), status, error: attempt_error.as_deref(), input_tokens: usage.0, output_tokens: usage.1, latency_ms: attempt_latency, bytes_to_upstream: context.upstream_sent, bytes_from_upstream: context.upstream_bytes.total() }).await; },
        }
        let mut terminal_error = None;
        let stored_response = context.response_state.as_ref().map(|(key, id)| {
            (*key, id.strip_prefix("resp_").unwrap_or(id))
        });
        let mut response_tx = None;
        if let Some((client_key, id)) = stored_response {
            let value = &recorded_events.last().expect("Responses emits a terminal event")["response"];
            let output = value["output"].as_array().expect("terminal response has output");
            let response_status = value["status"].as_str().unwrap_or("failed");
            match context.store.prepare_response(client_key, id, response_status, value, output, &recorded_events).await {
                Ok(Some(tx)) => response_tx = Some(tx),
                Ok(None) => {
                    status = "cancelled";
                    terminal_output.clear();
                }
                Err(cause) => {
                    status = "failed";
                    terminal_error = Some("Response finalization failed");
                    eprintln!("response finalization failed for {id}: {}", crate::db_settings::sanitize_error(&cause));
                }
            }
            // Preserve the existing Responses cancellation/finalization outcome
            // on the same attempt row, never inserting a second attempt.
            if response_tx.is_none() && let Some(attempt_id) = context.attempt_id {
                let _ = context.store.conclude_attempt(attempt_id, status, terminal_error, usage.0, usage.1, attempt_latency, context.upstream_sent, context.upstream_bytes.total()).await;
            }
        }
        // The terminal frame is yielded after settlement but is part of the
        // client-facing payload; count it into the persisted bytes now.
        context.guard.remember_client_bytes(context.client_in, client_out + terminal_output.len() as u64);
        if context.guard.complete_stream(status, response_tx).await.is_err() && status != "cancelled" {
            terminal_error = Some("request settlement unavailable");
        }
        if let Some(message) = terminal_error {
            if is_responses {
                let mut value = recorded_events.last().expect("Responses emits a terminal event")["response"].clone();
                value["status"] = "failed".into();
                value["completed_at"] = serde_json::Value::Null;
                value["error"] = json!({"code":"server_error","message":message});
                value["output"] = json!([]);
                recorded_events.truncate(terminal_start);
                let event = json!({"type":"response.failed","sequence_number":terminal_start,"response":value});
                terminal_output = format!("event: response.failed\ndata: {event}\n\n");
                recorded_events.push(event);
                if let Some((client_key, id)) = stored_response {
                    match context.store.update_response(client_key, id, "failed", &value, &[], &recorded_events).await {
                        Ok(saved) => {
                            response_guard.identity = None;
                            if !saved { terminal_output.clear(); }
                        }
                        Err(cause) => eprintln!("failed to save response failure for {id}: {}", crate::db_settings::sanitize_error(&cause)),
                    }
                }
            } else {
                terminal_output = stream_error(&inbound, message);
            }
        } else {
            response_guard.identity = None;
        }
        if context.log_bodies {
            let response = response.as_ref().expect("body logging enables capture");
            let logged_value = stored_response.and(recorded_events.last()).map(|event| event["response"].clone());
            let value = logged_value.unwrap_or_else(|| match context.inbound_protocol {
                Protocol::OpenAIResponses => crate::responses::encode_response(response),
                protocol => encode_response(protocol, response),
            });
            let mut body = capped_body(&value.to_string());
            if let Some(total) = capture_truncation
                && !body.contains("…[truncated,") { body.push_str(&format!("\n…[truncated, {total} bytes total]")); }
            let _ = context.store.save_response_body(&context.request_id, &body).await;
        }
        if !terminal_output.is_empty() {
            context.traffic.record_business(crate::traffic::Direction::ToClient, terminal_output.len() as u64);
            yield Ok(terminal_output);
        }
    };
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_exact_gemini_signature_rejections_stop_decode_retries() {
        let reason = crate::protocol::UNSUPPORTED_GEMINI_SIGNATURE;
        let stream = format!("{STREAM_DECODE_PREFIX}{reason}");
        for message in [reason, stream.as_str()] {
            assert!(!retryable_decode_error(Protocol::Gemini, message));
            assert!(retryable_decode_error(Protocol::OpenAI, message));
        }
        assert!(retryable_decode_error(
            Protocol::Gemini,
            "missing completion candidate"
        ));
        assert!(retryable_decode_error(
            Protocol::Gemini,
            &format!("{STREAM_DECODE_PREFIX}{stream}")
        ));
    }

    fn provider(endpoint: &str, protocol: crate::ProviderProtocol) -> Provider {
        Provider {
            id: 1,
            name: "test".into(),
            protocol,
            endpoint: endpoint.into(),
            models: vec![],
            key_count: 1,
            group_id: "official".into(),
            enabled: true,
            plugin_id: None,
            proxy_pool_id: None,
            rewrite: Default::default(),
        }
    }

    #[test]
    fn request_headers_replace_the_json_content_type_once() {
        let client = reqwest::Client::new();
        let request = || client.post("https://example.invalid").json(&json!({}));
        let default = apply_request_headers(request(), &[]).build().unwrap();
        assert_eq!(default.headers()[header::CONTENT_TYPE], "application/json");

        let custom = "application/json; charset=utf-8";
        let overridden =
            apply_request_headers(request(), &[("content-TYPE".into(), custom.into())])
                .build()
                .unwrap();
        let types = overridden.headers().get_all(header::CONTENT_TYPE);
        assert_eq!(types.iter().count(), 1);
        assert_eq!(overridden.headers()[header::CONTENT_TYPE], custom);
        assert!(
            apply_request_headers(request(), &[("X-Test".into(), "bad\nvalue".into())])
                .build()
                .is_err()
        );
    }

    #[test]
    fn raw_and_versioned_endpoints_reach_the_same_upstream_url() {
        for protocol in [
            crate::ProviderProtocol::OpenAI,
            crate::ProviderProtocol::OpenAIResponses,
            crate::ProviderProtocol::Anthropic,
        ] {
            let outbound = outbound_protocol(&provider("", protocol));
            for suffix in ["", "/", "/v1", "/v1/"] {
                assert_eq!(
                    upstream_url(
                        outbound,
                        &provider(&format!("https://api.example.com{suffix}"), protocol),
                        "m",
                        false
                    ),
                    upstream_url(
                        outbound,
                        &provider("https://api.example.com", protocol),
                        "m",
                        false
                    ),
                    "protocol {outbound:?} suffix {suffix:?}"
                );
            }
        }
        // Gemini endpoints conventionally end in /v1beta; bare hosts and /v1
        // must normalize to the same v1beta path.
        let gemini = crate::ProviderProtocol::Gemini;
        for suffix in ["", "/v1beta", "/v1beta/", "/v1"] {
            assert_eq!(
                upstream_url(
                    Protocol::Gemini,
                    &provider(&format!("https://api.example.com{suffix}"), gemini),
                    "m",
                    false
                ),
                "https://api.example.com/v1beta/models/m:generateContent"
            );
        }
    }

    #[test]
    fn api_base_strips_one_version_segment_and_keeps_other_paths() {
        assert_eq!(
            api_base("https://api.example.com/v1/", Protocol::OpenAI),
            "https://api.example.com"
        );
        assert_eq!(
            api_base("https://api.example.com/v1", Protocol::Anthropic),
            "https://api.example.com"
        );
        // A non-version path prefix (gateway deployments) is preserved.
        assert_eq!(
            api_base("https://gw.example.com/openai/v1", Protocol::OpenAI),
            "https://gw.example.com/openai"
        );
        assert_eq!(
            api_base("https://gw.example.com/proxy", Protocol::OpenAI),
            "https://gw.example.com/proxy"
        );
        // /v1beta is only a Gemini version segment.
        assert_eq!(
            api_base("https://api.example.com/v1beta", Protocol::OpenAI),
            "https://api.example.com/v1beta"
        );
        assert_eq!(
            api_base("https://api.example.com/v1beta/", Protocol::Gemini),
            "https://api.example.com"
        );
    }
}
