//! Plugin-scoped reverse connections. Guests choose a session, while the host
//! owns credentials, sockets and request bodies for their entire lifetime.

use crate::{KeyStore, Store, protocol::Protocol, server::AppState};
use axum::{
    body::Bytes,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::{
    sync::{Mutex, Notify, OwnedSemaphorePermit, Semaphore, mpsc, watch},
    time::timeout,
};

const PROTOCOL: &str = "sepia-session-v1";
const CHUNK: usize = 32 * 1024;
const MAX_BODY: usize = 16 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST: u8 = 2;
const DATA: u8 = 3;
const END: u8 = 4;
const RESPONSE: u8 = 5;
const RESPONSE_DATA: u8 = 6;
const COMPLETE: u8 = 7;
const ERROR: u8 = 8;
const CANCEL: u8 = 9;

fn frame(kind: u8, id: u64, data: &[u8]) -> Bytes {
    let mut buffer = Vec::with_capacity(data.len() + 9);
    buffer.push(kind);
    buffer.extend_from_slice(&id.to_be_bytes());
    buffer.extend_from_slice(data);
    buffer.into()
}

fn decode(bytes: Bytes) -> Result<(u8, u64, Bytes), ()> {
    if !(9..=CHUNK + 9).contains(&bytes.len()) {
        return Err(());
    }
    Ok((
        bytes[0],
        u64::from_be_bytes(bytes[1..9].try_into().unwrap()),
        bytes.slice(9..),
    ))
}

#[derive(Deserialize)]
struct Hello {
    version: u8,
    max_concurrency: usize,
    max_request_bytes: usize,
}

#[derive(Deserialize)]
struct ResponseHead {
    status: u16,
    #[serde(default)]
    header: HashMap<String, Vec<String>>,
}

#[derive(Debug)]
enum Part {
    Head(u16, HeaderMap),
    Data(Bytes),
    End,
    Error(&'static str),
}

fn head(data: &[u8]) -> Result<Part, ()> {
    let value: ResponseHead = serde_json::from_slice(data).map_err(|_| ())?;
    if !matches!(value.status, 200..=299 | 400..=599) {
        return Err(());
    }
    let mut headers = HeaderMap::new();
    for key in [
        "content-type",
        "cache-control",
        "retry-after",
        "request-id",
        "x-request-id",
    ] {
        if let Some(values) = value.header.get(key) {
            for v in values {
                headers.append(key, v.parse().map_err(|_| ())?);
            }
        }
    }
    Ok(Part::Head(value.status, headers))
}

struct Job {
    meta: Vec<u8>,
    body: Vec<u8>,
    tx: mpsc::Sender<Part>,
    _slot: OwnedSemaphorePermit,
}

struct Replies {
    rx: mpsc::Receiver<Part>,
    cancelled: Arc<Notify>,
}
impl Drop for Replies {
    fn drop(&mut self) {
        self.rx.close();
        self.cancelled.notify_one();
    }
}
impl Replies {
    async fn next(&mut self) -> Result<Part, &'static str> {
        match self.rx.recv().await {
            None => Err("session disconnected"),
            Some(Part::Error(reason)) => Err(reason),
            Some(part) => Ok(part),
        }
    }
}

struct Peer {
    jobs: mpsc::Sender<Job>,
    slots: Arc<Semaphore>,
    cancelled: Arc<Notify>,
    stop: watch::Sender<bool>,
    connected_at: String,
    latency: AtomicU64,
    max: usize,
    limit: usize,
}
impl Peer {
    fn new(max: usize, limit: usize) -> (Arc<Self>, mpsc::Receiver<Job>) {
        let (jobs, rx) = mpsc::channel(max);
        (
            Arc::new(Self {
                jobs,
                slots: Arc::new(Semaphore::new(max)),
                cancelled: Arc::default(),
                stop: watch::channel(false).0,
                connected_at: chrono::Utc::now().to_rfc3339(),
                latency: AtomicU64::new(u64::MAX),
                max,
                limit,
            }),
            rx,
        )
    }

    async fn fetch(
        &self,
        meta: Value,
        body: Vec<u8>,
        budget: Duration,
        stream: bool,
    ) -> Result<reqwest::Response, String> {
        if body.len() > self.limit {
            return Err("session request too large".into());
        }
        let meta = serde_json::to_vec(&meta).map_err(|e| e.to_string())?;
        if meta.len() > 16 * 1024 {
            return Err("session metadata too large".into());
        }
        let slot = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| "session busy")?;
        let (tx, rx) = mpsc::channel(32);
        let mut replies = Replies {
            rx,
            cancelled: self.cancelled.clone(),
        };
        self.jobs
            .try_send(Job {
                meta,
                body,
                tx,
                _slot: slot,
            })
            .map_err(|_| "session unavailable")?;
        let deadline = tokio::time::Instant::now() + budget;
        let Part::Head(status, headers) = timeout(budget, replies.next())
            .await
            .map_err(|_| "session header timeout")??
        else {
            return Err("session missing response headers".into());
        };
        let chunks = async_stream::stream! {
            loop {
                let part = if stream && status < 300 {
                    replies.next().await
                } else {
                    tokio::time::timeout_at(deadline, replies.next()).await.unwrap_or(Err("session response timeout"))
                };
                match part {
                    Ok(Part::End) => break,
                    Ok(Part::Data(data)) => yield Ok(data),
                    Err(e) => { yield Err(std::io::Error::other(e)); break; }
                    _ => { yield Err(std::io::Error::other("invalid session response")); break; }
                }
            }
        };
        let mut response = http::Response::new(reqwest::Body::wrap_stream(chunks));
        *response.status_mut() = StatusCode::from_u16(status).map_err(|e| e.to_string())?;
        *response.headers_mut() = headers;
        Ok(response.into())
    }
}

