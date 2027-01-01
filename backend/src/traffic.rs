//! Application-layer traffic monitoring (流量监控).
//!
//! Four byte directions are measured for relayed ("business") traffic and for
//! the gateway as a whole ("system"):
//!
//! * `FromClient` — inbound request body bytes the gateway read.
//! * `ToClient` — response body bytes the gateway produced for the client.
//! * `FromUpstream` — response body bytes read from an upstream.
//! * `ToUpstream` — request body bytes sent to an upstream.
//!
//! Business bytes are durable: the client pair lands on the request row, the
//! upstream pair on each attempt row (failed legs included), and an hourly
//! rollup (`traffic_hourly`, see `traffic_rollup.rs`) serves windowed reads.
//! System bytes are process-memory only — every HTTP request/response at the
//! gateway entry plus every outbound HTTP call — flushed into the rollup's
//! `system` dimension once a minute so a window survives restarts (at most the
//! unflushed delta of the current minute is lost).
//!
//! The live rate under each KPI is the mean bytes/second over the last five
//! seconds of THIS process (the screenshot's 「当前实例最近 5 秒的平均值」); it
//! resets on restart and is never persisted.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use serde_json::{Value, json};

use crate::server::AppState;
use crate::settings::{PeriodWindow, period_window};

/// The four measured directions, in the console's card order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    FromClient = 0,
    ToClient = 1,
    FromUpstream = 2,
    ToUpstream = 3,
}

pub const DIRECTIONS: [Direction; 4] = [
    Direction::FromClient,
    Direction::ToClient,
    Direction::FromUpstream,
    Direction::ToUpstream,
];

impl Direction {
    pub fn index(self) -> usize {
        self as usize
    }
    pub fn key(self) -> &'static str {
        match self {
            Direction::FromClient => "from_client",
            Direction::ToClient => "to_client",
            Direction::FromUpstream => "from_upstream",
            Direction::ToUpstream => "to_upstream",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Business,
    System,
}

/// `traffic_hourly.dimension` values. `total`/`key`/`provider` are derived from
/// request/attempt rows; `system` is flushed from the meter.
pub const TOTAL: &str = "total";
pub const KEY: &str = "key";
pub const PROVIDER: &str = "provider";
pub const SYSTEM: &str = "system";

/// One aggregated traffic group over a window (or one bucket of it). `bytes`
/// is indexed by [`Direction`]; the rollup stores exact addends so summing
/// hours reproduces the raw aggregate.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrafficRow {
    pub dimension: &'static str,
    /// Identity as text: `''` is the ungrouped total or a deleted id.
    pub group: String,
    pub time: Option<String>,
    pub bytes: [u64; 4],
}

impl TrafficRow {
    pub fn add(&mut self, other: &TrafficRow) {
        for dir in DIRECTIONS {
            self.bytes[dir.index()] += other.bytes[dir.index()];
        }
    }
    pub fn total(&self) -> u64 {
        self.bytes.iter().sum()
    }
}

/// Per-second ring slot for the five-second live rate. Lock-free: a slot is
/// reset when its second changes; a boundary race may drop a few bytes, which
/// is immaterial to a rate display.
struct Slot {
    second: AtomicI64,
    bytes: [AtomicU64; 4],
}

impl Slot {
    fn new() -> Self {
        Self {
            second: AtomicI64::new(i64::MIN),
            bytes: Default::default(),
        }
    }
}

struct Bucket {
    totals: [AtomicU64; 4],
    slots: [Slot; 8],
}

impl Bucket {
    fn new() -> Self {
        Self {
            totals: Default::default(),
            slots: std::array::from_fn(|_| Slot::new()),
        }
    }
    fn record(&self, dir: Direction, bytes: u64, now: i64) {
        self.totals[dir.index()].fetch_add(bytes, Ordering::Relaxed);
        let slot = &self.slots[(now.rem_euclid(8)) as usize];
        if slot.second.load(Ordering::Relaxed) != now {
            slot.second.store(now, Ordering::Relaxed);
            for counter in &slot.bytes {
                counter.store(0, Ordering::Relaxed);
            }
        }
        slot.bytes[dir.index()].fetch_add(bytes, Ordering::Relaxed);
    }
    fn rates(&self, now: i64) -> [f64; 4] {
        let mut sum = [0u64; 4];
        for slot in &self.slots {
            let second = slot.second.load(Ordering::Relaxed);
            if second > now - 5 && second <= now {
                for dir in DIRECTIONS {
                    sum[dir.index()] += slot.bytes[dir.index()].load(Ordering::Relaxed);
                }
            }
        }
        std::array::from_fn(|i| sum[i] as f64 / 5.0)
    }
    fn totals(&self) -> [u64; 4] {
        std::array::from_fn(|i| self.totals[i].load(Ordering::Relaxed))
    }
}

/// Process-memory traffic counters, shared by the middleware, the relay hooks
/// and the console's live read. Cheap to clone (one `Arc`).
#[derive(Clone)]
pub struct TrafficMeter {
    inner: Arc<Inner>,
}

