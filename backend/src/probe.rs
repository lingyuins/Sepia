//! Real upstream availability probes for route tests and provider-key tests.
//! A probe sends one minimal non-streaming chat request per endpoint leg and
//! reports the decoded outcome; it never writes request-log records.
use crate::{
    Provider,
    protocol::{ChatRequest, FinishReason, Message, Protocol, Role},
};
use std::time::Instant;

pub struct ProbeOutcome {
    pub ok: bool,
    pub latency_ms: i64,
    pub endpoint: &'static str,
    pub error: Option<String>,
    /// HTTP status for a reached non-success response. Monitor exemptions only
    /// apply to this field, never to transport failures or timeouts.
    pub status_code: Option<u16>,
    pub reply: Option<String>,
    /// Complete decoded text for internal diagnostic consumers. The public JSON
    /// projection keeps `reply` capped for the existing probe UI.
    pub full_reply: Option<String>,
    /// Time after the full non-streaming JSON body was decoded. `latency_ms`
    /// remains the response-header time used by the existing probe contract.
    pub response_ms: Option<i64>,
    /// The upstream ended this response because its output budget was reached.
    pub truncated: bool,
    /// Effective upstream model after built-in parameter rewriting (the model
    /// actually sent to the upstream, which may differ from the candidate).
    pub effective_model: String,
    /// Static rewrite headers applied to this probe, masked for display.
    pub headers: Vec<(String, String)>,
    /// Whether this outcome reflects on the proxy entry: a success (or any
    /// response that reached us) clears the streak, a connection-level failure
    /// or 407 counts against it, and a timeout/decode error is neutral.
    pub proxy_health: Option<bool>,
}

fn failure(started: Instant, endpoint: &'static str, error: String) -> ProbeOutcome {
    ProbeOutcome {
        ok: false,
        latency_ms: started.elapsed().as_millis() as i64,
        endpoint,
        error: Some(error),
        status_code: None,
        reply: None,
        full_reply: None,
        response_ms: None,
        truncated: false,
        effective_model: String::new(),
        headers: Vec::new(),
        proxy_health: None,
    }
}

/// Mask a header value for probe display: keep a short prefix, redact the rest.
fn mask_header_value(value: &str) -> String {
    if value.chars().count() <= 4 {
        return "••••".into();
    }
    let prefix: String = value.chars().take(4).collect();
    format!("{prefix}…")
}

fn masked_headers(config: &crate::rewrite::RewriteConfig) -> Vec<(String, String)> {
    crate::rewrite::header_pairs(config)
        .into_iter()
        .map(|(name, value)| (name, mask_header_value(&value)))
        .collect()
}

fn upstream_detail(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .or_else(|| value.get("error"))
                .and_then(|error| {
                    error
                        .as_str()
                        .or_else(|| error.get("message").and_then(serde_json::Value::as_str))
                })
                .map(str::to_owned)
        })
        .unwrap_or_else(|| body.chars().take(200).collect())
}

struct ProbeSpec<'a> {
    model: &'a str,
    legs: &'a [Protocol],
    prompt: &'a str,
    /// A diagnostic probe that needs the model's whole answer (a fingerprint
    /// challenge): the reply is kept in full and the output budget follows
    /// `full_reply_output_budget` instead of the short route-test budget.
    keep_full_reply: bool,
    /// Explicit output cap on every leg (context probing sends 1: the input
    /// is what is measured, output tokens are pure cost). `None` keeps the
    /// short route-test budget, or the full-reply budget above.
    max_output_tokens: Option<u32>,
    /// Outbound time budgets of this probe; `None` uses the gateway's
    /// configured first-byte and stream-idle settings.
    budget: Option<crate::relay::Timeouts>,
}

/// Output budget of a full-reply probe for one outbound protocol, matching
/// the lmfpd reference request. Messages requires an explicit `max_tokens`
/// (8192 there as here); Chat Completions, Responses and Gemini send none, so
/// the model's own limit is the only bound and a reasoning model can finish
/// thinking before it writes the visible answer. A 2048-token cap cut those
/// challenges off (`length`) and skipped fingerprint scoring.
fn full_reply_output_budget(protocol: Protocol) -> Option<u32> {
    (protocol == Protocol::Anthropic).then_some(8192)
}

/// The request a probe sends on one leg: the shared request, with the
/// full-reply budget that this leg's protocol needs.
fn leg_request(request: &ChatRequest, spec: &ProbeSpec<'_>, protocol: Protocol) -> ChatRequest {
    let mut leg = request.clone();
    if spec.keep_full_reply {
        leg.max_tokens = full_reply_output_budget(protocol);
    }
    leg
}