async fn send(socket: &mut WebSocket, message: Message) -> Result<(), ()> {
    timeout(IO_TIMEOUT, socket.send(message))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}

struct Pending {
    tx: mpsc::Sender<Part>,
    started: bool,
    _slot: OwnedSemaphorePermit,
}

// Assign ids in actual send order. Interleave upload chunks with reads and
// cancellation so a large prompt can't starve an unrelated streaming reply.
async fn serve(
    socket: &mut WebSocket,
    peer: &Peer,
    mut jobs: mpsc::Receiver<Job>,
) -> Result<(), ()> {
    let mut active = HashMap::<u64, Pending>::new();
    let mut last = 0u64;
    let mut upload: Option<(Vec<u8>, usize)> = None;
    let mut heartbeat = tokio::time::interval(Duration::from_secs(20));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ping: Option<(Bytes, Instant)> = None;
    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if ping.is_some() { return Err(()); }
                let nonce = Bytes::copy_from_slice(&rand::random::<[u8; 8]>());
                send(socket, Message::Ping(nonce.clone())).await?;
                ping = Some((nonce, Instant::now()));
            }
            _ = peer.cancelled.notified() => {
                let dropped: Vec<_> = active.iter().filter_map(|(&id, pending)| pending.tx.is_closed().then_some(id)).collect();
                for id in dropped {
                    active.remove(&id);
                    if id == last { upload = None; }
                    send(socket, Message::Binary(frame(CANCEL, id, &[]))).await?;
                }
            }
            Some(job) = jobs.recv(), if upload.is_none() => {
                if job.tx.is_closed() { continue; }
                last = last.checked_add(1).ok_or(())?;
                send(socket, Message::Binary(frame(REQUEST, last, &job.meta))).await?;
                active.insert(last, Pending { tx: job.tx, started: false, _slot: job._slot });
                upload = Some((job.body, 0));
            }
            _ = std::future::ready(()), if upload.is_some() => {
                let (body, offset) = upload.as_mut().unwrap();
                if *offset == body.len() {
                    upload = None;
                    send(socket, Message::Binary(frame(END, last, &[]))).await?;
                } else {
                    let end = (*offset + CHUNK).min(body.len());
                    send(socket, Message::Binary(frame(DATA, last, &body[*offset..end]))).await?;
                    *offset = end;
                }
            }
            message = socket.recv() => match message {
                Some(Ok(Message::Ping(_))) => (),
                Some(Ok(Message::Pong(nonce))) => {
                    if let Some((expected, start)) = &ping && expected == &nonce {
                        peer.latency.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
                        ping = None;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    let (kind, id, data) = decode(bytes)?;
                    if id == 0 || id > last { return Err(()); }
                    let Some(pending) = active.get_mut(&id) else { continue; }; // late, cancelled
                    let part = match kind {
                        RESPONSE if !pending.started && (id != last || upload.is_none()) => {
                            pending.started = true;
                            head(&data)?
                        }
                        RESPONSE_DATA if pending.started && !data.is_empty() => Part::Data(data),
                        COMPLETE if pending.started && data.is_empty() => Part::End,
                        ERROR => Part::Error(match data.as_ref() {
                            b"deadline" => "session upstream timeout",
                            b"local_authentication" => "local gateway authentication failed",
                            b"invalid_models" => "invalid local model list",
                            _ => "local gateway request failed",
                        }),
                        _ => return Err(()),
                    };
                    let done = matches!(part, Part::End | Part::Error(_));
                    // A stalled consumer may lose its own stream, never the whole socket.
                    let stalled = !matches!(timeout(Duration::from_secs(1), pending.tx.send(part)).await, Ok(Ok(())));
                    if done || stalled {
                        active.remove(&id);
                        if id == last { upload = None; }
                        if stalled && !done { send(socket, Message::Binary(frame(CANCEL, id, &[]))).await?; }
                    }
                }
                _ => return Err(()),
            }
        }
    }
}

