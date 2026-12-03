use crate::{Provider, protocol::Protocol};
use serde_json::Value;

/// Catalog discovery through one caller-selected proxy. Returns the models
/// plus `proxy_health`: Some(true) when the proxy forwarded (any reached
/// response), Some(false) for a connect-level fault or 407, None for neutral
/// outcomes (timeout/decode errors) — the same convention as probe.rs.
pub async fn discover_models(
    client: &reqwest::Client,
    provider: &Provider,
    secret: &str,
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
    let proxy_health;
    let mut request = client.get(url);
    // Configured static headers (e.g. User-Agent/Origin/Referer) apply to
    // catalog discovery too; auth headers are added last and win.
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
    // A connection-level fault or a 407 is proxy-attributable; a timeout
    // means the proxy already forwarded and must not damage a healthy entry.
    let response = match response {
        Ok(response) => {
            proxy_health = Some(response.status().as_u16() != 407);
            response
        }
        Err(error) => {
            proxy_health = error.is_connect().then_some(false);
            return (Err("provider connection failed".to_string()), proxy_health);
        }
    };
    let result = async {
        if !response.status().is_success() {
            let status = response.status();
            let detail = response.text().await.unwrap_or_default();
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
        let value: Value = response
            .json()
            .await
            .map_err(|_| "invalid provider model list".to_string())?;
        let models = value
            .get("data")
            .or_else(|| value.get("models"))
            .and_then(Value::as_array)
            .ok_or("provider model list missing".to_string())?
            .iter()
            .filter_map(|model| {
                model
                    .get("id")
                    .or_else(|| model.get("name"))
                    .and_then(Value::as_str)
                    .map(|name| name.strip_prefix("models/").unwrap_or(name).to_string())
            })
            .collect::<Vec<_>>();
        if models.is_empty() {
            return Err("provider returned no models".into());
        }
        Ok(models)
    }
    .await;
    (result, proxy_health)
}
