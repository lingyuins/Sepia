//! Provider realtime session forwarding.
//!
//! The realtime surface deliberately has its own lifecycle. HTTP relay requests
//! can retry before a response starts, while a realtime session becomes an
//! external side effect as soon as the first media or protocol frame is sent.

use axum::{
    extract::{ConnectInfo, Query, State, WebSocketUpgrade},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::Value;
use std::{net::SocketAddr, sync::Arc, time::Instant};
use tokio::sync::Mutex;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, protocol::Message},
};

use crate::{
    ProviderProtocol,
    server::{
        AppState, ProtocolCredential, error, extract_credential, model_allowed, route_for_model,
    },
};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct RealtimeQuery {
    pub model: Option<String>,
    pub provider_id: Option<i64>,
    pub upstream_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionState {
    Handshaking,
    Open,
    Closed,
}

#[derive(Debug)]
struct SessionSummary {
    session_id: String,
    request_id: String,
    protocol: String,
    model: String,
    provider_id: i64,
    started: Instant,
    state: SessionState,
    client_to_upstream_frames: u64,
    upstream_to_client_frames: u64,
    client_to_upstream_bytes: u64,
    upstream_to_client_bytes: u64,
    sent_side_effect: bool,
    close_reason: &'static str,
}

impl SessionSummary {
    fn new(
        session_id: String,
        request_id: String,
        protocol: String,
        model: String,
        provider_id: i64,
    ) -> Self {
        Self {
            session_id,
            request_id,
            protocol,
            model,
            provider_id,
            started: Instant::now(),
            state: SessionState::Handshaking,
            client_to_upstream_frames: 0,
            upstream_to_client_frames: 0,
            client_to_upstream_bytes: 0,
            upstream_to_client_bytes: 0,
            sent_side_effect: false,
            close_reason: "closed",
        }
    }

    fn note_client_frame(&mut self, bytes: usize) -> u64 {
        self.client_to_upstream_frames += 1;
        self.client_to_upstream_bytes = self.client_to_upstream_bytes.saturating_add(bytes as u64);
        self.sent_side_effect = true;
        self.client_to_upstream_frames + self.upstream_to_client_frames
    }

    fn note_upstream_frame(&mut self, bytes: usize) -> u64 {
        self.upstream_to_client_frames += 1;
        self.upstream_to_client_bytes = self.upstream_to_client_bytes.saturating_add(bytes as u64);
        self.client_to_upstream_frames + self.upstream_to_client_frames
    }

    fn finish(&mut self, reason: &'static str) {
        self.state = SessionState::Closed;
        self.close_reason = reason;
    }
}

pub async fn realtime_upgrade(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<RealtimeQuery>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    ws: WebSocketUpgrade,
) -> Response {
    let peer = crate::client_ip::client_ip(&headers, peer.ip(), state.trusted_proxy);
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
    if !crate::Store::ip_allowed(&policy, peer) {
        return error(StatusCode::FORBIDDEN, "client IP is not allowed");
    }
    let model = query
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .unwrap_or_else(|| "realtime".to_string());
    let snapshot = state.snapshots.get();
    if !model_allowed(&client, &snapshot.routes, &model) {
        return error(StatusCode::FORBIDDEN, "model is not allowed by this key");
    }
    let route = match route_for_model(&snapshot.routes, &model) {
        Some(route) => route,
        None => return error(StatusCode::NOT_FOUND, "no route for model"),
    };
    let (provider_id, upstream_model) = query
        .provider_id
        .and_then(|id| {
            route
                .candidates
                .iter()
                .find(|candidate| candidate.0 == id)
                .cloned()
        })
        .or_else(|| route.candidates.first().cloned())
        .unwrap_or_default();
    let Some(provider) = snapshot
        .providers
        .iter()
        .find(|provider| provider.id == provider_id && provider.enabled)
    else {
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no enabled realtime provider",
        );
    };
    if !provider.protocol.is_openai() && provider.protocol != ProviderProtocol::Gemini {
        return error(
            StatusCode::BAD_REQUEST,
            "provider protocol does not support realtime forwarding",
        );
    }
    let upstream_model = if upstream_model.is_empty() {
        model.clone()
    } else {
        upstream_model
    };
    let upstream_path = query
        .upstream_path
        .unwrap_or_else(|| "/v1/realtime".to_string());
    let upstream_url = match realtime_url(&provider.endpoint, &upstream_path, &upstream_model) {
        Ok(url) => url,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let key = match state.store.upstream_key(provider.id, &state.keys).await {
        Ok(key) => key,
        Err(_) => {
            return error(
                StatusCode::SERVICE_UNAVAILABLE,
                "provider has no enabled key",
            );
        }
    };
    let request_id = match state
        .store
        .begin_request(client.id, ProviderProtocol::OpenAI, &model)
        .await
    {
        Ok(id) => id,
        Err(_) => {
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
    state.announce_request();
    let _ = state
        .store
        .set_request_client_ip(&request_id, &peer.to_string())
        .await;
    let _ = state
        .store
        .set_request_route(&request_id, &route.slug)
        .await;
    if let Err(message) = guard.reserve(client.id, 1, 1).await {
        guard.reject("quota").await;
        return error(StatusCode::TOO_MANY_REQUESTS, message);
    }
    let session_id = uuid::Uuid::new_v4().to_string();
    if state
        .store
        .begin_realtime_session(
            &session_id,
            &request_id,
            "websocket",
            "generic",
            &model,
            provider.id,
        )
        .await
        .is_err()
    {
        guard.reject("observability").await;
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "realtime observability unavailable",
        );
    }
    let summary = SessionSummary::new(session_id, request_id, "generic".into(), model, provider.id);
    let summary = Arc::new(Mutex::new(summary));
    let path = upstream_path;
    ws.max_message_size(MAX_FRAME_BYTES)
        .max_frame_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| {
            run_session(state, socket, upstream_url, key, path, summary, guard)
        })
        .into_response()
}

fn realtime_url(endpoint: &str, path: &str, model: &str) -> Result<String, String> {
    let endpoint = endpoint.trim_end_matches('/');
    let path = path.trim();
    if !matches!(
        path,
        "/v1/realtime" | "/api-ws/v1/inference" | "/api-ws/v1/realtime"
    ) {
        return Err("unsupported realtime upstream path".into());
    }
    if !path.starts_with('/') || path.contains("..") || path.contains('\n') || path.contains('\r') {
        return Err("invalid realtime upstream path".into());
    }
    let mut url = url::Url::parse(endpoint).map_err(|_| "invalid provider endpoint".to_string())?;
    if !matches!(url.scheme(), "http" | "https" | "ws" | "wss") {
        return Err("provider endpoint must use HTTP(S) or WS(S)".into());
    }
    let current_scheme = url.scheme().to_owned();
    let scheme = if current_scheme == "https" {
        "wss"
    } else if current_scheme == "http" {
        "ws"
    } else {
        current_scheme.as_str()
    };
    url.set_scheme(scheme)
        .map_err(|_| "invalid realtime endpoint scheme".to_string())?;
    let base_path = url
        .path()
        .trim_end_matches('/')
        .strip_suffix("/v1")
        .or_else(|| url.path().trim_end_matches('/').strip_suffix("/v1beta"))
        .unwrap_or_else(|| url.path().trim_end_matches('/'));
    url.set_path(&format!("{base_path}{path}"));
    url.set_query(None);
    url.query_pairs_mut().append_pair("model", model);
    Ok(url.to_string())
}

async fn run_session(
    state: AppState,
    client_socket: axum::extract::ws::WebSocket,
    upstream_url: String,
    key: String,
    _path: String,
    summary: Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
) {
    let mut request = match upstream_url.as_str().into_client_request() {
        Ok(request) => request,
        Err(_) => {
            finish_session(&state.store, &summary, guard, "invalid_upstream_url").await;
            return;
        }
    };
    let Ok(value) = format!("Bearer {key}").parse() else {
        finish_session(&state.store, &summary, guard, "invalid_upstream_key").await;
        return;
    };
    request.headers_mut().insert("authorization", value);
    let upstream = match connect_async(request).await {
        Ok((socket, _)) => socket,
        Err(_) => {
            finish_session(&state.store, &summary, guard, "upstream_handshake_failed").await;
            return;
        }
    };
    {
        let mut summary = summary.lock().await;
        summary.state = SessionState::Open;
    }
    let session_id = summary.lock().await.session_id.clone();
    let _ = state.store.open_realtime_session(&session_id).await;
    let (mut client_sink, mut client_stream) = client_socket.split();
    let (mut upstream_sink, mut upstream_stream) = upstream.split();
    let shared = summary.clone();
    let client_to_upstream = async {
        while let Some(message) = client_stream.next().await {
            let message = match message {
                Ok(message) => message,
                Err(_) => break,
            };
            let converted = match message {
                axum::extract::ws::Message::Text(text) => Message::Text(text.to_string().into()),
                axum::extract::ws::Message::Binary(bytes) => Message::Binary(bytes.to_vec().into()),
                axum::extract::ws::Message::Ping(bytes) => Message::Ping(bytes.to_vec().into()),
                axum::extract::ws::Message::Pong(bytes) => Message::Pong(bytes.to_vec().into()),
                axum::extract::ws::Message::Close(_) => break,
            };
            let bytes = converted.len();
            let (frame_type, event_type, preview) = frame_metadata(&converted);
            if upstream_sink.send(converted).await.is_err() {
                break;
            }
            let (sequence, session_id) = {
                let mut summary = shared.lock().await;
                (summary.note_client_frame(bytes), summary.session_id.clone())
            };
            let _ = state
                .store
                .record_realtime_event(crate::observability::RealtimeEvent {
                    session_id: &session_id,
                    sequence,
                    direction: "client_to_upstream",
                    frame_type,
                    event_type: event_type.as_deref(),
                    byte_count: bytes as u64,
                    payload_preview: preview.as_deref(),
                })
                .await;
        }
    };
    let shared = summary.clone();
    let upstream_to_client = async {
        while let Some(message) = upstream_stream.next().await {
            let message = match message {
                Ok(message) => message,
                Err(_) => break,
            };
            let bytes = message.len();
            let (frame_type, event_type, preview) = frame_metadata(&message);
            let converted = match message {
                Message::Text(text) => axum::extract::ws::Message::Text(text.to_string().into()),
                Message::Binary(bytes) => axum::extract::ws::Message::Binary(bytes.to_vec().into()),
                Message::Ping(bytes) => axum::extract::ws::Message::Ping(bytes.to_vec().into()),
                Message::Pong(bytes) => axum::extract::ws::Message::Pong(bytes.to_vec().into()),
                Message::Close(_) => break,
                Message::Frame(_) => continue,
            };
            if client_sink.send(converted).await.is_err() {
                break;
            }
            let (sequence, session_id) = {
                let mut summary = shared.lock().await;
                (
                    summary.note_upstream_frame(bytes),
                    summary.session_id.clone(),
                )
            };
            let _ = state
                .store
                .record_realtime_event(crate::observability::RealtimeEvent {
                    session_id: &session_id,
                    sequence,
                    direction: "upstream_to_client",
                    frame_type,
                    event_type: event_type.as_deref(),
                    byte_count: bytes as u64,
                    payload_preview: preview.as_deref(),
                })
                .await;
        }
    };
    tokio::select! {
        _ = client_to_upstream => {},
        _ = upstream_to_client => {},
    }
    finish_session(&state.store, &summary, guard, "closed").await;
}

async fn finish_session(
    store: &crate::Store,
    summary: &Arc<Mutex<SessionSummary>>,
    guard: crate::lifecycle::RequestGuard,
    reason: &'static str,
) {
    let mut summary = summary.lock().await;
    summary.finish(reason);
    let status = if reason == "closed" {
        "success"
    } else {
        "failed"
    };
    eprintln!(
        "realtime session {} protocol={} model={} provider={} status={} reason={} duration_ms={} c2u_frames={} u2c_frames={} c2u_bytes={} u2c_bytes={} side_effect={}",
        summary.request_id,
        summary.protocol,
        summary.model,
        summary.provider_id,
        status,
        summary.close_reason,
        summary.started.elapsed().as_millis(),
        summary.client_to_upstream_frames,
        summary.upstream_to_client_frames,
        summary.client_to_upstream_bytes,
        summary.upstream_to_client_bytes,
        summary.sent_side_effect,
    );
    let _ = store
        .finish_realtime_session(
            &summary.session_id,
            status,
            summary.close_reason,
            crate::observability::RealtimeCounters {
                client_to_upstream_frames: summary.client_to_upstream_frames,
                upstream_to_client_frames: summary.upstream_to_client_frames,
                client_to_upstream_bytes: summary.client_to_upstream_bytes,
                upstream_to_client_bytes: summary.upstream_to_client_bytes,
            },
        )
        .await;
    let _ = guard.complete(status, 0, 0, Some(0)).await;
}

fn frame_metadata(message: &Message) -> (&'static str, Option<String>, Option<String>) {
    match message {
        Message::Text(text) => {
            let value = text.to_string();
            let event_type = serde_json::from_str::<Value>(&value)
                .ok()
                .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned));
            let preview = value.chars().take(512).collect();
            ("text", event_type, Some(preview))
        }
        Message::Binary(_) => ("binary", None, None),
        Message::Ping(_) => ("ping", None, None),
        Message::Pong(_) => ("pong", None, None),
        Message::Close(_) => ("close", None, None),
        Message::Frame(_) => ("frame", None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::realtime_url;

    #[test]
    fn realtime_url_converts_http_endpoint_to_ws_and_adds_model() {
        let url = realtime_url(
            "https://example.test/v1",
            "/api-ws/v1/inference",
            "qwen-audio",
        )
        .unwrap();
        assert_eq!(
            url,
            "wss://example.test/api-ws/v1/inference?model=qwen-audio"
        );
    }

    #[test]
    fn realtime_url_rejects_path_escape() {
        assert!(realtime_url("https://example.test", "/../secret", "m").is_err());
    }
}
