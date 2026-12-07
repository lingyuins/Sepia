use crate::{
    Provider, Store,
    protocol::{
        ChatRequest, ChatResponse, Protocol, SseDecoder, SseEncoder, StreamEvent, encode_request,
        encode_response,
    },
};
use axum::{
    body::Body,
    http::{Response, StatusCode, header},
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
        crate::ProviderProtocol::OpenAI => Protocol::OpenAI,
        crate::ProviderProtocol::Anthropic => Protocol::Anthropic,
        crate::ProviderProtocol::Gemini => Protocol::Gemini,
        crate::ProviderProtocol::OpenAIResponses => Protocol::OpenAIResponses,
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
/// A relay leg failure with its proxy attribution. `proxy_fault` is true ONLY
/// for connection-level transport errors (the proxy or upstream could not be
/// reached); a first-byte timeout or an encode error means the proxy already
/// forwarded the request, so it must never count against proxy health.
#[derive(Debug)]
pub struct RelayError {
    pub message: String,
    pub proxy_fault: bool,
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
) -> Result<reqwest::Response, RelayError> {
    let body = match &overrides.body {
        Some(value) => value.clone(),
        None => encode_request(protocol, request, model).map_err(RelayError::upstream)?,
    };
    let mut outgoing = client
        .post(upstream_url(protocol, provider, model, request.stream))
        .json(&body);
    for (name, value) in &overrides.headers {
        outgoing = outgoing.header(name.as_str(), value.as_str());
    }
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
        .map_err(|_| RelayError::upstream("upstream timed out"))?
    } else {
        outgoing
            .timeout(std::time::Duration::from_secs(timeouts.first_byte_seconds))
            .send()
            .await
    };
    sent.map_err(|error| RelayError::transport(&error))
}
/// Bodies are stored verbatim up to a hard cap so one huge multimodal payload
/// cannot bloat the log database; truncation is explicit, never silent.
pub fn capped_body(body: &str) -> String {
    const LIMIT: usize = 1024 * 1024;
    if body.len() <= LIMIT {
        return body.to_string();
    }
    let mut end = LIMIT;
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n…[truncated, {} bytes total]", &body[..end], body.len())
}
pub async fn json_response(
    inbound: crate::server::InboundProtocol,
    response: ChatResponse,
    context: Option<&crate::responses::ResponseContext>,
    response_state: Option<(i64, String)>,
    state: &crate::server::AppState,
) -> Response<Body> {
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
                if context.background {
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
                }
                match state
                    .store
                    .update_response(*client_key, id, status, &value, &output, &recorded)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        return crate::server::error(
                            StatusCode::CONFLICT,
                            "response was cancelled",
                        );
                    }
                    Err(_) => {
                        let _ = state.store.fail_active_response(*client_key, id).await;
                        return crate::server::error(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "response state unavailable",
                        );
                    }
                }
            }
            value
        }
    };
    if state.snapshots.get().log_bodies {
        let _ = state
            .store
            .save_response_body(&response.id, &capped_body(&value.to_string()))
            .await;
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(value.to_string()))
        .unwrap()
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
    pub route_id: i64,
    pub request_id: String,
    pub provider_id: i64,
    pub provider_key_id: i64,
    pub model: String,
    pub pricing: crate::quota::ModelPricing,
    pub guard: crate::lifecycle::RequestGuard,
    pub started: Instant,
    pub first_byte_ms: i64,
    /// Inflight slot held for the whole stream; dropped at stream end or on
    /// client disconnect (the stream is dropped mid-flight).
    pub inflight: Option<crate::strategy::InflightGuard>,
    /// Maximum gap between upstream SSE chunks before the stream is failed.
    pub stream_idle_seconds: u64,
    pub log_bodies: bool,
    pub inbound_protocol: Protocol,
    pub response_context: Option<crate::responses::ResponseContext>,
    pub response_state: Option<(i64, String)>,
}
fn sse_boundary(buffer: &[u8]) -> Option<(usize, usize)> {
    let lf = buffer
        .windows(2)
        .position(|window| window == b"\n\n")
        .map(|index| (index, 2));
    let crlf = buffer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| (index, 4));
    match (lf, crlf) {
        (Some(left), Some(right)) => Some(if left.0 <= right.0 { left } else { right }),
        (Some(boundary), None) | (None, Some(boundary)) => Some(boundary),
        (None, None) => None,
    }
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

struct ResponseGuard {
    store: Store,
    identity: Option<(i64, String)>,
}
impl Drop for ResponseGuard {
    fn drop(&mut self) {
        if let Some((client_key, id)) = self.identity.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let store = self.store.clone();
            runtime.spawn(async move {
                let id = id.strip_prefix("resp_").unwrap_or(&id);
                let _ = store.fail_active_response(client_key, id).await;
            });
        }
    }
}