/// Selection failure when no enabled key of any address serves the model.
/// Management handlers match this constant to answer 400 (a configuration
/// problem) instead of 502 — never duplicate the string literal.
pub const NO_KEY_SERVES_MODEL: &str = "no key serves this model";

/// Route probes select an address and an enabled, model-scoped key together.
/// Both management transports use this entry so a key is never sent to another
/// address merely because it belongs to the same unified provider.
async fn select_probe_target(
    state: &crate::server::AppState,
    provider: &Provider,
    model: &str,
) -> Result<(Provider, String), String> {
    let addresses = state.store.provider_endpoints(provider.id).await?;
    let keys = state.store.provider_keys(provider.id).await?;
    let (address, key) = addresses
        .iter()
        .enumerate()
        .find_map(|(index, address)| {
            keys.iter()
                .find(|key| {
                    key.endpoint_id.map_or(index == 0, |id| id == address.id)
                        && key
                            .models
                            .as_ref()
                            .is_none_or(|models| models.iter().any(|item| item == model))
                })
                .map(|key| (address, key))
        })
        .ok_or(NO_KEY_SERVES_MODEL)?;
    let secret = state
        .store
        .upstream_key_by_id(provider.id, key.id, &state.keys)
        .await?;
    Ok((
        Provider {
            endpoint: address.endpoint.clone(),
            ..provider.clone()
        },
        secret,
    ))
}

pub async fn probe_route_candidate(
    state: &crate::server::AppState,
    provider: &Provider,
    model: &str,
    route_rewrite: &crate::rewrite::RewriteConfig,
) -> Result<ProbeOutcome, String> {
    let (target, secret) = select_probe_target(state, provider, model).await?;
    let legs = crate::server::candidate_protocols(
        &target,
        &crate::server::InboundProtocol::Provider(Protocol::OpenAI),
    );
    Ok(probe_model_for(state, &target, &secret, model, &legs, route_rewrite).await)
}

/// Run one arbitrary prompt through the same provider selection and outbound
/// protocol path as a real inference probe. It deliberately avoids logging and
/// quota admission because fingerprint challenges are diagnostic probes.
pub async fn probe_prompt_for(
    state: &crate::server::AppState,
    provider: &Provider,
    model: &str,
    prompt: &str,
) -> Result<ProbeOutcome, String> {
    let (target, secret) = select_probe_target(state, provider, model).await?;
    let legs = crate::server::candidate_protocols(
        &target,
        &crate::server::InboundProtocol::Provider(Protocol::OpenAI),
    );
    let snapshot = state.snapshots.get();
    // A challenge answer is ~300 numbers long, and a reasoning model thinks
    // first; the gateway's first-byte budget (a total timeout for a
    // non-streaming body) is sized for an interactive reply. Fingerprint
    // probes get their own longer total budget, never a shorter one.
    let spec = ProbeSpec {
        model,
        legs: &legs,
        prompt,
        keep_full_reply: true,
        max_output_tokens: None,
        budget: Some(crate::relay::Timeouts {
            first_byte_seconds: snapshot
                .first_byte_timeout_seconds
                .max(crate::fingerprint::CHALLENGE_TIMEOUT_SECONDS),
            stream_idle_seconds: snapshot.stream_idle_timeout_seconds,
        }),
    };
    Ok(probe_model_for_prompt(
        state,
        &target,
        &secret,
        &spec,
        &crate::rewrite::RewriteConfig::default(),
    )
    .await)
}

/// Run one filler prompt through the same provider selection, rewrite chain
/// and outbound protocol path as a fingerprint challenge, but capped at one
/// output token: context probing measures the INPUT window, so a reasoning
/// model must not spend a full reply's output budget. An explicit `key_id`
/// selects that saved key and its owning address; `None` takes the first
/// enabled key that serves the model, like a fingerprint challenge. Like
/// every probe it never writes request-log or quota records.
pub async fn probe_context_for(
    state: &crate::server::AppState,
    provider: &Provider,
    model: &str,
    prompt: &str,
    key_id: Option<i64>,
) -> Result<ProbeOutcome, String> {
    let (target, secret) = select_context_target(state, provider, model, key_id).await?;
    let legs = crate::server::candidate_protocols(
        &target,
        &crate::server::InboundProtocol::Provider(Protocol::OpenAI),
    );
    let snapshot = state.snapshots.get();
    let spec = ProbeSpec {
        model,
        legs: &legs,
        prompt,
        keep_full_reply: false,
        max_output_tokens: Some(1),
        // An oversized input takes the upstream a while to prefill; reuse the
        // fingerprint's long total budget, never a shorter one.
        budget: Some(crate::relay::Timeouts {
            first_byte_seconds: snapshot
                .first_byte_timeout_seconds
                .max(crate::fingerprint::CHALLENGE_TIMEOUT_SECONDS),
            stream_idle_seconds: snapshot.stream_idle_timeout_seconds,
        }),
    };
    Ok(probe_model_for_prompt(
        state,
        &target,
        &secret,
        &spec,
        &crate::rewrite::RewriteConfig::default(),
    )
    .await)
}

