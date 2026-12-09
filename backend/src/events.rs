//! Live workspace change notifications for the console.
//!
//! The management API pushes domain-level hints over Server-Sent Events so
//! every open console refreshes the affected panels without polling. Events
//! carry domain names only — never data — and the SSE endpoint is
//! authenticated by the same session middleware as the rest of `/api/v1`.
//!
//! When several gateway instances share one database, `Events::attach_redis`
//! adds a best-effort Redis Pub/Sub relay so a mutation handled by one
//! instance invalidates the other instances' consoles too. Redis is optional
//! and never a source of truth: without `attach_redis` (or when Redis is
//! unreachable) publishing stays a purely local, synchronous broadcast.
//! Pub/Sub is at-most-once, so a subscriber also re-reads the shared
//! configuration after (re)subscribing and a background reconciler refreshes
//! the configuration snapshot every 30 seconds. Redis outages only degrade
//! cross-instance freshness; inference and startup never depend on it.

use crate::{Store, snapshot::Snapshots};
use arc_swap::ArcSwapOption;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

/// Request records and analytics aggregates change together because every
/// recorded request feeds both panels.
pub const REQUESTS_CHANGED: &[&str] = &["requests", "analytics"];

/// A new request row exists (pending). Requests only — starting a request
/// changes no aggregate, and refreshing analytics for it would be pure noise.
/// Terminal outcomes still publish `REQUESTS_CHANGED`.
pub const REQUESTS_STARTED: &[&str] = &["requests"];

/// Burst capacity; a subscriber that falls further behind receives a
/// "refresh everything" hint instead of individual events.
const CHANNEL_CAPACITY: usize = 256;

/// Outbound Redis queue capacity. A full queue drops the hint instead of
/// blocking a request path; the 30-second snapshot reconciliation heals
/// gateway state, and the next mutation usually re-announces the domain.
const REDIS_QUEUE_CAPACITY: usize = 256;

/// Pub/Sub channel shared by every instance of one deployment.
pub const REDIS_EVENTS_CHANNEL: &str = "sepia:events:v1";

/// Upper bound for a single Redis notification; anything larger is treated as
/// malformed. Real frames are a few dozen bytes.
const MAX_REMOTE_PAYLOAD: usize = 2048;

/// A frame with more domains than this is malformed. The known set is smaller.
const MAX_REMOTE_DOMAINS: usize = 16;

/// A generated instance origin is a UUID; anything longer cannot be ours.
const MAX_ORIGIN_LENGTH: usize = 64;

/// Connect/command deadline for background Redis work.
const REDIS_TIMEOUT: Duration = Duration::from_secs(5);

/// How often the configuration snapshot is re-read while the relay is on.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

const MIN_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Workspace domains the console knows. Remote names outside this set are
/// treated as "refresh everything" so a newer instance can invalidate a
/// domain this build has not learned yet.
const KNOWN_DOMAINS: &[&str] = &[
    "requests",
    "analytics",
    "providers",
    "routes",
    "keys",
    "groups",
    "modelGroups",
    "settings",
    "plugins",
];