struct Inner {
    business: Bucket,
    system: Bucket,
    /// Baseline of the system totals at the last flush; the delta since it is
    /// what the periodic flush adds to the current hour's `system` row.
    flushed: [AtomicU64; 4],
}

impl TrafficMeter {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                business: Bucket::new(),
                system: Bucket::new(),
                flushed: Default::default(),
            }),
        }
    }
    fn bucket(&self, scope: Scope) -> &Bucket {
        match scope {
            Scope::Business => &self.inner.business,
            Scope::System => &self.inner.system,
        }
    }
    pub fn record(&self, scope: Scope, dir: Direction, bytes: u64) {
        if bytes == 0 {
            return;
        }
        let now = chrono::Utc::now().timestamp();
        self.bucket(scope).record(dir, bytes, now);
    }
    pub fn record_business(&self, dir: Direction, bytes: u64) {
        self.record(Scope::Business, dir, bytes);
    }
    pub fn record_system(&self, dir: Direction, bytes: u64) {
        self.record(Scope::System, dir, bytes);
    }
    pub fn rates(&self, scope: Scope) -> [f64; 4] {
        self.bucket(scope).rates(chrono::Utc::now().timestamp())
    }
    pub fn totals(&self, scope: Scope) -> [u64; 4] {
        self.bucket(scope).totals()
    }
    /// System bytes accumulated since the previous flush. Records racing the
    /// read land in the next delta, so nothing is lost.
    pub fn take_system_delta(&self) -> [u64; 4] {
        let now = self.inner.system.totals();
        std::array::from_fn(|i| {
            let prev = self.inner.flushed[i].swap(now[i], Ordering::Relaxed);
            now[i].saturating_sub(prev)
        })
    }
}

