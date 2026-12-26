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
    /// The sync status stored for the console: `None` when every key answered,
    /// otherwise the summary naming the keys that were skipped.
    pub last_error: Option<String>,
}

/// One discovery key that failed while the other keys still produced a catalog.
#[derive(Debug, Serialize)]
pub struct KeySyncError {
    /// 1-based position among the provider's enabled first-address keys.
    pub key_index: usize,
    pub message: String,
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
    let status_error = match &result {
        Ok(outcome) if !outcome.key_errors.is_empty() => Some(format!(
            "synced from {} of {} keys; {} failed discovery",
            outcome.keys_checked - outcome.key_errors.len(),
            outcome.keys_checked,
            outcome
                .key_errors
                .iter()
                .map(|error| format!("key {}", error.key_index))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        Ok(_) => None,
        Err(_) => Some("model discovery failed".into()),
    };
    state
        .store
        .finish_provider_model_sync(provider_id, status_error.as_deref())
        .await?;
    let mut result = result?;
    result.last_error = status_error;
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
        last_error: None,
    })
}