/// One hub per enabled installation. No connection or authentication state is
/// shared by different plugins, gateway instances or replacement packages.
pub(crate) struct Hub {
    pub sha256: String,
    pub rpc: Mutex<()>,
    peers: Mutex<HashMap<String, Arc<Peer>>>,
    credentials: Mutex<()>,
    handshakes: Arc<Semaphore>,
}
impl Hub {
    pub fn new(sha256: String) -> Self {
        Self {
            sha256,
            rpc: Mutex::new(()),
            peers: Mutex::default(),
            credentials: Mutex::new(()),
            handshakes: Arc::new(Semaphore::new(32)),
        }
    }
    pub async fn close(&self) {
        for (_, peer) in self.peers.lock().await.drain() {
            peer.stop.send_replace(true);
        }
    }
    pub async fn capability(
        &self,
        store: &Store,
        keys: &KeyStore,
        plugin: &str,
        op: &str,
        payload: Value,
        write: bool,
    ) -> Result<Value, String> {
        if op == "session.list" {
            let peers = self.peers.lock().await;
            let sessions: Vec<_> = peers.iter().map(|(id,p)| {
                let latency = p.latency.load(Ordering::Relaxed);
                json!({"id":id,"connected_at":p.connected_at,"latency_ms":(latency != u64::MAX).then_some(latency),
                    "max_concurrency":p.max,"in_flight":p.max-p.slots.available_permits()})
            }).collect();
            return Ok(json!({"sessions":sessions}));
        }
        if !write {
            return Err("session credentials require writable admin RPC".into());
        }
        let id = payload["id"]
            .as_str()
            .filter(|s| is_hex(s, 32))
            .ok_or("invalid session id")?;
        let key = format!("session:{id}");
        let _guard = self.credentials.lock().await;
        let out = match op {
            "session.issue" => {
                let token = format!("{id}.{}", hex::encode(rand::random::<[u8; 32]>()));
                let (nonce, secret) = keys.encrypt(&crate::crypto::token_hash(&token))?;
                store
                    .plugin_secret_set(plugin, &key, &nonce, &secret)
                    .await?;
                json!({"token":token})
            }
            "session.revoke" => {
                store.plugin_secret_delete(plugin, &key).await?;
                json!({})
            }
            _ => return Err("unknown session capability".into()),
        };
        if let Some(peer) = self.peers.lock().await.remove(id) {
            peer.stop.send_replace(true);
        }
        Ok(out)
    }
    pub async fn request(
        &self,
        id: &str,
        protocol: Option<Protocol>,
        body: Option<Value>,
        headers: &[(String, String)],
        budget: Duration,
        stream: bool,
    ) -> Result<reqwest::Response, String> {
        let peer = self
            .peers
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or("session offline")?;
        let path = match protocol {
            None => "/v1/models",
            Some(Protocol::OpenAI) => "/v1/chat/completions",
            Some(Protocol::OpenAIResponses) => "/v1/responses",
            Some(Protocol::Anthropic) => "/v1/messages",
            Some(Protocol::Gemini) => return Err("unsupported session protocol".into()),
        };
        let mut header = json!({"content-type":["application/json"]});
        if matches!(protocol, Some(Protocol::Anthropic)) {
            header["anthropic-version"] = json!(["2023-06-01"]);
        }
        for (name, value) in headers {
            let name = name.to_ascii_lowercase();
            if matches!(
                name.as_str(),
                "accept" | "anthropic-version" | "anthropic-beta" | "openai-beta" | "user-agent"
            ) {
                header[name] = json!([value]);
            }
        }
        let method = if protocol.is_some() { "POST" } else { "GET" };
        let data = body
            .map(|value| serde_json::to_vec(&value))
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        peer.fetch(
            json!({"method":method,"path":path,"header":header}),
            data,
            budget,
            stream,
        )
        .await
    }
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
}
async fn authenticated(state: &AppState, plugin: &str, id: &str, token: &str) -> bool {
    let Ok(Some((nonce, cipher))) = state
        .store
        .plugin_secret_get(plugin, &format!("session:{id}"))
        .await
    else {
        return false;
    };
    state.keys.decrypt(&nonce, &cipher).is_ok_and(|saved| {
        saved
            .as_bytes()
            .ct_eq(crate::crypto::token_hash(token).as_bytes())
            .into()
    })
}