/// Context-probe target selection: the shared first-key selection, or the
/// explicitly requested saved key on its own address. The management handler
/// validates key ownership synchronously; a key removed mid-job fails here.
async fn select_context_target(
    state: &crate::server::AppState,
    provider: &Provider,
    model: &str,
    key_id: Option<i64>,
) -> Result<(Provider, String), String> {
    let Some(key_id) = key_id else {
        return select_probe_target(state, provider, model).await;
    };
    let addresses = state.store.provider_endpoints(provider.id).await?;
    let keys = state.store.provider_keys(provider.id).await?;
    let key = keys
        .iter()
        .find(|key| key.id == key_id)
        .ok_or_else(|| "provider key not found".to_string())?;
    if key
        .models
        .as_ref()
        .is_some_and(|models| !models.iter().any(|item| item == model))
    {
        return Err(NO_KEY_SERVES_MODEL.to_string());
    }
    let address = match key.endpoint_id {
        Some(id) => addresses.iter().find(|address| address.id == id),
        None => addresses.first(),
    }
    .ok_or_else(|| NO_KEY_SERVES_MODEL.to_string())?;
    let secret = state
        .store
        .upstream_key_by_id(provider.id, key.id, &state.keys)
        .await?;
    Ok((
        Provider {
            endpoint: address.endpoint.clone(),
            ..provider.clone()
        },
        secret,
    ))
}

/// Probe entry that routes plugin-backed providers through the plugin fetch
/// hook so route tests exercise the same path as inference.
pub async fn probe_model_for(
    state: &crate::server::AppState,
    provider: &Provider,
    secret: &str,
    model: &str,
    legs: &[Protocol],
    route_rewrite: &crate::rewrite::RewriteConfig,
) -> ProbeOutcome {
    let spec = ProbeSpec {
        model,
        legs,
        prompt: "ping",
        keep_full_reply: false,
        max_output_tokens: None,
        budget: None,
    };
    probe_model_for_prompt(state, provider, secret, &spec, route_rewrite).await
}

