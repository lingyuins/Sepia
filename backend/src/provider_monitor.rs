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

fn http_status_succeeded(status_code: u16, exempt_codes: &[u16]) -> bool {
    (100..400).contains(&status_code) || exempt_codes.contains(&status_code)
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

pub async fn check_provider(
    state: &AppState,
    provider: Provider,
    monitor: ProviderMonitor,
    timeout_seconds: i64,
    exempt_codes: &[u16],
) -> Result<bool, String> {
    let addresses = state.store.provider_endpoints(provider.id).await?;
    let endpoints: Vec<String> = if addresses.is_empty() {
        vec![provider.endpoint.clone()]
    } else {
        addresses
            .into_iter()
            .map(|address| address.endpoint)
            .collect()
    };
    let mut last_error = Some("no usable HTTP(S) provider address".to_string());
    let mut last_latency = None;
    for endpoint in endpoints {
        // Availability is a property of the host, not of one API route: strip
        // the trailing protocol version segment exactly like inference's
        // `api_base` and GET the base address, so gateways that answer 404 on
        // a bare `/v1` are not marked offline while they serve requests.
        let base =
            crate::relay::api_base(endpoint.trim(), crate::relay::outbound_protocol(&provider));
        let parsed = match reqwest::Url::parse(&base) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => url,
            _ => {
                last_error = Some("provider monitor requires an HTTP(S) endpoint".into());
                continue;
            }
        };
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
        let started = std::time::Instant::now();
        let mut request = selection
            .client
            .get(parsed)
            .timeout(Duration::from_secs(timeout_seconds as u64));
        for (name, value) in crate::rewrite::header_pairs(&provider.rewrite) {
            request = request.header(name, value);
        }
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                let latency = started.elapsed().as_millis() as i64;
                let message = error.to_string();
                state
                    .proxies
                    .record(&state.store, &selection, false, latency, &message)
                    .await;
                last_latency = Some(latency);
                last_error = Some(message);
                continue;
            }
        };
        let latency = started.elapsed().as_millis() as i64;
        let status_code = response.status().as_u16();
        let ok = http_status_succeeded(status_code, exempt_codes);
        let error = (!ok).then(|| format!("provider endpoint returned HTTP {status_code}"));
        state
            .proxies
            .record(
                &state.store,
                &selection,
                true,
                latency,
                error.as_deref().unwrap_or_default(),
            )
            .await;
        last_latency = Some(latency);
        if ok {
            last_error = None;
            break;
        }
        last_error = error;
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

#[cfg(test)]
mod tests {
    use super::http_status_succeeded;

    #[test]
    fn only_non_error_or_exempt_http_statuses_keep_provider_online() {
        let exempt = [401_u16, 403_u16];
        assert!(http_status_succeeded(200, &exempt));
        assert!(http_status_succeeded(302, &exempt));
        assert!(http_status_succeeded(401, &exempt));
        assert!(!http_status_succeeded(401, &[]));
        assert!(!http_status_succeeded(500, &exempt));
    }
}