impl Default for TrafficMeter {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether a request is relayed application traffic (inference, Responses,
/// auxiliary endpoints). The console/admin API, static assets, MCP and the
/// realtime WebSocket upgrade are system-only.
fn is_business_request(method: &axum::http::Method, path: &str) -> bool {
    if method != axum::http::Method::POST {
        return false;
    }
    const PREFIXES: [&str; 3] = ["/v1/", "/v1beta/", "/suno/"];
    if !PREFIXES.iter().any(|prefix| path.starts_with(prefix)) {
        return false;
    }
    // Model listing and the realtime upgrade are not relayed payloads.
    !path.starts_with("/v1/realtime") && !path.starts_with("/v1/live")
}

/// Per-request inbound byte counter the middleware inserts so a business
/// handler can persist the exact raw body length after its extractor consumed
/// the body (the `Json` extractor discards it).
#[derive(Clone)]
pub struct InboundBytes(pub Arc<AtomicU64>);

impl InboundBytes {
    pub fn value(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// Outermost HTTP counter: every request/response body at the gateway entry
/// feeds the system bucket; business request bodies also feed the business
/// bucket and expose their length to the handler. Business response bytes are
/// recorded by the relay itself (pre-compression payload), not here.
pub async fn meter_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Response {
    let business = is_business_request(req.method(), req.uri().path());
    let inbound = Arc::new(AtomicU64::new(0));
    if business {
        req.extensions_mut().insert(InboundBytes(inbound.clone()));
    }
    let meter = state.traffic.clone();
    let in_scope = if business {
        Some((Scope::Business, Direction::FromClient))
    } else {
        None
    };
    // The system bucket counts every inbound body; the business bucket only
    // relayed ones. One wrapper feeds both by recording system always and
    // business conditionally.
    let body = std::mem::replace(req.body_mut(), Body::empty());
    let counter = inbound.clone();
    let sys_meter = meter.clone();
    use futures_util::StreamExt;
    let stream = http_body_util::BodyDataStream::new(body).map(move |chunk| {
        if let Ok(bytes) = &chunk {
            let len = bytes.len() as u64;
            counter.fetch_add(len, Ordering::Relaxed);
            sys_meter.record_system(Direction::FromClient, len);
            if let Some((scope, dir)) = in_scope {
                sys_meter.record(scope, dir, len);
            }
        }
        chunk
    });
    *req.body_mut() = Body::from_stream(stream);

    let mut response = next.run(req).await;
    let out_meter = meter.clone();
    let out_body = std::mem::replace(response.body_mut(), Body::empty());
    let out_stream = http_body_util::BodyDataStream::new(out_body).map(move |chunk| {
        if let Ok(bytes) = &chunk {
            out_meter.record_system(Direction::ToClient, bytes.len() as u64);
        }
        chunk
    });
    *response.body_mut() = Body::from_stream(out_stream);
    response
}

/// Accumulates upstream→gateway bytes for one attempt: a durable total (written
/// to the attempt row) plus the live business rate. Clone shares the total.
#[derive(Clone)]
pub struct UpstreamCounter {
    total: Arc<AtomicU64>,
    meter: TrafficMeter,
}

impl UpstreamCounter {
    pub fn new(meter: TrafficMeter) -> Self {
        Self {
            total: Arc::new(AtomicU64::new(0)),
            meter,
        }
    }
    pub fn record(&self, bytes: u64) {
        if bytes == 0 {
            return;
        }
        self.total.fetch_add(bytes, Ordering::Relaxed);
        self.meter.record_business(Direction::FromUpstream, bytes);
    }
    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }
}
/// Reads the raw inbound body length the middleware counted (0 when absent).
pub fn inbound_bytes(req_extensions: &axum::http::Extensions) -> u64 {
    req_extensions
        .get::<InboundBytes>()
        .map(|counter| counter.0.load(Ordering::Relaxed))
        .unwrap_or(0)
}

fn rates_json(rates: [f64; 4]) -> Value {
    let mut map = serde_json::Map::new();
    for dir in DIRECTIONS {
        map.insert(dir.key().to_string(), json!(rates[dir.index()]));
    }
    Value::Object(map)
}

fn bytes_json(bytes: [u64; 4]) -> Value {
    let mut map = serde_json::Map::new();
    for dir in DIRECTIONS {
        map.insert(dir.key().to_string(), json!(bytes[dir.index()]));
    }
    Value::Object(map)
}

/// Live rates + cumulative totals for both scopes; the console polls this every
/// few seconds for the rate labels without re-reading the window.
pub fn traffic_live_value(state: &AppState) -> Value {
    let scope = |scope: Scope| {
        json!({
            "rates": rates_json(state.traffic.rates(scope)),
            "totals": bytes_json(state.traffic.totals(scope)),
        })
    };
    json!({ "business": scope(Scope::Business), "system": scope(Scope::System) })
}

/// Windowed traffic for one scope: totals, hourly/daily series, the live rate,
/// and (business only) per-key and per-provider rankings.
pub async fn traffic_value(
    state: &AppState,
    period: &str,
    scope: Scope,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<Value, String> {
    let window: PeriodWindow = period_window(period, from, to)?;
    let bucket = crate::rollup::Bucket::of(window.bucket_seconds);
    let (series_dim, summary_dims): (&'static str, Vec<&'static str>) = match scope {
        Scope::Business => (TOTAL, vec![TOTAL, KEY, PROVIDER]),
        Scope::System => (SYSTEM, vec![SYSTEM]),
    };
    let summary = state
        .store
        .traffic_window(
            &summary_dims,
            window.from.as_deref(),
            window.to.as_deref(),
            crate::rollup::Bucket::None,
        )
        .await?;
    let series_rows = state
        .store
        .traffic_window(
            &[series_dim],
            window.from.as_deref(),
            window.to.as_deref(),
            bucket,
        )
        .await?;

    let mut totals = TrafficRow::default();
    let mut keys: Vec<(String, u64)> = Vec::new();
    let mut providers: Vec<(String, u64)> = Vec::new();
    for row in &summary {
        if row.dimension == series_dim {
            totals.add(row);
        } else if row.dimension == KEY {
            keys.push((row.group.clone(), row.bytes[0] + row.bytes[1]));
        } else if row.dimension == PROVIDER {
            providers.push((row.group.clone(), row.bytes[2] + row.bytes[3]));
        }
    }
    keys.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    providers.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let (key_names, provider_names) = if scope == Scope::Business {
        let keys = state.store.client_keys().await.unwrap_or_default();
        let providers = state.store.providers().await.unwrap_or_default();
        (
            keys.into_iter()
                .map(|k| (k.id.to_string(), k.name))
                .collect::<std::collections::HashMap<_, _>>(),
            providers
                .into_iter()
                .map(|p| (p.id.to_string(), p.name))
                .collect::<std::collections::HashMap<_, _>>(),
        )
    } else {
        (
            std::collections::HashMap::new(),
            std::collections::HashMap::new(),
        )
    };
    let rank = |rows: Vec<(String, u64)>,
                names: &std::collections::HashMap<String, String>,
                id_key: &str,
                deleted: &str| {
        rows.into_iter()
            .map(|(group, bytes)| {
                let id = group.parse::<i64>().ok();
                let name = names
                    .get(&group)
                    .cloned()
                    .unwrap_or_else(|| deleted.to_string());
                json!({ id_key: id, "name": name, "bytes": bytes })
            })
            .collect::<Vec<_>>()
    };

    let series = series_rows
        .iter()
        .map(|row| {
            let mut point = json!({ "time": row.time });
            for dir in DIRECTIONS {
                point[dir.key()] = json!(row.bytes[dir.index()]);
            }
            point
        })
        .collect::<Vec<_>>();

    Ok(json!({
        "period": period,
        "scope": match scope { Scope::Business => "business", Scope::System => "system" },
        "window": { "from": window.from, "to": window.to, "bucket_seconds": window.bucket_seconds },
        "totals": bytes_json(totals.bytes),
        "rates": rates_json(state.traffic.rates(scope)),
        "series": series,
        "keys": rank(keys, &key_names, "key_id", "(deleted key)"),
        "providers": rank(providers, &provider_names, "provider_id", "(deleted provider)"),
    }))
}
