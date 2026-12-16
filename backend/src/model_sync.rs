use std::collections::HashSet;

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct ModelSyncResult {
    pub added_models: usize,
    pub removed_models: usize,
    pub added_candidates: usize,
    pub removed_candidates: usize,
    pub models: Vec<String>,
}

/// Discover one provider's current catalog from every saved key on its first
/// address, then merge the results and repair matching route candidates.
pub async fn sync_provider(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<ModelSyncResult, String> {
    state.store.begin_provider_model_sync(provider_id).await?;
    let result = discover_and_apply(state, provider_id).await;
    let status_error = result.as_ref().err().map(|_| "model discovery failed");
    let status_result = state
        .store
        .finish_provider_model_sync(provider_id, status_error)
        .await;
    status_result?;
    if result.is_ok()
        && let Err(message) = state.snapshots.refresh(&state.store).await
    {
        eprintln!("provider model sync saved but snapshot refresh failed: {message}");
        state.events.publish(&["providers", "routes"]);
        return Err("models were saved but the runtime snapshot could not be refreshed".into());
    }
    state.events.publish(&["providers", "routes"]);
    result
}

async fn discover_and_apply(
    state: &crate::server::AppState,
    provider_id: i64,
) -> Result<ModelSyncResult, String> {
    let mut provider = state.store.provider(provider_id).await?;
    if let Some(endpoint) = state.store.provider_endpoints(provider_id).await?.first() {
        provider.endpoint.clone_from(&endpoint.endpoint);
    }
    if provider.endpoint.trim().is_empty() && provider.plugin_id.is_none() {
        return Err("provider has no discovery endpoint".into());
    }
    let credentials = state
        .store
        .provider_discovery_credentials(provider_id, &state.keys)
        .await?;
    if credentials.is_empty() {
        return Err("provider has no enabled key on its first address".into());
    }
    let mut seen_keys = HashSet::new();
    let mut models = Vec::new();
    let mut first_error = None;
    for (_, secret, _scope) in credentials {
        if !seen_keys.insert(secret.clone()) {
            continue;
        }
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
            crate::plugin::provider_models(state, &provider, &secret, &selection).await
        } else {
            crate::discovery::discover_models(&selection.client, &provider, &secret).await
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
                first_error.get_or_insert(message);
            }
        }
    }
    if let Some(message) = first_error {
        return Err(message);
    }
    if models.is_empty() {
        return Err("provider returned no models".into());
    }
    let (added_models, removed_models, added_candidates, removed_candidates) = state
        .store
        .apply_discovered_provider_models(provider_id, &models)
        .await?;
    let models = state.store.provider(provider_id).await?.models;
    Ok(ModelSyncResult {
        added_models,
        removed_models,
        added_candidates,
        removed_candidates,
        models,
    })
}