pub fn stream_response(
    inbound: crate::server::InboundProtocol,
    outbound: Protocol,
    response: reqwest::Response,
    start: StreamEvent,
    mut context: StreamContext,
) -> Response<Body> {
    let routing_stats = context.routing_stats.clone();
    let route_id = context.route_id;
    let provider_id = context.provider_id;
    let model = context.model.clone();
    let first_byte_ms = context.first_byte_ms;
    let response_guard = ResponseGuard {
        store: context.store.clone(),
        identity: context.response_state.clone(),
    };
    let stream = async_stream::stream! {
        let _response_guard = response_guard;
        if let Some((client_key, id)) = &context.response_state {
            let _ = context.store.response_status(*client_key, id.strip_prefix("resp_").unwrap_or(id), "in_progress").await;
        }
        let _inflight = context.inflight.take();
        // Dropped at stream end AND on client disconnect: the live snapshot
        // must never outlive the stream it describes.
        let _live_guard = crate::live::LiveGuard::new(context.live.clone(), context.request_id.clone());
        let mut buffer = Vec::new();
        let mut responses = match inbound {
            crate::server::InboundProtocol::OpenAIResponses => match &start {
                StreamEvent::Start { id, model } => Some(crate::responses::StreamEncoder::with_context(id.clone(), model.clone(), context.response_context.clone())),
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
        if inbound == crate::server::InboundProtocol::OpenAIResponses {
            record_response_events(&mut recorded_events, &initial);
        }
        yield Ok::<_, Infallible>(initial);
        let mut recorded_content = Vec::new();
        let mut recorded_calls = std::collections::HashMap::new();
        let mut terminal_reason = None;
        let mut bytes = response.bytes_stream();
        let mut stopped = false;
        let mut terminal = None;
        let mut usage = (0, 0, 0, 0, 0);
        // Accumulated delta TEXT (Unicode code points), not tokens: OpenAI and
        // Responses upstreams report usage only in the final frame.
        let mut output_chars: u64 = 0;
        let mut live_dirty = false;
        let mut failed = false;
        let mut failure_reason: Option<String> = None;
        let mut decoder = SseDecoder::new(outbound);
        loop {
            let chunk = match tokio::time::timeout(std::time::Duration::from_secs(context.stream_idle_seconds), bytes.next()).await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => { failed = true; failure_reason = Some("upstream stream idle timeout".into()); break; },
            };
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(error) => { failed = true; failure_reason = Some(format!("upstream stream error: {error}")); break; },
            };
            buffer.extend_from_slice(&chunk);
            let mut start = 0;
            while let Some((index, separator_length)) = sse_boundary(&buffer[start..]) {
                let end = start + index;
                let frame = String::from_utf8_lossy(&buffer[start..end]).replace("\r\n", "\n");
                start = end + separator_length;
                match decoder.decode(&frame) {
                    Ok(decoded) => {
                        let events: Vec<_> = decoded.into_iter().filter(|event| !matches!(event, StreamEvent::Start { .. })).collect();
                        let (stops, events): (Vec<_>, Vec<_>) = events.into_iter().partition(|event| matches!(event, StreamEvent::Stop(_)));
                        if let Some(stop) = stops.into_iter().next() {
                            terminal_reason = match stop { StreamEvent::Stop(reason) => Some(reason), _ => None };
                            terminal = Some(stop);
                        }
                        stopped |= terminal.is_some();
                        for event in &events { if let StreamEvent::Usage { input_tokens, output_tokens, cached_tokens, cache_write_tokens, reasoning_tokens } = event { usage = (*input_tokens, *output_tokens, *cached_tokens, *cache_write_tokens, *reasoning_tokens); live_dirty = true; } }
                        for event in &events {
                            match event {
                                StreamEvent::Delta(text) => { output_chars += text.chars().count() as u64; live_dirty = true; recorded_content.push(crate::protocol::ContentBlock::Text(text.clone())); },
                                StreamEvent::Content(block) => { if let crate::protocol::ContentBlock::Text(text) = &block { output_chars += text.chars().count() as u64; live_dirty = true; } recorded_content.push(block.clone()); },
                                StreamEvent::ToolCallStart { index, id, name } => {
                                    recorded_calls.insert(*index, recorded_content.len());
                                    recorded_content.push(crate::protocol::ContentBlock::ToolCall { id:id.clone(), name:name.clone(), arguments:String::new() });
                                },
                                StreamEvent::ToolCallDelta { index, arguments } => {
                                    if let Some(crate::protocol::ContentBlock::ToolCall { arguments: existing, .. }) = recorded_calls.get(index).and_then(|position| recorded_content.get_mut(*position)) { existing.push_str(arguments); }
                                },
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
                        if inbound == crate::server::InboundProtocol::OpenAIResponses {
                            record_response_events(&mut recorded_events, &encoded);
                        }
                        yield Ok(encoded);
                    },
                    Err(error) => { failed = true; failure_reason = Some(format!("upstream stream decode error: {error}")); break; },
                }
            }
            buffer.drain(..start);
            if failed { break; }
        }
        let mut terminal_output = String::new();
        if failed {
            match inbound {
                crate::server::InboundProtocol::Provider(Protocol::Anthropic) => terminal_output = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\"message\":\"Upstream stream failed\"}}\n\n".into(),
                crate::server::InboundProtocol::OpenAIResponses => {
                    let encoded = encode(&inbound, &[StreamEvent::Stop(crate::protocol::FinishReason::Other)], &mut responses);
                    record_response_events(&mut recorded_events, &encoded);
                    terminal_output = encoded;
                }
                crate::server::InboundProtocol::Provider(_) | crate::server::InboundProtocol::Gemini { .. } => {}
            }
        } else if let Some(stop) = terminal {
            let encoded = encode(&inbound, &[stop], &mut responses);
            if inbound == crate::server::InboundProtocol::OpenAIResponses {
                record_response_events(&mut recorded_events, &encoded);
            }
            terminal_output = encoded;
        } else if !stopped {
            let encoded = encode(&inbound, &[StreamEvent::Stop(crate::protocol::FinishReason::Other)], &mut responses);
            if inbound == crate::server::InboundProtocol::OpenAIResponses {
                record_response_events(&mut recorded_events, &encoded);
            }
            terminal_output = encoded;
        }
        let mut status = if stopped && !failed && terminal_reason != Some(crate::protocol::FinishReason::Other) { "success" } else { "failed" };
        let mut attempt_error = if status == "failed" {
            Some(failure_reason.unwrap_or_else(|| if terminal_reason == Some(crate::protocol::FinishReason::Other) { "upstream stream reported failure".into() } else { "upstream stream ended without a stop frame".into() }))
        } else {
            None
        };
        // Sticky/latency telemetry only once the stream actually finished;
        // headers alone never marked this candidate successful.
        routing_stats.record(route_id, provider_id, &model, status == "success", first_byte_ms);
        let mut response = crate::protocol::ChatResponse::from_content(context.request_id.clone(), context.model.clone(), recorded_content, if stopped && !failed { terminal_reason.unwrap_or(crate::protocol::FinishReason::Stop) } else { crate::protocol::FinishReason::Other }, usage.0, usage.1);
        response.cached_tokens = usage.2;
        response.cache_write_tokens = usage.3;
        response.reasoning_tokens = usage.4;
        let mut logged_value = None;
        if let (Some((client_key, id)), Some(response_context)) = (&context.response_state, &context.response_context)
            && (response_context.store || response_context.background)
        {
            let id = id.strip_prefix("resp_").unwrap_or(id);
            // Persist the very snapshot sent to the client, including the
            // encoder's item identities and explicit failure/truncation state.
            let mut value = recorded_events.last().expect("Responses emits a terminal event")["response"].clone();
            let output = value["output"].as_array().expect("terminal response has output");
            match context.store.update_response(*client_key, id, value.get("status").and_then(serde_json::Value::as_str).unwrap_or("failed"), &value, output, &recorded_events).await {
                Ok(true) => {}
                Ok(false) => {
                    status = "cancelled";
                    terminal_output.clear();
                }
                Err(_) => {
                    status = "failed";
                    attempt_error = Some("response finalization failed".into());
                    value["status"] = "failed".into();
                    value["error"] = json!({"code":"server_error","message":"Response finalization failed"});
                    value["output"] = json!([]);
                    let mut terminal_events = Vec::new();
                    record_response_events(&mut terminal_events, &terminal_output);
                    let sequence = terminal_events.first().and_then(|event| event["sequence_number"].as_u64()).unwrap_or(recorded_events.len() as u64);
                    recorded_events.retain(|event| event["sequence_number"].as_u64().is_some_and(|number| number < sequence));
                    let event = json!({"type":"response.failed","sequence_number":sequence,"response":value});
                    terminal_output = format!("event: response.failed\ndata: {event}\n\n");
                    recorded_events.push(event);
                    let _ = context.store.update_response(*client_key, id, "failed", &value, &[], &recorded_events).await;
                }
            }
            logged_value = Some(value);
        }
        let _ = context.store.set_request_details(&context.request_id, context.first_byte_ms, usage.2, usage.3, usage.4).await;
        if context.log_bodies {
            let value = logged_value.unwrap_or_else(|| match context.inbound_protocol {
                Protocol::OpenAIResponses => crate::responses::encode_response(&response),
                protocol => encode_response(protocol, &response),
            });
            let _ = context.store.save_response_body(&context.request_id, &capped_body(&value.to_string())).await;
        }
        let attempt_latency = context.started.elapsed().as_millis() as i64;
        match context.attempt_id {
            Some(attempt_id) => { let _ = context.store.conclude_attempt(attempt_id, status, attempt_error.as_deref(), usage.0, usage.1, attempt_latency).await; },
            None => { let _ = context.store.record_attempt(crate::observability::NewAttempt { request_id: &context.request_id, provider_id: Some(context.provider_id), provider_key_id: Some(context.provider_key_id), model: &context.model, status, error: attempt_error.as_deref(), input_tokens: usage.0, output_tokens: usage.1, latency_ms: attempt_latency }).await; },
        }
        // Shared-model input is normalized to include cached + cache-write for
        // every upstream protocol (the Anthropic decoder adds the parts in).
        let cost = context.pricing.cost(usage.0, usage.1, usage.2, usage.3, true);
        let _ = context.guard.complete(status, usage.0, usage.1, cost).await;
        if !terminal_output.is_empty() { yield Ok(terminal_output); }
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