/// Fan-out of workspace change hints to the open SSE subscribers, plus an
/// optional cross-instance relay shared by every clone.
#[derive(Clone)]
pub struct Events {
    sender: broadcast::Sender<Vec<&'static str>>,
    redis: Arc<ArcSwapOption<RedisBridge>>,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Self {
        let (sender, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            sender,
            redis: Arc::new(ArcSwapOption::empty()),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Vec<&'static str>> {
        self.sender.subscribe()
    }

    /// Publishes a domain hint; an empty slice asks subscribers to refresh
    /// every workspace domain.
    ///
    /// This never waits on Redis: the local broadcast happens immediately and
    /// the optional outbound queue only accepts the hint when it has room.
    pub fn publish(&self, domains: &[&'static str]) {
        // Err only means nobody is listening right now.
        let _ = self.sender.send(domains.to_vec());
        let bridge = self.redis.load();
        if let Some(bridge) = bridge.as_ref() {
            // Full queue or a closed publisher task: drop the hint. Request
            // paths must never block on a remote relay.
            let _ = bridge.outbound.try_send(domains.to_vec());
        }
    }

    /// Enables the optional Redis Pub/Sub relay.
    ///
    /// `url` is a `redis://` connection string. The relay is
    /// strictly best-effort: no connection is made here, Redis may be down
    /// for the whole process lifetime, and nothing about startup, inference or
    /// local event delivery depends on it. Calling this more than once is a
    /// no-op; an invalid URL is logged without its value (it may carry
    /// credentials) and leaves the instance in local-only mode.
    pub fn attach_redis(&self, url: &str, store: Store, snapshots: Arc<Snapshots>) {
        let url = url.trim();
        if url.is_empty() || self.redis.load().is_some() {
            return;
        }
        let client = match redis::Client::open(url) {
            Ok(client) => client,
            Err(_) => {
                eprintln!(
                    "redis events: SEPIA_REDIS_URL is not a valid Redis URL; local-only mode"
                );
                return;
            }
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            eprintln!("redis events: no Tokio runtime; local-only mode");
            return;
        };

        let (outbound, queue) = mpsc::channel(REDIS_QUEUE_CAPACITY);
        let (kick, kicks) = mpsc::channel(1);
        let origin = uuid::Uuid::new_v4().to_string();
        self.redis.store(Some(Arc::new(RedisBridge { outbound })));

        let connected = Arc::new(AtomicBool::new(false));
        let publisher_origin = origin.clone();
        let publisher_client = client.clone();
        let reconcile_store = store.clone();
        let reconcile_snapshots = snapshots.clone();
        runtime.spawn(async move {
            run_redis_publisher(publisher_client, publisher_origin, queue).await;
        });
        runtime.spawn({
            let sender = self.sender.clone();
            let connected = connected.clone();
            async move {
                run_redis_subscriber(client, origin, sender, store, snapshots, kick, connected)
                    .await;
            }
        });
        runtime.spawn({
            let sender = self.sender.clone();
            let reconcile_connected = connected.clone();
            async move {
                run_reconciler(
                    sender,
                    reconcile_store,
                    reconcile_snapshots,
                    reconcile_connected,
                    kicks,
                )
                .await;
            }
        });
    }
}

struct RedisBridge {
    outbound: mpsc::Sender<Vec<&'static str>>,
}

/// Wire format shared by instances. The origin lets a subscriber recognize its
/// own notification (Redis delivers it on the separate subscriber connection)
/// and avoid double-broadcasting it locally.
#[derive(Serialize)]
struct RemoteFrameOut<'a> {
    origin: &'a str,
    domains: &'a [&'static str],
}

#[derive(Deserialize)]
struct RemoteFrame {
    origin: String,
    domains: Vec<String>,
}

/// Decodes a notification into an origin and known domain names. Malformed
/// frames return `None`; names this build does not know collapse to an empty
/// domain list, which means "refresh everything".
fn decode_frame(payload: &str) -> Option<(String, Vec<&'static str>)> {
    if payload.len() > MAX_REMOTE_PAYLOAD {
        return None;
    }
    let frame: RemoteFrame = serde_json::from_str(payload).ok()?;
    if frame.origin.len() > MAX_ORIGIN_LENGTH || frame.domains.len() > MAX_REMOTE_DOMAINS {
        return None;
    }
    let mut domains = Vec::with_capacity(frame.domains.len());
    for name in &frame.domains {
        match KNOWN_DOMAINS
            .iter()
            .copied()
            .find(|known| *known == name.as_str())
        {
            Some(domain) => domains.push(domain),
            // An unknown domain may be new since this build; make every
            // console re-read rather than guessing which panel changed.
            None => return Some((frame.origin, Vec::new())),
        }
    }
    Some((frame.origin, domains))
}

fn next_backoff(backoff: Duration) -> Duration {
    backoff.saturating_mul(2).min(MAX_BACKOFF)
}