pub(crate) async fn connect(
    State(state): State<AppState>,
    Path(plugin): Path<String>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Some(token) = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    let Some((id, _)) = token
        .split_once('.')
        .filter(|(id, s)| is_hex(id, 32) && is_hex(s, 64))
    else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if headers.contains_key("origin")
        || headers
            .get("sec-websocket-protocol")
            .and_then(|s| s.to_str().ok())
            != Some(PROTOCOL)
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let Some(hub) = state.plugins.read().await.sessions.get(&plugin).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Ok(slot) = hub.handshakes.clone().try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let Some(_activity) = state.maintenance().try_activity() else {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    if !authenticated(&state, &plugin, id, token).await {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let id = id.to_owned();
    let token = zeroize::Zeroizing::new(token.to_owned());
    ws.protocols([PROTOCOL])
        .max_message_size(CHUNK + 9)
        .max_frame_size(CHUNK + 9)
        .on_upgrade(move |mut socket| async move {
            let Ok(Some(Ok(Message::Binary(bytes)))) = timeout(IO_TIMEOUT, socket.recv()).await
            else {
                return;
            };
            let Ok((1, 0, data)) = decode(bytes) else {
                return;
            };
            let Ok(Hello {
                version: 1,
                max_concurrency,
                max_request_bytes,
            }) = serde_json::from_slice(&data)
            else {
                return;
            };
            if !(1..=32).contains(&max_concurrency) || max_request_bytes == 0 {
                return;
            }
            let (peer, jobs) = Peer::new(max_concurrency, max_request_bytes.min(MAX_BODY));
            let mut stop = peer.stop.subscribe();
            {
                // Recheck under the rotation lock after HELLO. An old upgrade may
                // complete after a token was revoked or a plugin was replaced.
                let runtime = state.plugins.read().await;
                if !runtime
                    .sessions
                    .get(&plugin)
                    .is_some_and(|current| Arc::ptr_eq(current, &hub))
                {
                    return;
                }
                let Some(_activity) = state.maintenance().try_activity() else {
                    return;
                };
                let _guard = hub.credentials.lock().await;
                if !authenticated(&state, &plugin, &id, &token).await {
                    return;
                }
                let mut peers = hub.peers.lock().await;
                if peers.contains_key(&id) {
                    return;
                }
                peers.insert(id.clone(), peer.clone());
            }
            drop(slot);
            drop(token);
            tokio::select! {
                biased;
                _ = stop.changed() => (),
                _ = async {
                    notify(&state,&plugin,&hub,"session.connected",&id).await;
                    let _ = serve(&mut socket,&peer,jobs).await;
                } => (),
            }
            drop(socket);
            {
                let mut peers = hub.peers.lock().await;
                if peers.get(&id).is_some_and(|p| Arc::ptr_eq(p, &peer)) {
                    peers.remove(&id);
                }
            }
            notify(&state, &plugin, &hub, "session.disconnected", &id).await;
        })
}

async fn notify(state: &AppState, plugin: &str, hub: &Arc<Hub>, event: &str, id: &str) {
    let Some(_activity) = state.maintenance().try_activity() else {
        return;
    };
    let runtime = state.plugins.read().await;
    if !runtime
        .sessions
        .get(plugin)
        .is_some_and(|current| Arc::ptr_eq(current, hub))
    {
        return;
    }
    let Ok(Some(record)) = state.store.plugin(plugin).await else {
        return;
    };
    if record.enabled && record.manifest.has_event(event) {
        let selection = crate::plugin::host_http_client(state).await;
        if let Err(error) = crate::plugin::invoke_with_selection(
            state,
            &runtime,
            &selection,
            &record,
            event,
            json!({"id":id}),
            None,
        )
        .await
        {
            eprintln!("plugin {plugin} {event} failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancel_before_headers_and_after_first_chunk_releases_capacity() {
        let (peer, mut requests) = Peer::new(1, MAX_BODY);
        for read_chunk in [false, true] {
            let p = peer.clone();
            let request = tokio::spawn(async move {
                p.fetch(json!({}), vec![], Duration::from_secs(5), true)
                    .await
            });
            let job = requests.recv().await.unwrap();
            assert!(
                peer.fetch(json!({}), vec![], Duration::from_secs(1), false)
                    .await
                    .is_err()
            );
            if read_chunk {
                job.tx
                    .send(Part::Head(200, HeaderMap::new()))
                    .await
                    .unwrap();
                job.tx
                    .send(Part::Data(Bytes::from_static(b"chunk")))
                    .await
                    .unwrap();
                let mut response = request.await.unwrap().unwrap();
                assert_eq!(response.chunk().await.unwrap().unwrap(), "chunk");
                drop(response);
            } else {
                request.abort();
                assert!(request.await.unwrap_err().is_cancelled());
            }
            assert!(job.tx.is_closed());
            drop(job);
            assert_eq!(peer.slots.available_permits(), 1);
        }
    }

    #[tokio::test]
    async fn missing_terminal_frame_is_not_a_clean_eof() {
        let (peer, mut requests) = Peer::new(1, MAX_BODY);
        let request = tokio::spawn(async move {
            peer.fetch(json!({}), vec![], Duration::from_secs(1), true)
                .await
        });
        let job = requests.recv().await.unwrap();
        job.tx
            .send(Part::Head(200, HeaderMap::new()))
            .await
            .unwrap();
        drop(job);
        assert!(request.await.unwrap().unwrap().chunk().await.is_err());
    }

    #[test]
    fn invalid_frames_and_unsafe_headers_do_not_cross_the_boundary() {
        assert!(decode(Bytes::from_static(b"short")).is_err());
        assert!(decode(frame(6, 1, &[0; CHUNK + 1])).is_err());
        let Part::Head(status, headers) = head(br#"{"status":429,"header":{"retry-after":["2"],"set-cookie":["private"],"content-length":["1"]}}"#).unwrap() else { panic!() };
        assert_eq!(status, 429);
        assert_eq!(headers["retry-after"], "2");
        assert!(!headers.contains_key("set-cookie"));
        assert!(!headers.contains_key("content-length"));
        assert!(head(br#"{"status":302}"#).is_err());
    }
}
