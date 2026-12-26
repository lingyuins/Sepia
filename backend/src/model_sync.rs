use std::collections::HashSet;

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ModelSyncResult {
    pub added_models: usize,
    pub removed_models: usize,
    pub added_candidates: usize,
    pub removed_candidates: usize,
    pub models: Vec<String>,
    /// Distinct keys discovery was attempted with, the failed ones included.
    pub keys_checked: usize,
    /// Keys whose catalog could not be read. The saved catalog is the union of
    /// the keys that answered, so models only a failed key reports are absent.
    pub key_errors: Vec<KeySyncError>,
    /// The status stored for the console: `None` when every key answered.
    pub status: Option<SyncStatus>,
}

/// One discovery key that failed while the other keys still produced a catalog.
#[derive(Debug, Serialize)]
pub struct KeySyncError {
    /// 1-based position among the provider's enabled first-address keys.
    pub key_index: usize,
    pub message: String,
}

/// Why the last model sync was not clean, in a form the console can translate.
/// `provider_model_sync.last_error` keeps the English sentence for MCP readers
/// and logs; this is read back from it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SyncStatus {
    /// No key answered, so nothing was applied.
    Failed,
    /// Some keys answered; the listed ones (1-based positions) did not.
    Partial {
        answered: usize,
        total: usize,
        failed: Vec<usize>,
    },
}

impl SyncStatus {
    /// The sentence stored in `provider_model_sync.last_error`.
    fn stored_text(&self) -> String {
        match self {
            Self::Failed => "model discovery failed".to_string(),
            Self::Partial {
                answered,
                total,
                failed,
            } => format!(
                "synced from {answered} of {total} keys; {} failed discovery",
                failed
                    .iter()
                    .map(|index| format!("key {index}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Reads a stored sentence back; `None` for an empty or unknown text.
    pub fn parse(stored: &str) -> Option<Self> {
        if stored == "model discovery failed" {
            return Some(Self::Failed);
        }
        let rest = stored.strip_prefix("synced from ")?;
        let (answered, rest) = rest.split_once(" of ")?;
        let (total, rest) = rest.split_once(" keys; ")?;
        let list = rest.strip_suffix(" failed discovery")?;
        let failed = list
            .split(", ")
            .map(|entry| entry.strip_prefix("key ")?.parse::<usize>().ok())
            .collect::<Option<Vec<_>>>()?;
        Some(Self::Partial {
            answered: answered.parse().ok()?,
            total: total.parse().ok()?,
            failed,
        })
    }
}

/// Discover one provider's current catalog from every saved key on its first
/// address, then merge the results and repair matching route candidates. A key
/// that fails discovery (revoked, rate-limited, unreachable) is skipped and
/// reported; the sync fails only when no key answers.
pub async fn sync_provider(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<ModelSyncResult, String> {
    state.store.begin_provider_model_sync(provider_id).await?;
    let result = discover_and_apply(state, provider_id).await;
    // The stored status is readable by every console role and through MCP, so
    // it names the failing keys but never echoes the upstream message.
    let status = match &result {
        Ok(outcome) if !outcome.key_errors.is_empty() => Some(SyncStatus::Partial {
            answered: outcome.keys_checked - outcome.key_errors.len(),
            total: outcome.keys_checked,
            failed: outcome
                .key_errors
                .iter()
                .map(|error| error.key_index)
                .collect(),
        }),
        Ok(_) => None,
        Err(_) => Some(SyncStatus::Failed),
    };
    state
        .store
        .finish_provider_model_sync(
            provider_id,
            status.as_ref().map(SyncStatus::stored_text).as_deref(),
        )
        .await?;
    let mut result = result?;
    result.status = status;
    if let Err(message) = state.snapshots.refresh(&state.store).await {
        eprintln!("provider model sync saved but snapshot refresh failed: {message}");
        state.events.publish(&["providers", "routes"]);
        return Err("models were saved but the runtime snapshot could not be refreshed".into());
    }
    state.events.publish(&["providers", "routes"]);
    Ok(result)
}

async fn discover_and_apply(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<ModelSyncResult, String> {
    let snapshot = state
        .store
        .provider_discovery_snapshot(provider_id, &state.keys)
        .await?;
    let provider = snapshot.provider;
    let credentials = snapshot.credentials;
    let expected_config = snapshot.config;
    if provider.endpoint.trim().is_empty() && provider.plugin_id.is_none() {
        return Err("provider has no discovery endpoint".into());
    }
    if credentials.is_empty() {
        return Err("provider has no enabled key on its first address".into());
    }
    let mut seen_keys = HashSet::new();
    let mut models = Vec::new();
    let mut keys_checked = 0usize;
    let mut key_errors = Vec::new();
    for (index, (_, secret, _scope)) in credentials.iter().enumerate() {
        if !seen_keys.insert(secret.clone()) {
            continue;
        }
        keys_checked += 1;
        let snapshot = state.snapshots.get();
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
        let (result, proxy_health) = if provider.plugin_id.is_some() {
            crate::plugin::provider_models(state, &provider, secret, &selection).await
        } else {
            crate::discovery::discover_models(&selection.client, &provider, secret).await
        };
        if let Some(healthy) = proxy_health {
            state
                .proxies
                .record(
                    &state.store,
                    &selection,
                    healthy,
                    0,
                    "provider model sync discovery failed",
                )
                .await;
        }
        match result {
            Ok(discovered) => {
                for model in discovered {
                    if !models.contains(&model) {
                        models.push(model);
                    }
                }
            }
            Err(message) => {
                key_errors.push(KeySyncError {
                    key_index: index + 1,
                    message,
                });
            }
        }
    }
    // One failing key must not block the catalog the other keys report. Only
    // when no key answers is there nothing to apply, and then the catalog is
    // left untouched.
    if models.is_empty() {
        return Err(key_errors
            .first()
            .map(|error| error.message.clone())
            .unwrap_or_else(|| "provider returned no models".into()));
    }
    let (added_models, removed_models, added_candidates, removed_candidates) = state
        .store
        .apply_discovered_provider_models_checked(provider_id, &models, &expected_config)
        .await?;
    let models = state.store.provider(provider_id).await?.models;
    Ok(ModelSyncResult {
        added_models,
        removed_models,
        added_candidates,
        removed_candidates,
        models,
        keys_checked,
        key_errors,
        status: None,
    })
}

#[cfg(test)]
mod tests {
    use super::SyncStatus;

    #[test]
    fn sync_status_round_trips_through_the_stored_sentence() {
        for status in [
            SyncStatus::Failed,
            SyncStatus::Partial {
                answered: 2,
                total: 3,
                failed: vec![1],
            },
            SyncStatus::Partial {
                answered: 1,
                total: 4,
                failed: vec![2, 4],
            },
        ] {
            assert_eq!(SyncStatus::parse(&status.stored_text()), Some(status));
        }
        // Rows written before the status existed, and anything unrecognized.
        assert_eq!(
            SyncStatus::parse("model discovery failed"),
            Some(SyncStatus::Failed)
        );
        assert_eq!(SyncStatus::parse(""), None);
        assert_eq!(SyncStatus::parse("upstream timed out"), None);
    }
}
