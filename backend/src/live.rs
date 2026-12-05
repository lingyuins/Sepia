//! In-flight request progress for the console's live log cards (Issue #10).
//!
//! Process memory only, never the database: `requests` rows keep their
//! terminal accounting semantics (usage/analytics/quota read them), while an
//! open stream publishes throttled progress snapshots here. `output_chars`
//! counts the accumulated delta TEXT (Unicode code points), not tokens —
//! OpenAI/Responses upstreams emit usage only in the final frame, so a live
//! token counter would sit at zero for the whole stream. The console renders
//! the character count while active and swaps in the authoritative tokens
//! when the terminal request row arrives.

use serde::Serialize;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Minimum gap between two published snapshots of one stream; the first
/// snapshot of a stream always publishes immediately.
const PUBLISH_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Serialize)]
pub struct LiveRequest {
    pub request_id: String,
    /// Real upstream usage when the protocol reports it mid-stream
    /// (Anthropic `message_start`/`message_delta`); zero until then.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub reasoning_tokens: u64,
    /// Accumulated delta text in Unicode code points — a progress signal,
    /// never billed or stored as tokens.
    pub output_chars: u64,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<String, Entry>,
}

struct Entry {
    snapshot: LiveRequest,
    last_publish: Option<Instant>,
}

/// Process-wide live progress store shared by every relay stream.
#[derive(Clone, Default)]
pub struct LiveRequests {
    inner: Arc<Mutex<Inner>>,
}

impl LiveRequests {
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes a progress snapshot, throttled to one per second per stream.
    /// The first snapshot of a stream always lands so the console sees the
    /// serving provider's usage as early as the protocol reports it.
    pub fn update(&self, snapshot: LiveRequest) {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        let entry = inner
            .entries
            .entry(snapshot.request_id.clone())
            .or_insert_with(|| Entry {
                snapshot: snapshot.clone(),
                last_publish: None,
            });
        if let Some(last) = entry.last_publish
            && now.duration_since(last) < PUBLISH_INTERVAL
        {
            return;
        }
        entry.snapshot = snapshot;
        entry.last_publish = Some(now);
    }

    /// Drops the stream's snapshot; called on every terminal path AND on
    /// client disconnect (the stream future is dropped mid-flight).
    pub fn remove(&self, request_id: &str) {
        self.inner.lock().unwrap().entries.remove(request_id);
    }

    /// Newest-independent snapshot list for `GET /api/v1/requests/live`.
    pub fn snapshot(&self) -> Vec<LiveRequest> {
        self.inner
            .lock()
            .unwrap()
            .entries
            .values()
            .map(|entry| entry.snapshot.clone())
            .collect()
    }
}

/// Removal guard held inside the stream future: a client disconnect drops
/// the future, and the snapshot must not outlive the stream it describes.
pub struct LiveGuard {
    live: LiveRequests,
    request_id: String,
}

impl LiveGuard {
    pub fn new(live: LiveRequests, request_id: String) -> Self {
        Self { live, request_id }
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        self.live.remove(&self.request_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(id: &str, chars: u64) -> LiveRequest {
        LiveRequest {
            request_id: id.into(),
            input_tokens: 0,
            output_tokens: 0,
            cached_tokens: 0,
            cache_write_tokens: 0,
            reasoning_tokens: 0,
            output_chars: chars,
        }
    }

    #[test]
    fn first_snapshot_publishes_and_later_bursts_are_throttled() {
        let live = LiveRequests::new();
        live.update(sample("r1", 5));
        assert_eq!(live.snapshot()[0].output_chars, 5);
        live.update(sample("r1", 50));
        // Inside the 1 s window the burst does not republish.
        assert_eq!(live.snapshot()[0].output_chars, 5);
        live.remove("r1");
        assert!(live.snapshot().is_empty());
        // A fresh stream (new entry) publishes immediately again.
        live.update(sample("r1", 7));
        assert_eq!(live.snapshot()[0].output_chars, 7);
    }

    #[test]
    fn guard_drop_removes_the_snapshot() {
        let live = LiveRequests::new();
        live.update(sample("r2", 3));
        {
            let _guard = LiveGuard::new(live.clone(), "r2".into());
            assert_eq!(live.snapshot().len(), 1);
        }
        assert!(live.snapshot().is_empty());
    }
}