/// Outbound half: drains the bounded queue and publishes frames. A failed
/// connect or publish keeps the current frame pending and backs off, so a
/// short Redis outage does not silently discard the event currently in hand
/// (later hints are dropped by the bounded queue if the outage lasts).
async fn run_redis_publisher(
    client: redis::Client,
    origin: String,
    mut queue: mpsc::Receiver<Vec<&'static str>>,
) {
    let mut connection: Option<redis::aio::ConnectionManager> = None;
    let mut pending: Option<Vec<&'static str>> = None;
    let mut backoff = MIN_BACKOFF;
    loop {
        let domains = match pending.take() {
            Some(domains) => domains,
            None => match queue.recv().await {
                Some(domains) => domains,
                None => return,
            },
        };
        if connection.is_none() {
            match timeout(REDIS_TIMEOUT, client.get_connection_manager()).await {
                Ok(Ok(manager)) => {
                    connection = Some(manager);
                    backoff = MIN_BACKOFF;
                }
                Ok(Err(_)) | Err(_) => {
                    eprintln!("redis events: publisher cannot reach Redis; retrying");
                    tokio::time::sleep(backoff).await;
                    backoff = next_backoff(backoff);
                    pending = Some(domains);
                    continue;
                }
            }
        }
        let payload = match serde_json::to_string(&RemoteFrameOut {
            origin: &origin,
            domains: &domains,
        }) {
            Ok(payload) => payload,
            // Domain names are static ASCII; serialization cannot realistically
            // fail, but drop the frame rather than panic if it ever does.
            Err(_) => continue,
        };
        let published = {
            let Some(manager) = connection.as_mut() else {
                continue;
            };
            timeout(
                REDIS_TIMEOUT,
                redis::cmd("PUBLISH")
                    .arg(REDIS_EVENTS_CHANNEL)
                    .arg(&payload)
                    .query_async::<i64>(manager),
            )
            .await
        };
        match published {
            Ok(Ok(_)) => backoff = MIN_BACKOFF,
            Ok(Err(_)) | Err(_) => {
                eprintln!("redis events: publish failed; reconnecting");
                connection = None;
                tokio::time::sleep(backoff).await;
                backoff = next_backoff(backoff);
                pending = Some(domains);
            }
        }
    }
}

/// Inbound half: reconnects forever, refreshes the configuration snapshot
/// after every (re)subscription and forwards remote hints to the local
/// broadcast without ever publishing them back to Redis.
async fn run_redis_subscriber(
    client: redis::Client,
    origin: String,
    sender: broadcast::Sender<Vec<&'static str>>,
    store: Store,
    snapshots: Arc<Snapshots>,
    kick: mpsc::Sender<()>,
    connected: Arc<AtomicBool>,
) {
    let mut backoff = MIN_BACKOFF;
    loop {
        let started = Instant::now();
        let error = match subscribe_session(
            &client, &origin, &sender, &store, &snapshots, &kick, &connected,
        )
        .await
        {
            Ok(()) => "pub/sub session ended".to_string(),
            Err(message) => message,
        };
        connected.store(false, Ordering::Relaxed);
        // A session that stayed up for a while was healthy; start its next
        // retry quickly instead of inheriting a long backoff.
        if started.elapsed() >= Duration::from_secs(10) {
            backoff = MIN_BACKOFF;
        }
        eprintln!("redis events: subscriber reconnecting ({error})");
        tokio::time::sleep(backoff).await;
        backoff = next_backoff(backoff);
    }
}

/// One subscription lifetime. Returns an error when the connection cannot be
/// established or the message stream closes; the caller owns reconnect/backoff.
async fn subscribe_session(
    client: &redis::Client,
    own_origin: &str,
    sender: &broadcast::Sender<Vec<&'static str>>,
    store: &Store,
    snapshots: &Snapshots,
    kick: &mpsc::Sender<()>,
    connected: &AtomicBool,
) -> Result<(), String> {
    let mut pubsub = timeout(REDIS_TIMEOUT, client.get_async_pubsub())
        .await
        .map_err(|_| "connect timed out".to_string())?
        .map_err(|error| error.to_string())?;
    timeout(REDIS_TIMEOUT, pubsub.subscribe(REDIS_EVENTS_CHANNEL))
        .await
        .map_err(|_| "subscribe timed out".to_string())?
        .map_err(|error| error.to_string())?;
    connected.store(true, Ordering::Relaxed);

    // Pub/Sub is at-most-once and the subscription may have been down while
    // another instance changed providers/routes/settings. Re-read the shared
    // configuration now and make every local console re-read too.
    if let Err(message) = snapshots.refresh(store).await {
        eprintln!("redis events: snapshot refresh after subscribe failed: {message}");
    }
    let _ = sender.send(Vec::new());

    let stream = pubsub.into_on_message();
    tokio::pin!(stream);
    let mut warned_malformed = false;
    while let Some(message) = stream.next().await {
        let Ok(payload) = message.get_payload::<String>() else {
            continue;
        };
        let Some((origin, domains)) = decode_frame(&payload) else {
            if !warned_malformed {
                eprintln!("redis events: ignoring malformed pub/sub payload");
                warned_malformed = true;
            }
            continue;
        };
        // Own notifications were already broadcast locally by `publish`;
        // forwarding them here would duplicate every event.
        if origin == own_origin {
            continue;
        }
        // Requests/analytics hints never change the routing snapshot, so skip
        // the expensive full re-read for them.
        let touches_snapshot = domains.is_empty()
            || domains
                .iter()
                .any(|domain| !matches!(*domain, "requests" | "analytics"));
        let _ = sender.send(domains);
        if touches_snapshot {
            // Coalesced by the reconciler's one-slot channel.
            let _ = kick.try_send(());
        }
    }
    Err("pub/sub stream closed".to_string())
}

