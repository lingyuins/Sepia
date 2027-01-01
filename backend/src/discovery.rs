use crate::{Provider, protocol::Protocol};
use serde_json::Value;
use std::collections::HashSet;

const MAX_DISCOVERY_PAGES: usize = 1000;

/// Catalog discovery through one caller-selected proxy. Returns the models
/// plus `proxy_health`: Some(true) when the proxy forwarded (any reached
/// response), Some(false) for a connect-level fault or 407, None for neutral
/// outcomes (timeout/decode errors) — the same convention as probe.rs.
pub async fn discover_models(
    client: &reqwest::Client,
    provider: &Provider,
    secret: &str,
    traffic: &crate::traffic::TrafficMeter,
) -> (Result<Vec<String>, String>, Option<bool>) {
    let protocol = crate::relay::outbound_protocol(provider);
    let url = format!(
        "{}/{}",
        crate::relay::api_base(&provider.endpoint, protocol),
        match protocol {
            Protocol::OpenAI | Protocol::OpenAIResponses | Protocol::Anthropic => "v1/models",
            Protocol::Gemini => "v1beta/models",
        }
    );
    let mut proxy_health: Option<bool> = None;
    let mut models: Vec<String> = Vec::new();
    let mut seen_models: HashSet<String> = HashSet::new();
    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut page = 0usize;
    let result = async {
        loop {
            page += 1;
            if page > MAX_DISCOVERY_PAGES {
                return Err("provider model pagination exceeded the page limit".to_string());
            }
            let mut request = client.get(&url);
            if let Some(cursor) = cursor.as_deref() {
                match protocol {
                    Protocol::Anthropic => {
                        request = request.query(&[("after_id", cursor)]);
                    }
                    Protocol::Gemini => {
                        request = request.query(&[("pageToken", cursor)]);
                    }
                    Protocol::OpenAI | Protocol::OpenAIResponses => {}
                }
            }
            // Configured static headers (e.g. User-Agent/Origin/Referer) apply
            // to catalog discovery too; auth headers are added last and win.
            for (name, value) in crate::rewrite::header_pairs(&provider.rewrite) {
                request = request.header(name.as_str(), value.as_str());
            }
            let request = match protocol {
                Protocol::OpenAI | Protocol::OpenAIResponses => request.bearer_auth(secret),
                Protocol::Anthropic => request
                    .header("x-api-key", secret)
                    .header("anthropic-version", "2023-06-01"),
                Protocol::Gemini => request.header("x-goog-api-key", secret),
            };
            let response = request
                .timeout(std::time::Duration::from_secs(10))
                .send()
                .await;
            // A connection-level fault or a 407 is proxy-attributable; a
            // timeout means the proxy already forwarded and must not damage a
            // healthy entry.
            let response = match response {
                Ok(response) => {
                    if response.status().as_u16() == 407 {
                        proxy_health = Some(false);
                    } else if proxy_health.is_none() {
                        proxy_health = Some(true);
                    }
                    response
                }
                Err(error) => {
                    if error.is_connect() {
                        proxy_health = Some(false);
                    }
                    return Err("provider connection failed".to_string());
                }
            };
            if !response.status().is_success() {
                let status = response.status();
                let detail_bytes = response.bytes().await.unwrap_or_default();
                traffic.record_system(
                    crate::traffic::Direction::FromUpstream,
                    detail_bytes.len() as u64,
                );
                let detail = String::from_utf8_lossy(&detail_bytes);
                let message = serde_json::from_str::<Value>(&detail)
                    .ok()
                    .and_then(|body| {
                        body.get("message")
                            .or_else(|| body.get("error"))
                            .and_then(|value| {
                                value
                                    .as_str()
                                    .or_else(|| value.get("message").and_then(Value::as_str))
                            })
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| detail.chars().take(300).collect());
                return Err(if message.trim().is_empty() {
                    format!("provider returned HTTP {status}")
                } else {
                    format!("provider returned HTTP {status}: {message}")
                });
            }
            let body = response
                .bytes()
                .await
                .map_err(|_| "invalid provider model list".to_string())?;
            traffic.record_system(crate::traffic::Direction::FromUpstream, body.len() as u64);
            let value: Value = serde_json::from_slice(&body)
                .map_err(|_| "invalid provider model list".to_string())?;
            let entries = value
                .get("data")
                .or_else(|| value.get("models"))
                .and_then(Value::as_array)
                .ok_or("provider model list missing".to_string())?;
            for model in entries {
                let Some(name) = model
                    .get("id")
                    .or_else(|| model.get("name"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                let name = match protocol {
                    Protocol::Gemini => name.strip_prefix("models/").unwrap_or(name),
                    Protocol::OpenAI | Protocol::OpenAIResponses | Protocol::Anthropic => name,
                }
                .to_string();
                if seen_models.insert(name.clone()) {
                    models.push(name);
                }
            }
            let next = match protocol {
                Protocol::Anthropic => {
                    let has_more = match value.get("has_more") {
                        None | Some(Value::Null) => false,
                        Some(Value::Bool(flag)) => *flag,
                        Some(_) => {
                            return Err("invalid Anthropic pagination state".to_string());
                        }
                    };
                    if !has_more {
                        None
                    } else {
                        let next = value
                            .get("last_id")
                            .and_then(Value::as_str)
                            .filter(|id| !id.is_empty())
                            .ok_or("Anthropic pagination response is missing last_id")?;
                        if !seen_cursors.insert(next.to_string()) {
                            return Err("Anthropic pagination cursor repeated".to_string());
                        }
                        Some(next.to_string())
                    }
                }
                Protocol::Gemini => match value.get("nextPageToken") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(token)) if token.is_empty() => None,
                    Some(Value::String(token)) => {
                        if !seen_cursors.insert(token.clone()) {
                            return Err("Gemini pagination token repeated".to_string());
                        }
                        Some(token.clone())
                    }
                    Some(_) => return Err("invalid Gemini pagination token".to_string()),
                },
                Protocol::OpenAI | Protocol::OpenAIResponses => None,
            };
            match next {
                Some(next) => cursor = Some(next),
                None => break,
            }
        }
        if models.is_empty() {
            return Err("provider returned no models".into());
        }
        Ok(models)
    }
    .await;
    (result, proxy_health)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ProviderProtocol;
    use axum::{Json, Router, routing::get};
    use serde_json::json;

    #[tokio::test]
    async fn only_gemini_strips_the_models_prefix() {
        let catalog = Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"models/alpha"},{"id":"alpha"}]})) }),
            )
            .route(
                "/v1beta/models",
                get(|| async { Json(json!({"models":[{"name":"models/gemini-one"}]})) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(axum::serve(listener, catalog).into_future());

        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let mut provider = Provider {
            id: 1,
            name: "test".into(),
            protocol: ProviderProtocol::Gemini,
            endpoint: format!("http://{address}"),
            models: vec![],
            key_count: 1,
            group_id: "official".into(),
            enabled: true,
            plugin_id: None,
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        let (result, _) = discover_models(
            &client,
            &provider,
            "secret",
            &crate::traffic::TrafficMeter::new(),
        )
        .await;
        assert_eq!(result.unwrap(), ["gemini-one"]);

        for protocol in [
            ProviderProtocol::OpenAI,
            ProviderProtocol::OpenAIResponses,
            ProviderProtocol::Anthropic,
        ] {
            provider.protocol = protocol;
            let (result, _) = discover_models(
                &client,
                &provider,
                "secret",
                &crate::traffic::TrafficMeter::new(),
            )
            .await;
            assert_eq!(result.unwrap(), ["models/alpha", "alpha"], "{protocol:?}");
        }
    }
}
