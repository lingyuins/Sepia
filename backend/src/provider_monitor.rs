use crate::{Provider, server::AppState, store::ProviderMonitor};
use chrono::Utc;
use serde_json::Value;
use std::{collections::HashMap, time::Duration};

fn setting_u64(settings: &HashMap<String, Value>, key: &str) -> Option<u64> {
    settings.get(key).and_then(Value::as_u64)
}

fn exempt_status_codes(settings: &HashMap<String, Value>) -> Vec<u16> {
    settings
        .get("provider_monitor_exempt_status_codes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .filter_map(|code| u16::try_from(code).ok())
        .collect()
}

fn is_exempt_status_code(status_code: Option<u16>, exempt_codes: &[u16]) -> bool {
    status_code.is_some_and(|code| exempt_codes.contains(&code))
}

fn monitor_outcome_succeeded(ok: bool, status_code: Option<u16>, exempt_codes: &[u16]) -> bool {
    ok || is_exempt_status_code(status_code, exempt_codes)
}

fn is_due(monitor: &ProviderMonitor, interval_seconds: i64) -> bool {
    let Some(last_checked_at) = monitor.last_checked_at.as_deref() else {
        return true;
    };
    let Ok(last_checked_at) = chrono::DateTime::parse_from_rfc3339(last_checked_at) else {
        return true;
    };
    Utc::now()
        .signed_duration_since(last_checked_at.with_timezone(&Utc))
        .num_seconds()
        >= interval_seconds
}

async fn check_provider(
    state: &AppState,
    provider: Provider,
    monitor: ProviderMonitor,
    timeout_seconds: i64,
    exempt_codes: &[u16],
) -> Result<bool, String> {
    let keys = state.store.provider_keys(provider.id).await?;
    let addresses = state.store.provider_endpoints(provider.id).await?;
    let model = match provider.models.iter().find(|model| {
        keys.iter().any(|key| {
            key.models
                .as_ref()
                .is_none_or(|models| models.iter().any(|item| item == *model))
        })
    }) {
        Some(model) => model.clone(),
        None => {
            let (_, changed) = state
                .store
                .record_provider_monitor_check_with_thresholds(
                    provider.id,
                    false,
                    None,
                    Some("provider has no model served by an enabled key"),
                    monitor.failure_threshold,
                    monitor.recovery_threshold,
                )
                .await?;
            return Ok(changed);
        }
    };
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
            Duration::from_secs(timeout_seconds as u64),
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
            Ok(outcome)
                if monitor_outcome_succeeded(outcome.ok, outcome.status_code, exempt_codes) =>
            {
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
                    timeout_seconds
                ));
            }
        }
    }
    let ok = last_error.is_none();
    let (_, changed) = state
        .store
        .record_provider_monitor_check_with_thresholds(
            provider.id,
            ok,
            last_latency,
            last_error.as_deref(),
            monitor.failure_threshold,
            monitor.recovery_threshold,
        )
        .await?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::monitor_outcome_succeeded;

    #[test]
    fn only_success_or_exempt_reached_http_statuses_keep_provider_online() {
        let exempt = [401_u16, 403_u16];
        assert!(monitor_outcome_succeeded(true, None, &exempt));
        assert!(monitor_outcome_succeeded(false, Some(401), &exempt));
        assert!(!monitor_outcome_succeeded(false, Some(500), &exempt));
        assert!(!monitor_outcome_succeeded(false, None, &exempt));
    }
}

pub fn spawn(state: AppState) {
    tokio::spawn(async move {
        loop {
            let settings = match state.store.settings().await {
                Ok(settings) => settings,
                Err(message) => {
                    eprintln!("provider monitor settings read failed: {message}");
                    HashMap::new()
                }
            };
            let exempt_codes = exempt_status_codes(&settings);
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
            for mut monitor in monitors.into_iter().filter(|monitor| {
                let interval = setting_u64(&settings, "provider_monitor_interval_seconds")
                    .map_or(monitor.interval_seconds, |value| value as i64);
                monitor.enabled && is_due(monitor, interval)
            }) {
                monitor.interval_seconds =
                    setting_u64(&settings, "provider_monitor_interval_seconds")
                        .map_or(monitor.interval_seconds, |value| value as i64);
                monitor.timeout_seconds =
                    setting_u64(&settings, "provider_monitor_timeout_seconds")
                        .map_or(monitor.timeout_seconds, |value| value as i64);
                monitor.failure_threshold =
                    setting_u64(&settings, "provider_monitor_failure_threshold")
                        .map_or(monitor.failure_threshold, |value| value as i64);
                monitor.recovery_threshold =
                    setting_u64(&settings, "provider_monitor_recovery_threshold")
                        .map_or(monitor.recovery_threshold, |value| value as i64);
                let provider = match state.store.provider(monitor.provider_id).await {
                    Ok(provider) if provider.enabled => provider,
                    Ok(_) => continue,
                    Err(message) => {
                        eprintln!("provider monitor provider read failed: {message}");
                        continue;
                    }
                };
                checked = true;
                let timeout = monitor.timeout_seconds;
                match check_provider(&state, provider, monitor, timeout, &exempt_codes).await {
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