async fn probe_model_for_prompt(
    state: &crate::server::AppState,
    provider: &Provider,
    secret: &str,
    spec: &ProbeSpec<'_>,
    route_rewrite: &crate::rewrite::RewriteConfig,
) -> ProbeOutcome {
    let rewrite = crate::rewrite::merge(&provider.rewrite, route_rewrite);
    let headers = masked_headers(&rewrite);
    let snapshot = state.snapshots.get();
    let timeouts = spec.budget.unwrap_or(crate::relay::Timeouts {
        first_byte_seconds: snapshot.first_byte_timeout_seconds,
        stream_idle_seconds: snapshot.stream_idle_timeout_seconds,
    });
    if provider.plugin_id.is_none() {
        // Probes share the inference outbound path, including the proxy pool.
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
        let mut outcome = probe_model_with_prompt(
            &selection.client,
            provider,
            secret,
            spec,
            timeouts,
            &rewrite,
        )
        .await;
        if let Some(proxy_ok) = outcome.proxy_health {
            state
                .proxies
                .record(
                    &state.store,
                    &selection,
                    proxy_ok,
                    outcome.latency_ms,
                    &outcome.error.clone().unwrap_or_default(),
                )
                .await;
        }
        outcome.headers = headers;
        return outcome;
    }
    // Plugin-backed providers select their proxy ONCE here; provider_fetch
    // reuses this client so the recorded entry is the one actually used.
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
    let mut request = ChatRequest {
        model: spec.model.to_string(),
        messages: vec![Message::new(Role::User, spec.prompt)],
        max_tokens: spec
            .max_output_tokens
            .or((!spec.keep_full_reply).then_some(512)),
        ..Default::default()
    };
    crate::rewrite::apply_prompt(&mut request, &rewrite.prompt_replace);
    let mut outcome: Option<ProbeOutcome> = None;
    'legs: for protocol in spec.legs {
        let endpoint = crate::relay::endpoint_label(*protocol);
        let started = Instant::now();
        // Gemini carries the model in the URL path, so `model` rules rewrite the
        // string itself; every other protocol rewrites the encoded body field.
        let gemini_model = (*protocol == Protocol::Gemini)
            .then(|| crate::rewrite::effective_model_for(spec.model, &rewrite));
        let encode_model = gemini_model.as_deref().unwrap_or(spec.model);
        let leg = leg_request(&request, spec, *protocol);
        let mut encoded = match crate::protocol::encode_request(*protocol, &leg, encode_model) {
            Ok(body) => body,
            Err(message) => {
                outcome = Some(failure(started, endpoint, message));
                continue;
            }
        };
        crate::rewrite::apply_params(&mut encoded, &rewrite, *protocol);
        let effective_model = match gemini_model {
            Some(rewritten) => rewritten,
            None => crate::rewrite::effective_model(&encoded, spec.model),
        };
        let response = match crate::plugin::provider_fetch(
            state,
            provider,
            secret,
            &leg,
            &effective_model,
            *protocol,
            &rewrite,
            &crate::rewrite::header_pairs(&rewrite),
            None,
            &selection,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                outcome = Some(failure(started, endpoint, error.message));
                continue;
            }
        };
        let latency_ms = started.elapsed().as_millis() as i64;
        let status = response.status();
        if !status.is_success() {
            let detail = upstream_detail(&response.text().await.unwrap_or_default());
            outcome = Some(ProbeOutcome {
                ok: false,
                latency_ms,
                endpoint,
                error: Some(format!("upstream HTTP {status} ({endpoint}): {detail}")),
                status_code: Some(status.as_u16()),
                reply: None,
                full_reply: None,
                response_ms: None,
                truncated: false,
                effective_model: effective_model.clone(),
                headers: headers.clone(),
                proxy_health: None,
            });
            // A synthetic plugin response is final, but says nothing about
            // proxy health; provider_fetch records only its actual host sends.
            break 'legs;
        }
        let value = match response.json::<serde_json::Value>().await {
            Ok(value) => value,
            Err(_) => {
                outcome = Some(failure(
                    started,
                    endpoint,
                    format!("invalid upstream JSON ({endpoint})"),
                ));
                continue;
            }
        };
        match crate::protocol::decode_response(*protocol, value) {
            Ok(decoded) => {
                let reply = decoded.text.chars().take(200).collect();
                let full_reply = spec
                    .keep_full_reply
                    .then(|| decoded.text.chars().take(64 * 1024).collect());
                outcome = Some(ProbeOutcome {
                    ok: true,
                    latency_ms,
                    endpoint,
                    error: None,
                    status_code: None,
                    reply: Some(reply),
                    full_reply,
                    response_ms: Some(started.elapsed().as_millis() as i64),
                    truncated: decoded.finish_reason == FinishReason::Length,
                    effective_model: effective_model.clone(),
                    headers: headers.clone(),
                    proxy_health: None,
                });
                break 'legs;
            }
            Err(message) => {
                outcome = Some(failure(started, endpoint, message));
            }
        }
    }
    outcome.unwrap_or_else(|| failure(Instant::now(), "plugin", "no probe leg".into()))
}

pub async fn probe_model(
    client: &reqwest::Client,
    provider: &Provider,
    secret: &str,
    model: &str,
    legs: &[Protocol],
    timeouts: crate::relay::Timeouts,
    rewrite: &crate::rewrite::RewriteConfig,
) -> ProbeOutcome {
    let spec = ProbeSpec {
        model,
        legs,
        prompt: "ping",
        keep_full_reply: false,
        max_output_tokens: None,
        budget: None,
    };
    probe_model_with_prompt(client, provider, secret, &spec, timeouts, rewrite).await
}

