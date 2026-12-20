use crate::{Provider, server::AppState, store::ProviderMonitor};
use chrono::Utc;
use std::time::Duration;

fn is_due(monitor: &ProviderMonitor) -> bool {
    let Some(last_checked_at) = monitor.last_checked_at.as_deref() else {
        return true;
    };
    let Ok(last_checked_at) = chrono::DateTime::parse_from_rfc3339(last_checked_at) else {
        return true;
    };
    Utc::now()
        .signed_duration_since(last_checked_at.with_timezone(&Utc))
        .num_seconds()
        >= monitor.interval_seconds
}

async fn check_provider(
    state: &AppState,
    provider: Provider,
    monitor: ProviderMonitor,
) -> Result<bool, String> {
    let keys = state.store.provider_keys(provider.id).await?;
    let addresses = state.store.provider_endpoints(provider.id).await?;
    let model = provider
        .models
        .iter()
        .find(|model| {
            keys.iter().any(|key| {
                key.models
                    .as_ref()
                    .is_none_or(|models| models.iter().any(|item| item == *model))
            })
        })
        .ok_or_else(|| "provider has no model served by an enabled key".to_string())?
        .clone();
    let mut last_error = Some("no usable provider address".to_string());
    let mut last_latency = None;
    for (index, address) in addresses.iter().enumerate() {
        let Some(key) = keys.iter().find(|key| {
            key.endpoint_id.map_or(index == 0, |id| id == address.id)
                && key
                    .models
                    .as_ref()
                    .is_none_or(|models| models.iter().any(|item| item == &model))
        }) else {
            continue;
        };
        let secret = state
            .store
            .upstream_key_by_id(provider.id, key.id, &state.keys)
            .await?;
        let target = Provider {
            endpoint: address.endpoint.clone(),
            ..provider.clone()
        };
        let legs = crate::server::candidate_protocols(
            &target,
            &crate::server::InboundProtocol::Provider(crate::protocol::Protocol::OpenAI),
        );
        let probe = tokio::time::timeout(
            Duration::from_secs(monitor.timeout_seconds as u64),
            crate::probe::probe_model_for(
                state,
                &target,
                &secret,
                &model,
                &legs,
                &crate::rewrite::RewriteConfig::default(),
            ),
        )
        .await;
        match probe {
            Ok(outcome) if outcome.ok => {
                last_latency = Some(outcome.latency_ms);
                last_error = None;
                break;
            }
            Ok(outcome) => {
                last_latency = Some(outcome.latency_ms);
                last_error = outcome.error;
            }
            Err(_) => {
                last_latency = None;
                last_error = Some(format!(
                    "provider monitor timed out after {} seconds",
                    monitor.timeout_seconds
                ));
            }
        }
    }
    let ok = last_error.is_none();
    let (_, changed) = state
        .store
        .record_provider_monitor_check(provider.id, ok, last_latency, last_error.as_deref())
        .await?;
    Ok(changed)
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            let monitors = match state.store.provider_monitors().await {
                Ok(monitors) => monitors,
                Err(message) => {
                    eprintln!("provider monitor read failed: {message}");
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            let mut checked = false;
            let mut changed = false;
            for monitor in monitors
                .into_iter()
                .filter(|monitor| monitor.enabled && is_due(monitor))
            {
                let provider = match state.store.provider(monitor.provider_id).await {
                    Ok(provider) if provider.enabled => provider,
                    Ok(_) => continue,
                    Err(message) => {
                        eprintln!("provider monitor provider read failed: {message}");
                        continue;
                    }
                };
                checked = true;
                match check_provider(&state, provider, monitor).await {
                    Ok(status_changed) => changed |= status_changed,
                    Err(message) => eprintln!("provider monitor check failed: {message}"),
                }
            }
            if checked {
                if changed {
                    if let Err(message) = state.snapshots.refresh(&state.store).await {
                        eprintln!("provider monitor snapshot refresh failed: {message}");
                    }
                    state.events.publish(&["providers", "routes"]);
                } else {
                    state.events.publish(&["providers"]);
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    });
}
