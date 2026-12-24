use crate::{Provider, Route, Store};
use arc_swap::ArcSwap;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
pub struct ConfigSnapshot {
    pub providers: Vec<Provider>,
    pub routes: Vec<Route>,
    /// Provider-level availability monitors. An offline monitored provider is
    /// kept in the snapshot for administration but removed from route targets.
    pub provider_monitors: HashMap<i64, crate::store::ProviderMonitor>,
    /// Per-request attempt budget; 0 = unlimited (retry all candidates in rounds).
    pub max_attempts: usize,
    /// TCP connect timeout for the shared outbound client.
    pub connect_timeout_seconds: u64,
    /// How long an upstream may take to return response headers.
    pub first_byte_timeout_seconds: u64,
    /// Maximum gap between chunks of an upstream SSE stream.
    pub stream_idle_timeout_seconds: u64,
    /// Upper bound on honoring an upstream `Retry-After` header.
    pub retry_after_cap_seconds: u64,
    pub log_bodies: bool,
    /// Local privacy policy applied to every chat request; `None` while
    /// protection is switched off (the default).
    pub privacy: Option<crate::privacy::Policy>,
    pub retry_empty_stream: bool,
    pub anthropic_fake_stream: bool,
    pub normalize_text_tool_calls: bool,
    /// Master switch for the outbound proxy pool. Off by default; when off,
    /// every provider connects directly regardless of its pool binding.
    pub proxy_pool_enabled: bool,
    /// Optional local sing-box executable for tunnel nodes; empty = the
    /// supervisor auto-downloads into the data directory on demand.
    pub sing_box_path: String,
    /// Configured channel prices in micros/token; only fully priced entries.
    pub prices: HashMap<(i64, String), (i64, i64)>,
    /// Known context windows from synced Model Plaza metadata (bare model id).
    pub contexts: HashMap<String, i64>,
}
/// Numeric runtime settings share one range contract with `Store::set_setting`
/// so persisted values and snapshot fallbacks can never disagree.
pub fn bounded_seconds(
    settings: &HashMap<String, serde_json::Value>,
    key: &str,
    default: u64,
    max: u64,
) -> u64 {
    settings
        .get(key)
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(default)
        .clamp(1, max)
}
/// Attempt budget: 0 is legal (unlimited), so this cannot use `bounded_seconds`
/// which clamps to a minimum of 1. Out-of-range persisted values fall back to 3.
fn bounded_attempts(settings: &HashMap<String, serde_json::Value>) -> usize {
    match settings
        .get("max_attempts")
        .and_then(serde_json::Value::as_u64)
    {
        Some(number) if number <= 64 => number as usize,
        _ => 3,
    }
}
fn log_bodies(settings: &std::collections::HashMap<String, serde_json::Value>) -> bool {
    settings
        .get("log_bodies")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}
pub struct Snapshots {
    current: ArcSwap<ConfigSnapshot>,
    refresh: tokio::sync::Mutex<()>,
}
async fn snapshot(store: &Store) -> Result<ConfigSnapshot, String> {
    let settings = store.settings().await?;
    let prices = store
        .model_prices()
        .await?
        .into_iter()
        .map(|(provider_id, model, input, output, _, _)| ((provider_id, model), (input, output)))
        .collect();
    let mut contexts = HashMap::new();
    for (model, meta) in store.model_metadata().await? {
        if meta.context_length > 0 {
            contexts
                .entry(crate::metadata::bare_id(&model))
                .and_modify(|window: &mut i64| *window = (*window).max(meta.context_length))
                .or_insert(meta.context_length);
        }
    }
    Ok(ConfigSnapshot {
        providers: store
            .providers()
            .await?
            .into_iter()
            .filter(|provider| provider.enabled)
            .collect(),
        routes: store
            .routes()
            .await?
            .into_iter()
            .filter(|route| route.enabled)
            .collect(),
        provider_monitors: store
            .provider_monitors()
            .await?
            .into_iter()
            .map(|monitor| (monitor.provider_id, monitor))
            .collect(),
        max_attempts: bounded_attempts(&settings),
        connect_timeout_seconds: bounded_seconds(&settings, "connect_timeout_seconds", 10, 60),
        first_byte_timeout_seconds: bounded_seconds(
            &settings,
            "first_byte_timeout_seconds",
            60,
            600,
        ),
        stream_idle_timeout_seconds: bounded_seconds(
            &settings,
            "stream_idle_timeout_seconds",
            60,
            600,
        ),
        retry_after_cap_seconds: bounded_seconds(&settings, "retry_after_cap_seconds", 5, 60),
        log_bodies: log_bodies(&settings),
        privacy: crate::privacy::policy(&settings),
        retry_empty_stream: settings
            .get("retry_empty_stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        anthropic_fake_stream: settings
            .get("anthropic_fake_stream")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        normalize_text_tool_calls: settings
            .get("normalize_text_tool_calls")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        proxy_pool_enabled: settings
            .get("proxy_pool_enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false),
        sing_box_path: settings
            .get("sing_box_path")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
        prices,
        contexts,
    })
}
impl Snapshots {
    pub async fn load(store: &Store) -> Result<Self, String> {
        Ok(Self {
            current: ArcSwap::from_pointee(snapshot(store).await?),
            refresh: Default::default(),
        })
    }
    pub fn get(&self) -> Arc<ConfigSnapshot> {
        self.current.load_full()
    }
    pub async fn refresh(&self, store: &Store) -> Result<(), String> {
        // Serialize the whole read/publish interval. Inference reads remain lock-free.
        let _writer = self.refresh.lock().await;
        self.current.store(Arc::new(snapshot(store).await?));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_refresh_reads_settings_after_prior_writer_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::connect(&dir.path().join("refresh.db"))
            .await
            .unwrap();
        store
            .set_setting("log_bodies", &serde_json::json!(true))
            .await
            .unwrap();
        let snapshots = Snapshots::load(&store).await.unwrap();
        let prior = snapshots.refresh.lock().await;
        let queued = snapshots.refresh(&store);
        tokio::pin!(queued);
        assert!(futures_util::poll!(&mut queued).is_pending());
        store
            .set_setting("log_bodies", &serde_json::json!(false))
            .await
            .unwrap();
        assert!(snapshots.get().log_bodies);
        drop(prior);
        queued.await.unwrap();
        assert!(!snapshots.get().log_bodies);
    }
}