/// Periodic safety net: re-reads the configuration snapshot at least every 30
/// seconds (or immediately when a remote configuration hint arrives) so a
/// dropped Pub/Sub notice or a Redis outage cannot leave routing decisions
/// using stale providers/routes/settings forever. While the subscriber is
/// disconnected the reconciler also asks local consoles to refresh, since
/// cross-instance invalidations are known to be missing during that window.
async fn run_reconciler(
    sender: broadcast::Sender<Vec<&'static str>>,
    store: Store,
    snapshots: Arc<Snapshots>,
    connected: Arc<AtomicBool>,
    mut kick: mpsc::Receiver<()>,
) {
    let mut interval = tokio::time::interval(RECONCILE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick; the subscriber refreshes after every
    // (re)subscription and an idle relay should not re-read at startup.
    interval.tick().await;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            Some(()) = kick.recv() => {}
        }
        // Coalesce a burst of remote configuration hints into one re-read.
        while kick.try_recv().is_ok() {}
        match snapshots.refresh(&store).await {
            Ok(()) => {
                if !connected.load(Ordering::Relaxed) {
                    // No remote notices are arriving; let local consoles
                    // re-read instead of staying stale for the whole outage.
                    let _ = sender.send(Vec::new());
                }
            }
            Err(message) => {
                eprintln!("redis events: periodic snapshot refresh failed: {message}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_known_domains() {
        let frame = decode_frame(r#"{"origin":"instance","domains":["providers","routes"]}"#)
            .expect("valid frame");
        assert_eq!(frame.0, "instance");
        assert_eq!(frame.1.as_slice(), ["providers", "routes"]);
    }

    #[test]
    fn malformed_payloads_are_ignored() {
        assert!(decode_frame("not json").is_none());
        assert!(decode_frame("[").is_none());
        assert!(decode_frame(r#"{"origin":"instance"}"#).is_none());
        assert!(decode_frame(r#"{"origin":"instance","domains":"requests"}"#).is_none());
        let too_many = ["requests"; MAX_REMOTE_DOMAINS + 1];
        let payload = format!(r#"{{"origin":"instance","domains":{too_many:?}}}"#);
        assert!(decode_frame(&payload).is_none());
    }

    #[test]
    fn unknown_domains_fall_back_to_full_refresh() {
        let frame = decode_frame(r#"{"origin":"instance","domains":["future-panel"]}"#)
            .expect("valid frame");
        assert!(frame.1.is_empty());
    }

    #[tokio::test]
    async fn redis_relay_delivers_remote_hints_when_configured() {
        let Ok(url) = std::env::var("SEPIA_TEST_REDIS_URL") else {
            eprintln!("SKIPPED Redis integration: SEPIA_TEST_REDIS_URL not configured");
            return;
        };
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("events.db"))
            .await
            .unwrap();
        let snapshots = Arc::new(Snapshots::load(&store).await.unwrap());
        let first = Events::new();
        let second = Events::new();
        let mut local = first.subscribe();
        let mut remote = second.subscribe();
        first.attach_redis(&url, store.clone(), snapshots.clone());
        second.attach_redis(&url, store.clone(), snapshots.clone());
        timeout(Duration::from_secs(10), async {
            while !remote.recv().await.unwrap().is_empty() {}
            while local.try_recv().is_ok() {}
            first.publish(&["requests"]);
            assert_eq!(local.try_recv().unwrap(), ["requests"]);
            while remote.recv().await.unwrap() != ["requests"] {}
            store
                .set_setting("max_attempts", &serde_json::json!(9))
                .await
                .unwrap();
            first.publish(&["settings"]);
            while snapshots.get().max_attempts != 9 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Redis must deliver hints and reconcile the routing snapshot");
    }

    #[tokio::test]
    async fn unavailable_redis_does_not_delay_local_events() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("offline-events.db"))
            .await
            .unwrap();
        let snapshots = Arc::new(Snapshots::load(&store).await.unwrap());
        let events = Events::new();
        let mut subscriber = events.subscribe();
        events.attach_redis("redis://127.0.0.1:1/0", store, snapshots);
        events.publish(&["requests"]);
        assert_eq!(subscriber.try_recv().unwrap(), ["requests"]);
    }
}