async fn probe_model_with_prompt(
    client: &reqwest::Client,
    provider: &Provider,
    secret: &str,
    spec: &ProbeSpec<'_>,
    timeouts: crate::relay::Timeouts,
    rewrite: &crate::rewrite::RewriteConfig,
) -> ProbeOutcome {
    // Reasoning models spend output tokens on hidden reasoning before any
    // visible content; a tiny budget makes them answer with empty content,
    // which strict upstream gateways reject as a failed channel. Give the
    // probe enough room to finish reasoning and emit a short reply.
    let mut request = ChatRequest {
        model: spec.model.to_string(),
        messages: vec![Message::new(Role::User, spec.prompt)],
        max_tokens: spec
            .max_output_tokens
            .or((!spec.keep_full_reply).then_some(512)),
        ..Default::default()
    };
    crate::rewrite::apply_prompt(&mut request, &rewrite.prompt_replace);
    let mut last: Option<ProbeOutcome> = None;
    for protocol in spec.legs {
        let endpoint = crate::relay::endpoint_label(*protocol);
        let started = Instant::now();
        // Same split as inference: Gemini rewrites its URL-path model, the rest
        // rewrite the encoded body field.
        let gemini_model = (*protocol == Protocol::Gemini)
            .then(|| crate::rewrite::effective_model_for(spec.model, rewrite));
        let encode_model = gemini_model.as_deref().unwrap_or(spec.model);
        let leg = leg_request(&request, spec, *protocol);
        let mut encoded = match crate::protocol::encode_request(*protocol, &leg, encode_model) {
            Ok(body) => body,
            Err(message) => {
                last = Some(failure(started, endpoint, message));
                continue;
            }
        };
        crate::rewrite::apply_params(&mut encoded, rewrite, *protocol);
        let effective_model = match gemini_model {
            Some(rewritten) => rewritten,
            None => crate::rewrite::effective_model(&encoded, spec.model),
        };
        let overrides = crate::relay::Overrides {
            body: Some(encoded),
            headers: crate::rewrite::header_pairs(rewrite),
        };
        let response = match crate::relay::call_with_overrides(
            client,
            provider,
            secret,
            &leg,
            &effective_model,
            *protocol,
            &overrides,
            timeouts,
        )
        .await
        {
            Ok((response, _sent_bytes)) => response,
            Err(error) => {
                let mut outcome = failure(started, endpoint, error.message);
                outcome.proxy_health = error.proxy_fault.then_some(false);
                last = Some(outcome);
                continue;
            }
        };
        let latency_ms = started.elapsed().as_millis() as i64;
        let status = response.status();
        if !status.is_success() {
            let detail = response.text().await.unwrap_or_default();
            let detail = upstream_detail(&detail);
            let message = if detail.trim().is_empty() {
                format!("upstream HTTP {status} ({endpoint})")
            } else {
                format!("upstream HTTP {status} ({endpoint}): {detail}")
            };
            last = Some(ProbeOutcome {
                ok: false,
                latency_ms,
                endpoint,
                error: Some(message),
                status_code: Some(status.as_u16()),
                reply: None,
                full_reply: None,
                response_ms: None,
                truncated: false,
                effective_model: effective_model.clone(),
                headers: Vec::new(),
                proxy_health: Some(status.as_u16() != 407),
            });
            // A missing endpoint may exist on the other leg of a universal
            // OpenAI provider; anything else is a real answer about this key.
            if matches!(status.as_u16(), 404 | 405 | 501) {
                continue;
            }
            return last.unwrap();
        }
        let value = match response.json::<serde_json::Value>().await {
            Ok(value) => value,
            Err(_) => {
                last = Some(failure(
                    started,
                    endpoint,
                    format!("invalid upstream JSON ({endpoint})"),
                ));
                continue;
            }
        };
        match crate::protocol::decode_response(*protocol, value) {
            Ok(decoded) => {
                return ProbeOutcome {
                    ok: true,
                    latency_ms,
                    endpoint,
                    error: None,
                    status_code: None,
                    reply: Some(decoded.text.chars().take(200).collect()),
                    full_reply: spec
                        .keep_full_reply
                        .then(|| decoded.text.chars().take(64 * 1024).collect()),
                    response_ms: Some(started.elapsed().as_millis() as i64),
                    truncated: decoded.finish_reason == FinishReason::Length,
                    effective_model,
                    headers: Vec::new(),
                    proxy_health: Some(true),
                };
            }
            Err(message) => {
                last = Some(failure(
                    started,
                    endpoint,
                    format!("{message} ({endpoint})"),
                ));
                continue;
            }
        }
    }
    last.unwrap_or_else(|| {
        failure(
            Instant::now(),
            "upstream",
            "no upstream endpoint available".into(),
        )
    })
}

impl ProbeOutcome {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "ok": self.ok,
            "latency_ms": self.latency_ms,
            "endpoint": self.endpoint,
            "error": self.error,
            "reply": self.reply,
            "effective_model": self.effective_model,
            "headers": self.headers.iter().map(|(name, value)| serde_json::json!({"name":name,"value":value})).collect::<Vec<_>>(),
        })
    }
}
