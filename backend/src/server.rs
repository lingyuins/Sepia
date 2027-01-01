use crate::{
    KeyStore, ProviderProtocol, Store,
    maintenance::DrainWatch,
    plugin::HookError,
    protocol::{
        ChatResponse, Protocol, StreamEvent, decode_request, decode_response, thinking_level,
    },
    relay::{ResponseUsage, StreamPreparationError, json_response, stream_response},
};
use axum::{
    Router,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Instant};
use tower_http::compression::CompressionLayer;

#[derive(Default)]
pub struct KeyHealth {
    pub cooldowns: std::collections::HashMap<i64, chrono::DateTime<chrono::Utc>>,
}
#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    /// Short cache for the unbounded `period=all` aggregates (see `analytics_cache`).
    pub all_time_cache: crate::analytics_cache::AllTimeCache,
    pub keys: KeyStore,
    /// Shared outbound client cached with the connect budget it was built
    /// for; reqwest only exposes connect_timeout at client level.
    pub http: std::sync::Arc<std::sync::Mutex<(u64, reqwest::Client)>>,
    pub bootstrap_token: String,
    pub data_directory: std::path::PathBuf,
    pub frontend_directory: std::path::PathBuf,
    pub snapshots: std::sync::Arc<crate::snapshot::Snapshots>,
    /// Shared service limits across simultaneous AI route-generation requests.
    pub ai_concurrency: std::sync::Arc<crate::ai::PoolConcurrency>,
    pub password_login_limiter: std::sync::Arc<crate::admin::PasswordLoginLimiter>,
    /// Failed sign-in attempts with a client key, per client address
    /// (`key_login.rs`).
    pub key_login_limiter: std::sync::Arc<crate::key_login::KeyLoginLimiter>,
    pub key_health: std::sync::Arc<tokio::sync::Mutex<KeyHealth>>,
    pub secure_cookie: bool,
    /// Deployment sits behind a trusted reverse proxy/port mapping, so
    /// `X-Forwarded-For`/`X-Real-IP` are authoritative for the client address.
    pub trusted_proxy: bool,
    pub metadata_source: String,
    /// Optional LiteLLM price table used to fill price/context gaps; empty
    /// disables the calibration layer.
    pub litellm_source: String,
    /// Optional OpenRouter-style catalog merged over the primary source for
    /// fresher live pricing; empty disables the overlay.
    pub openrouter_source: String,
    pub plugins: crate::plugin::SharedRuntime,
    pub routing_stats: std::sync::Arc<crate::strategy::RoutingStats>,
    /// Outbound proxy selection + per-entry client cache (inference, discovery,
    /// probes, plugin HTTP, self-update). The master switch lives in the snapshot.
    pub proxies: crate::proxy::ProxyRuntime,
    /// sing-box sidecar supervisor for airport tunnel nodes (vmess/vless/
    /// trojan/ss); it publishes the live inlet set into `proxies`.
    pub tunnels: crate::tunnel::TunnelSupervisor,
    /// Workspace change fan-out for the console SSE stream.
    pub events: crate::events::Events,
    /// In-flight stream progress for the console's live log cards; process
    /// memory only, never persisted (terminal accounting stays in SQLite).
    pub live: crate::live::LiveRequests,
    /// Application-layer traffic counters (business + system), process memory;
    /// the live five-second rate and the periodic system flush read it.
    pub traffic: crate::traffic::TrafficMeter,
    pub response_tasks: crate::response_api::ResponseTasks,
    /// Progress, phases and last failure of the in-app update, which runs
    /// off its apply request.
    pub self_update: crate::self_update::UpdateJobs,
    /// The cached release lookup behind the console's topbar update hint.
    pub update_hint: crate::self_update::UpdateHints,
    /// Speed ranking of the update archive's download routes (accelerators
    /// and GitHub), reused across retries and consecutive updates.
    pub update_routes: crate::self_update::MirrorRoutes,
    /// The remote uploads of backups created while this process runs; they
    /// continue after the create request has answered.
    pub backup_jobs: crate::backup::BackupJobs,
    /// The model sync jobs started in this process; the console follows
    /// their per-key progress while they run off the sync request.
    pub model_sync_jobs: crate::model_sync::ModelSyncJobs,
    /// The metadata sync job started in this process; the console follows
    /// its per-source progress while it runs off the sync request.
    pub metadata_sync_jobs: crate::metadata_sync::MetadataSyncJobs,
    /// The manual proxy subscription refresh jobs started in this process,
    /// newest per subscription; the console follows their download progress
    /// and phases while they run off the refresh request.
    pub proxy_refresh_jobs: crate::proxy_refresh::ProxyRefreshJobs,
    /// The manual replica sync job started in this process; the console
    /// follows its phases while the sync runs off the request.
    pub site_sync_jobs: crate::site_sync::SiteSyncJobs,
    /// The clear-request-history job started in this process; the console
    /// follows the deleted row count while the clear runs off the request.
    pub request_clear_jobs: crate::request_clear::RequestClearJobs,
    /// The context probe job started in this process; the console follows
    /// its probe ladder while the job runs off the probe request.
    pub context_probe_jobs: crate::context_probe::ContextProbeJobs,
    /// The plugin installation started last in this process; the console
    /// follows its phases while the WASM is validated, migrated, stored and
    /// reloaded off the install request.
    pub plugin_install_jobs: crate::plugin_install::PluginInstallJobs,
    /// The backup imports started in this process, by upload id; the console
    /// follows the decrypt's progress and the restore the import may start.
    pub backup_import_jobs: crate::backup_import::BackupImportJobs,
}
impl AppState {
    pub fn maintenance(&self) -> &crate::maintenance::Maintenance {
        self.store.pool.maintenance()
    }
    /// The shared outbound client, rebuilt only when the configured TCP
    /// connect budget changes. Cheap to call per attempt.
    pub fn http(&self) -> reqwest::Client {
        let connect = self.snapshots.get().connect_timeout_seconds;
        {
            let cached = self.http.lock().unwrap();
            if cached.0 == connect {
                return cached.1.clone();
            }
        }
        // Build outside the lock: client construction is not instantaneous.
        match crate::relay::protected_http_client(connect) {
            Ok(client) => {
                *self.http.lock().unwrap() = (connect, client.clone());
                client
            }
            // A builder failure cannot realistically happen with these
            // options; keep serving with the previous client.
            Err(message) => {
                eprintln!("outbound client rebuild failed: {message}");
                self.http.lock().unwrap().1.clone()
            }
        }
    }
    /// Marks a request finished before any upstream attempt was recorded and
    /// notifies open consoles. The pre-relay rejection paths use this instead
    /// of `store.finish_request` so the request list refreshes live.
    pub async fn finish_request(&self, request_id: &str, status: &str) {
        let _ = self.store.finish_request(request_id, status, 0, 0, 0).await;
        self.events.publish(crate::events::REQUESTS_CHANGED);
    }
    /// Records an intermediate status that the same request overwrites moments
    /// later (route selection). It stays silent because a console refresh for
    /// a status nobody observes is pure noise; every terminal or rejecting
    /// status still goes through `finish_request`.
    pub async fn mark_routing(&self, request_id: &str) {
        let _ = self
            .store
            .finish_request(request_id, "routing", 0, 0, 0)
            .await;
    }
    /// Publishes the new request row so open consoles show the in-flight card
    /// immediately; the request list refreshes again on the terminal outcome.
    pub fn announce_request(&self) {
        self.events.publish(crate::events::REQUESTS_STARTED);
    }
    pub async fn for_testing(store: Store) -> Self {
        Self {
            store: store.clone(),
            all_time_cache: crate::analytics_cache::AllTimeCache::disabled(),
            keys: KeyStore::testing(),
            http: std::sync::Arc::new(std::sync::Mutex::new((
                10,
                crate::relay::protected_http_client(10).unwrap(),
            ))),
            bootstrap_token: "test".into(),
            data_directory: std::env::temp_dir(),
            frontend_directory: "frontend/dist".into(),
            snapshots: std::sync::Arc::new(crate::snapshot::Snapshots::load(&store).await.unwrap()),
            ai_concurrency: Default::default(),
            password_login_limiter: Default::default(),
            key_login_limiter: Default::default(),
            key_health: Default::default(),
            secure_cookie: false,
            trusted_proxy: false,
            metadata_source: crate::metadata::DEFAULT_SOURCE.into(),
            litellm_source: String::new(),
            openrouter_source: String::new(),
            plugins: crate::plugin::shared(crate::plugin::PluginRuntime::new().unwrap()),
            routing_stats: crate::strategy::RoutingStats::shared(),
            proxies: crate::proxy::ProxyRuntime::shared(),
            tunnels: crate::tunnel::shared(),
            events: Default::default(),
            live: crate::live::LiveRequests::new(),
            traffic: Default::default(),
            response_tasks: Default::default(),
            self_update: Default::default(),
            update_hint: Default::default(),
            update_routes: Default::default(),
            backup_jobs: Default::default(),
            model_sync_jobs: Default::default(),
            metadata_sync_jobs: Default::default(),
            proxy_refresh_jobs: Default::default(),
            site_sync_jobs: Default::default(),
            request_clear_jobs: Default::default(),
            context_probe_jobs: Default::default(),
            plugin_install_jobs: Default::default(),
            backup_import_jobs: Default::default(),
        }
    }
}
#[derive(Clone, PartialEq, Eq)]
pub enum InboundProtocol {
    Provider(Protocol),
    Gemini {
        model: String,
        stream: bool,
        credential: Option<String>,
    },
    OpenAIResponses,
}

pub fn candidate_protocols(provider: &crate::Provider, inbound: &InboundProtocol) -> Vec<Protocol> {
    if provider.plugin_id.is_some() {
        return vec![crate::relay::outbound_protocol(provider)];
    }
    match provider.protocol {
        ProviderProtocol::OpenAI => {
            if matches!(inbound, InboundProtocol::OpenAIResponses) {
                vec![Protocol::OpenAIResponses, Protocol::OpenAI]
            } else {
                vec![Protocol::OpenAI, Protocol::OpenAIResponses]
            }
        }
        ProviderProtocol::OpenAIResponses => vec![Protocol::OpenAIResponses, Protocol::OpenAI],
        ProviderProtocol::OpenAIChatFirst => vec![Protocol::OpenAI, Protocol::OpenAIResponses],
        ProviderProtocol::OpenAIChatOnly => vec![Protocol::OpenAI],
        ProviderProtocol::OpenAIResponsesOnly => vec![Protocol::OpenAIResponses],
        ProviderProtocol::Anthropic => vec![Protocol::Anthropic],
        ProviderProtocol::Gemini => vec![Protocol::Gemini],
    }
}

/// Inbound JSON body cap. axum's `DefaultBodyLimit` is 2 MiB, which rejects
/// multi-image conversations with an unconfigurable 413 before routing even
/// starts; `SEPIA_MAX_BODY_MIB` overrides the default 32 MiB (clamped 1–512).
fn body_limit_bytes() -> usize {
    std::env::var("SEPIA_MAX_BODY_MIB")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(32)
        .clamp(1, 512)
        * 1024
        * 1024
}

pub fn app(state: AppState) -> Router {
    Router::new()
        .route(
            "/plugins/{plugin}/connect",
            get(crate::plugin_session::connect),
        )
        .route("/v1/realtime", get(crate::realtime::realtime_upgrade))
        .route("/v1/live", get(crate::realtime::realtime_upgrade))
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(openai))
        .route("/v1/responses", post(openai_responses))
        .merge(crate::response_api::router(state.clone()))
        .merge(crate::auxiliary::router())
        .route("/v1beta/models", get(gemini_models))
        .route("/v1/messages", post(anthropic))
        .route("/v1beta/models/{*path}", post(gemini))
        .route("/v1/models/{*path}", post(gemini))
        .merge(crate::mcp::router(state.clone()))
        .nest("/api/v1", crate::admin::router(state.clone()))
        .layer(CompressionLayer::new().gzip(true))
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            body_limit_bytes(),
        ))
        .fallback_service(
            tower_http::services::ServeDir::new(&state.frontend_directory).fallback(
                tower_http::services::ServeFile::new(state.frontend_directory.join("index.html")),
            ),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::maintenance::gate,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::traffic::meter_middleware,
        ))
        .with_state(state)
}
pub fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error":{"message":message.into()}}))).into_response()
}
fn subscriptions_unavailable(request_id: &str, event: &'static str) -> Response {
    crate::plugin::report_subscription_failure(event, request_id);
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"error": {
            "code": "plugin_subscriptions_unavailable",
            "message": "plugin subscriptions unavailable",
        }})),
    )
        .into_response()
}

fn policy_error(request_id: &str, failure: HookError) -> Response {
    match failure {
        HookError::SubscriptionsUnavailable(event) => subscriptions_unavailable(request_id, event),
        HookError::Execution(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}

// A local policy failure is terminal even when the upstream already replied.
// Settle known usage without delivering the body or affecting node health.
async fn fail_admitted_subscription(
    guard: &crate::lifecycle::RequestGuard,
    request_id: &str,
    event: &'static str,
    pricing: crate::quota::ModelPricing,
    usage: Option<ResponseUsage>,
) -> Response {
    let (input, output, cost) = usage.map_or((0, 0, None), |usage| {
        (
            usage.input,
            usage.output,
            pricing.charge(usage.input, usage.output, usage.cached, usage.written),
        )
    });
    if guard.complete("failed", input, output, cost).await.is_err() {
        eprintln!("plugin subscription failure settlement failed request={request_id}");
    }
    subscriptions_unavailable(request_id, event)
}

pub(crate) fn multipart_error(err: axum::extract::multipart::MultipartError) -> Response {
    let status = err.status();
    let message = match status {
        StatusCode::BAD_REQUEST => "invalid multipart form",
        StatusCode::PAYLOAD_TOO_LARGE => "multipart payload too large",
        _ => "failed to read multipart form",
    };
    error(status, message)
}

/// Adds the privacy warning header to a reply the policy only warned about.
pub(crate) fn with_privacy_warning(mut response: Response, warning: Option<&str>) -> Response {
    if let Some(warning) = warning
        && let Ok(value) = axum::http::HeaderValue::from_str(warning)
    {
        response
            .headers_mut()
            .insert("x-sepia-privacy-warning", value);
    }
    response
}
#[derive(Clone, Copy)]
pub enum ProtocolCredential {
    OpenAI,
    Anthropic,
    Gemini,
}
pub fn extract_credential(
    headers: &HeaderMap,
    protocol: ProtocolCredential,
    query: Option<&str>,
) -> Result<String, StatusCode> {
    match protocol {
        ProtocolCredential::OpenAI => headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .map(str::to_owned)
            .ok_or(StatusCode::UNAUTHORIZED),
        ProtocolCredential::Anthropic => {
            if headers
                .get("anthropic-version")
                .and_then(|value| value.to_str().ok())
                != Some("2023-06-01")
            {
                return Err(StatusCode::BAD_REQUEST);
            }
            headers
                .get("x-api-key")
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
                .ok_or(StatusCode::UNAUTHORIZED)
        }
        ProtocolCredential::Gemini => headers
            .get("x-goog-api-key")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
            .or_else(|| {
                query.and_then(|query| {
                    url::form_urlencoded::parse(query.as_bytes())
                        .find(|(key, _)| key == "key")
                        .map(|(_, value)| value.into_owned())
                })
            })
            .ok_or(StatusCode::UNAUTHORIZED),
    }
}
fn credential(headers: &HeaderMap, protocol: Protocol) -> Option<String> {
    match protocol {
        Protocol::OpenAI | Protocol::OpenAIResponses => headers
            .get("authorization")?
            .to_str()
            .ok()?
            .strip_prefix("Bearer ")
            .map(str::to_owned),
        Protocol::Anthropic => Some(headers.get("x-api-key")?.to_str().ok()?.to_owned()),
        Protocol::Gemini => headers
            .get("x-goog-api-key")?
            .to_str()
            .ok()
            .map(str::to_owned),
    }
}
pub(crate) fn route_for_model<'a>(
    routes: &'a [crate::Route],
    model: &str,
) -> Option<&'a crate::Route> {
    routes
        .iter()
        .find(|route| route.slug == model)
        .or_else(|| {
            routes.iter().find(|route| {
                route
                    .candidates
                    .iter()
                    .any(|candidate| candidate.1 == model)
            })
        })
        .or_else(|| {
            routes
                .iter()
                .find(|route| route.patterns.iter().any(|pattern| glob(pattern, model)))
        })
        .or_else(|| routes.iter().find(|route| route.is_default))
}
pub(crate) fn model_allowed(
    client: &crate::ClientKey,
    routes: &[crate::Route],
    model: &str,
) -> bool {
    if client.models.iter().any(|pattern| glob(pattern, model)) {
        return true;
    }
    route_for_model(routes, model).is_some_and(|route| {
        route.candidates.iter().any(|candidate| {
            client
                .models
                .iter()
                .any(|pattern| glob(pattern, &candidate.1))
        })
    })
}
pub(crate) fn public_model_ids(
    client: &crate::ClientKey,
    snapshot: &crate::snapshot::ConfigSnapshot,
) -> Vec<String> {
    let mut models = Vec::new();
    for route in &snapshot.routes {
        let candidate_access = route.candidates.iter().any(|candidate| {
            client
                .models
                .iter()
                .any(|pattern| glob(pattern, &candidate.1))
        });
        if !candidate_access
            && !client
                .models
                .iter()
                .any(|pattern| glob(pattern, &route.slug))
        {
            continue;
        }
        models.push(route.slug.clone());
        if route.list_members {
            models.extend(
                route
                    .candidates
                    .iter()
                    .map(|candidate| candidate.1.clone())
                    .filter(|model| client.models.iter().any(|pattern| glob(pattern, model))),
            );
        }
    }
    models.sort();
    models.dedup();
    models
}
pub(crate) async fn lookup_client(
    store: &Store,
    token: &str,
) -> Result<crate::ClientKey, (StatusCode, &'static str)> {
    match store.authenticate_client(token).await {
        Ok(Some(client)) => Ok(client),
        Ok(None) => Err((StatusCode::UNAUTHORIZED, "invalid API key")),
        Err(cause) => {
            eprintln!(
                "client authentication unavailable (key or policy lookup): {}",
                crate::db_settings::sanitize_error(&cause)
            );
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "client authentication unavailable",
            ))
        }
    }
}

async fn models(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let gemini = headers.contains_key("x-goog-api-key");
    let anthropic = !gemini && headers.contains_key("x-api-key");
    let protocol = if gemini {
        Protocol::Gemini
    } else if anthropic {
        Protocol::Anthropic
    } else {
        Protocol::OpenAI
    };
    let Some(token) = credential(&headers, protocol) else {
        return error(StatusCode::UNAUTHORIZED, "missing API key");
    };
    if anthropic
        && headers.contains_key("anthropic-version")
        && let Err(status) = extract_credential(&headers, ProtocolCredential::Anthropic, None)
    {
        return error(status, "unsupported anthropic-version");
    }
    let client = match lookup_client(&state.store, &token).await {
        Ok(client) => client,
        Err((status, message)) => return error(status, message),
    };
    let data = public_model_ids(&client, &state.snapshots.get())
        .into_iter()
        .map(|model| {
            if gemini {
                json!({"name":format!("models/{model}"),"displayName":model,"supportedGenerationMethods":["generateContent","streamGenerateContent"]})
            } else if anthropic {
                json!({"id":model,"type":"model","display_name":model})
            } else {
                json!({"id":model,"object":"model","owned_by":"sepia"})
            }
        })
        .collect::<Vec<_>>();
    Json(if gemini {
        json!({"models":data})
    } else if anthropic {
        json!({"data":data,"has_more":false})
    } else {
        json!({"object":"list","data":data})
    })
    .into_response()
}
async fn gemini_models(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let credential_query = query.get("key").map(|key| format!("key={key}"));
    let token = match extract_credential(
        &headers,
        ProtocolCredential::Gemini,
        credential_query.as_deref(),
    ) {
        Ok(token) => token,
        Err(status) => return error(status, "missing API key"),
    };
    let client = match lookup_client(&state.store, &token).await {
        Ok(client) => client,
        Err((status, message)) => return error(status, message),
    };
    let models = public_model_ids(&client, &state.snapshots.get()).into_iter().map(|model| json!({"name":format!("models/{model}"),"displayName":model,"supportedGenerationMethods":["generateContent","streamGenerateContent"]})).collect::<Vec<_>>();
    Json(json!({"models":models})).into_response()
}
async fn openai(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::connect_info::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    axum::Extension(inbound): axum::Extension<crate::traffic::InboundBytes>,
    Json(body): Json<Value>,
) -> Response {
    relay(
        state,
        headers,
        InboundProtocol::Provider(Protocol::OpenAI),
        peer.ip(),
        body,
        inbound.value(),
        None,
    )
    .await
}
async fn openai_responses(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::connect_info::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    axum::Extension(inbound): axum::Extension<crate::traffic::InboundBytes>,
    Json(body): Json<Value>,
) -> Response {
    crate::response_api::create_response(State(state), headers, peer.ip(), body, inbound.value())
        .await
}
async fn anthropic(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::connect_info::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    axum::Extension(inbound): axum::Extension<crate::traffic::InboundBytes>,
    Json(body): Json<Value>,
) -> Response {
    relay(
        state,
        headers,
        InboundProtocol::Provider(Protocol::Anthropic),
        peer.ip(),
        body,
        inbound.value(),
        None,
    )
    .await
}
async fn gemini(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(path): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    axum::extract::connect_info::ConnectInfo(peer): axum::extract::ConnectInfo<SocketAddr>,
    axum::Extension(inbound): axum::Extension<crate::traffic::InboundBytes>,
    Json(body): Json<Value>,
) -> Response {
    let Some((model, action)) = path.rsplit_once(':') else {
        return error(StatusCode::NOT_FOUND, "unknown Gemini action");
    };
    if model.is_empty() || !matches!(action, "generateContent" | "streamGenerateContent") {
        return error(StatusCode::NOT_FOUND, "unknown Gemini action");
    }
    let credential_query = query.get("key").map(|key| format!("key={key}"));
    relay(
        state,
        headers,
        InboundProtocol::Gemini {
            model: model.to_string(),
            stream: action == "streamGenerateContent",
            credential: credential_query,
        },
        peer.ip(),
        body,
        inbound.value(),
        None,
    )
    .await
}
pub struct ResponseLifecycle {
    pub client_key: i64,
    pub id: String,
    pub created_at: i64,
    pub input_items: Vec<Value>,
    pub(crate) drain: Option<DrainWatch>,
}
impl ResponseLifecycle {
    // Use the same guarded write as explicit cancellation, without aborting
    // our own task; the stored body records that maintenance, not the client,
    // ended the response. A competing terminal write owns the response and
    // its history.
    async fn finish_drain(
        &self,
        state: &AppState,
        guard: Option<&crate::lifecycle::RequestGuard>,
        attempt: Option<crate::observability::NewAttempt<'_>>,
    ) -> Response {
        let outcome = match state
            .store
            .interrupt_response_for_maintenance(self.client_key, &self.id)
            .await
        {
            Ok(true) => Some("cancelled"),
            Ok(false) => match state.store.response(self.client_key, &self.id).await {
                Ok(Some(stored)) => match stored.status.as_str() {
                    "completed" | "incomplete" => Some("success"),
                    "cancelled" => Some("cancelled"),
                    "failed" => Some("failed"),
                    _ => None,
                },
                _ => None,
            },
            Err(_) => None,
        };
        let status = outcome.unwrap_or("failed");
        if let Some(mut attempt) = attempt {
            attempt.status = status;
            if state.store.record_attempt(attempt).await.is_err() {
                eprintln!("maintenance attempt write failed");
            }
        }
        if let Some(guard) = guard
            && guard.complete(status, 0, 0, None).await.is_err()
        {
            // RequestGuard still owns the reservation and tracks its fallback.
            eprintln!("maintenance request settlement failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request state unavailable",
            );
        }
        if outcome.is_none() {
            // Leave the response armed for ResponseGuard::finish_admission.
            eprintln!("maintenance response cancellation failed");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "response state unavailable",
            );
        }
        StatusCode::NO_CONTENT.into_response()
    }
}
pub async fn relay(
    state: AppState,
    headers: HeaderMap,
    inbound: InboundProtocol,
    peer: std::net::IpAddr,
    body: Value,
    client_in: u64,
    response_state: Option<ResponseLifecycle>,
) -> Response {
    // The recorded IP and the policy whitelist must agree, so both read this
    // one resolved value instead of the raw transport peer.
    let peer = crate::client_ip::client_ip(&headers, peer, state.trusted_proxy);
    let path = match &inbound {
        InboundProtocol::Gemini { model, stream, .. } => Some((model.as_str(), *stream)),
        _ => None,
    };
    let query = match &inbound {
        InboundProtocol::Gemini { credential, .. } => credential.as_deref(),
        _ => None,
    };
    let protocol = match &inbound {
        InboundProtocol::Provider(protocol) => *protocol,
        InboundProtocol::Gemini { .. } => Protocol::Gemini,
        InboundProtocol::OpenAIResponses => Protocol::OpenAI,
    };
    let inbound_protocol = match &inbound {
        InboundProtocol::Provider(protocol) => *protocol,
        InboundProtocol::Gemini { .. } => Protocol::Gemini,
        InboundProtocol::OpenAIResponses => Protocol::OpenAIResponses,
    };
    let protocol_credential = match protocol {
        Protocol::OpenAI | Protocol::OpenAIResponses => ProtocolCredential::OpenAI,
        Protocol::Anthropic => ProtocolCredential::Anthropic,
        Protocol::Gemini => ProtocolCredential::Gemini,
    };
    let token = match extract_credential(&headers, protocol_credential, query) {
        Ok(token) => token,
        Err(status) => return error(status, "invalid or missing API credentials"),
    };
    let client = match lookup_client(&state.store, &token).await {
        Ok(client) => client,
        Err((status, message)) => return error(status, message),
    };
    let policy = match state.store.client_policy(client.id).await {
        Ok(policy) => policy,
        Err(_) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "client policy unavailable",
            );
        }
    };
    // Answered like an unknown key: the response must not say the key exists.
    if !Store::ip_allowed(&policy, peer) {
        return error(StatusCode::UNAUTHORIZED, "invalid API key");
    }
    let drain = response_state
        .as_ref()
        .and_then(|lifecycle| lifecycle.drain.as_ref());
    if let Some(lifecycle) = &response_state
        && drain.is_some_and(DrainWatch::interrupted)
    {
        return lifecycle.finish_drain(&state, None, None).await;
    }
    let initial_model = path.map(|path| path.0).unwrap_or("").to_string();
    let request_id = match if let Some(lifecycle) = &response_state {
        state
            .store
            .begin_request_with_id(
                &lifecycle.id,
                client.id,
                match inbound_protocol {
                    Protocol::OpenAI => ProviderProtocol::OpenAI,
                    Protocol::OpenAIResponses => ProviderProtocol::OpenAIResponses,
                    Protocol::Anthropic => ProviderProtocol::Anthropic,
                    Protocol::Gemini => ProviderProtocol::Gemini,
                },
                &initial_model,
            )
            .await
    } else {
        state
            .store
            .begin_request(
                client.id,
                match inbound_protocol {
                    Protocol::OpenAI => ProviderProtocol::OpenAI,
                    Protocol::OpenAIResponses => ProviderProtocol::OpenAIResponses,
                    Protocol::Anthropic => ProviderProtocol::Anthropic,
                    Protocol::Gemini => ProviderProtocol::Gemini,
                },
                &initial_model,
            )
            .await
    } {
        Ok(id) => id,
        Err(cause) => {
            // The request row backs quota settlement and the audit trail, so
            // its loss is fatal — but surface the real database error.
            eprintln!("begin_request failed: {cause}");
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "observability unavailable",
            );
        }
    };
    let mut guard = crate::lifecycle::RequestGuard::pending(
        state.store.clone(),
        request_id.clone(),
        state.events.clone(),
    );
    // The raw inbound body length is known once the extractor consumed it; a
    // later rejection still counts the bytes the client sent.
    guard.remember_client_bytes(client_in, 0);
    let _ = state
        .store
        .set_request_client_ip(&request_id, &peer.to_string())
        .await;
    if let Some(user_agent) = headers
        .get(axum::http::header::USER_AGENT)
        .and_then(|value| value.to_str().ok())
    {
        let _ = state
            .store
            .set_request_user_agent(&request_id, user_agent)
            .await;
    }
    let mut response_context = None;
    // Use one policy snapshot to defer logging and inspect the request.
    // A redact policy must never log the unchecked body, even on a no-match.
    let snapshot = state.snapshots.get();
    let defer_body_log = snapshot
        .privacy
        .as_ref()
        .is_some_and(|policy| policy.action == crate::privacy::Action::Redact);
    if snapshot.log_bodies && !defer_body_log {
        let _ = state
            .store
            .save_request_body(&request_id, &crate::relay::capped_body(&body.to_string()))
            .await;
    }
    // Gemini keeps its thinking control inside `generationConfig`, which the
    // decoder folds into typed fields rather than the passthrough; it is read
    // before the body is consumed.
    let gemini_thinking = match &inbound {
        InboundProtocol::Gemini { .. } => body
            .get("generationConfig")
            .and_then(|config| config.get("thinkingConfig"))
            .and_then(|config| {
                thinking_level(config.get("thinkingLevel"), config.get("thinkingBudget"))
            }),
        _ => None,
    };
    let decoded_request = match &inbound {
        InboundProtocol::OpenAIResponses => crate::responses::decode_request_with_context(body)
            .map(|(request, mut context)| {
                if let Some(lifecycle) = &response_state {
                    context.created_at = Some(lifecycle.created_at);
                    context.input_items.clone_from(&lifecycle.input_items);
                }
                response_context = Some(context);
                request
            }),
        InboundProtocol::Provider(protocol) => decode_request(*protocol, body, None),
        InboundProtocol::Gemini { model, .. } => {
            decode_request(Protocol::Gemini, body, Some(model))
        }
    };
    let mut request = match decoded_request {
        Ok(request) => request,
        Err(message) => {
            guard.reject("invalid").await;
            return error(StatusCode::BAD_REQUEST, message);
        }
    };
    let persistent = response_context
        .as_ref()
        .filter(|context| crate::responses::persistent_reasoning(&context.original));
    let _ = state
        .store
        .set_request_model(&request_id, &request.model)
        .await;
    // Persistent reasoning runs without `reasoning.effort` by design, so it
    // is reported as its own level instead of "no thinking control".
    if let Some(effort) = gemini_thinking
        .or_else(|| request.reasoning_effort())
        .or_else(|| persistent.is_some().then(|| "persistent".into()))
    {
        let _ = state
            .store
            .set_request_reasoning_effort(&request_id, &effort)
            .await;
    }
    // The row now carries its requested model; open consoles show the
    // in-flight card from here until the terminal outcome publishes again.
    state.announce_request();
    if path.is_some_and(|p| p.1) {
        request.stream = true;
    }
    match crate::plugin::rewrite_request(&state, &request).await {
        Ok(rewritten) => request = rewritten,
        Err(failure) => {
            guard.reject("failed").await;
            return policy_error(&request_id, failure);
        }
    }
    if !model_allowed(&client, &snapshot.routes, &request.model) {
        guard.reject("denied").await;
        return error(StatusCode::FORBIDDEN, "model is not allowed by this key");
    }
    // Persistent requests replay native items that the chat model cannot
    // represent. Build that body once, before inspection and all retries.
    let mut persistent_body = match persistent
        .map(|context| crate::responses::encode_persistent_request(&request, context))
        .transpose()
    {
        Ok(body) => body,
        Err(message) => {
            guard.reject("invalid").await;
            return error(StatusCode::BAD_REQUEST, message);
        }
    };
    // Local privacy protection inspects the request once, before any
    // candidate is tried: every failover leg then sends the same redacted
    // body, and one mapping restores the reply. The plaintext↔placeholder
    // map stays in this handler's memory.
    let mut redactions: Vec<crate::privacy::Redaction> = Vec::new();
    let mut privacy_warning = None;
    if let Some(policy) = &snapshot.privacy {
        let key = crate::privacy::placeholder_key(&state.keys.backup_master_key());
        let outcome = if let Some(body) = &mut persistent_body {
            let outcome = crate::privacy::apply_persistent(policy, &key, body);
            // Per-provider prompt rewrites must start from the protected text.
            request.system = body["instructions"].as_str().map(str::to_owned);
            outcome
        } else {
            crate::privacy::apply(policy, &key, &mut request)
        };
        if outcome.decision != crate::privacy::Decision::Allow {
            let findings: serde_json::Map<String, Value> = outcome
                .counts
                .iter()
                .map(|(kind, count)| (kind.as_str().to_owned(), Value::from(*count)))
                .collect();
            if let Err(cause) = state
                .store
                .set_request_privacy(
                    &request_id,
                    outcome.decision_name(),
                    &Value::Object(findings),
                )
                .await
            {
                eprintln!("set_request_privacy failed for {request_id}: {cause}");
            }
        }
        match outcome.decision {
            crate::privacy::Decision::Block => {
                guard.reject("denied").await;
                return error(StatusCode::BAD_REQUEST, outcome.block_message());
            }
            crate::privacy::Decision::Warn => privacy_warning = Some(outcome.warning_summary()),
            crate::privacy::Decision::Redact => redactions = outcome.redactions,
            crate::privacy::Decision::Allow => {}
        }
        if snapshot.log_bodies && defer_body_log {
            // Responses cannot re-encode assistant files that Chat can carry.
            // Build every log format from the same privacy-checked request; a
            // persistent request logs its protected native body as sent.
            let body = if let Some(body) = &persistent_body {
                body.to_string()
            } else {
                crate::protocol::encode_request(inbound_protocol, &request, &request.model)
                    .or_else(|_| {
                        crate::protocol::encode_request(Protocol::OpenAI, &request, &request.model)
                    })
                    .unwrap_or_else(|_| crate::plugin::request_json(&request))
                    .to_string()
            };
            let _ = state
                .store
                .save_request_body(&request_id, &crate::relay::capped_body(&body))
                .await;
        }
    }
    state.mark_routing(&request_id).await;
    let Some(route) = route_for_model(&snapshot.routes, &request.model) else {
        guard.reject("no_route").await;
        return error(StatusCode::NOT_FOUND, "no route for model");
    };
    let candidates =
        match crate::plugin::filter_candidates(&state, &request.model, &route.candidates).await {
            Ok(candidates) => candidates,
            Err(failure) => {
                guard.reject("failed").await;
                return policy_error(&request_id, failure);
            }
        };
    let candidates: Vec<_> = candidates
        .into_iter()
        .filter(|(provider_id, _)| {
            !snapshot
                .provider_monitors
                .get(provider_id)
                .is_some_and(|monitor| monitor.enabled && monitor.status == "offline")
        })
        .collect();
    if candidates.is_empty() {
        guard.reject("failed").await;
        return error(
            StatusCode::SERVICE_UNAVAILABLE,
            "no upstream candidate available",
        );
    }
    // Plugin filters run first (they may exclude candidates); the built-in
    // strategy orders the surviving list. `priority` keeps plugin output order.
    let weights =
        crate::strategy::candidate_weights(&route.candidates, &route.weights, &candidates);
    let input_estimate =
        crate::strategy::estimate_tokens(request.system.as_deref(), &request.messages);
    // Only the conversation strategy keeps a per-conversation memory; other
    // strategies order without one.
    let conversation = (route.strategy == crate::strategy::DEFAULT_STRATEGY)
        .then(|| crate::strategy::Conversation::new(client.id, route.id, &request))
        .flatten();
    let candidates = crate::strategy::order(
        &route.strategy,
        route.id,
        &candidates,
        &weights,
        &state.routing_stats,
        &crate::strategy::OrderContext {
            route_id: route.id,
            conversation,
            prices: &snapshot.prices,
            contexts: &snapshot.contexts,
            estimated_tokens: input_estimate,
        },
    );
    // Route attribution is observability metadata: losing it must not fail
    // an otherwise servable request (same semantics as the streaming path).
    if let Err(cause) = state
        .store
        .set_request_route(&request_id, &route.slug)
        .await
    {
        eprintln!("set_request_route failed for {request_id}: {cause}");
    }
    if let Err(message) = guard
        .reserve(
            client.id,
            input_estimate,
            i64::from(request.max_tokens.unwrap_or(1024)),
        )
        .await
    {
        if crate::quota::is_quota_denial(&message) {
            guard.reject("quota_denied").await;
            return error(StatusCode::TOO_MANY_REQUESTS, message);
        }
        guard.reject("failed").await;
        return error(StatusCode::INTERNAL_SERVER_ERROR, "quota unavailable");
    }
    guard.observe_completion(state.clone(), request.model.clone(), request.stream);
    let providers = &snapshot.providers;
    let mut attempts_used = 0;
    let mut conversion: Option<&'static str> = None;
    let mut other_local_failure = false;
    let mut quota_error = None;
    // A transient failure elsewhere can start another round. Remember only
    // this request's rejected keys for the same provider, address, model and path.
    let mut rejected_keys = std::collections::HashMap::<_, Vec<i64>>::new();
    // Some(remaining) only when the attempt-budget check itself stopped the
    // walk: attempts_used/max_attempts explain why those candidates were never
    // contacted, so the failure is not reported as an unhealthy channel set.
    let mut budget_stopped = None;
    // 0 = unlimited: walk every candidate in rounds until one succeeds. A
    // per-route override (if set) wins over the gateway setting.
    let max_attempts = route
        .max_attempts
        .map(|number| number as usize)
        .unwrap_or(snapshot.max_attempts);
    let mut interrupted_attempt = None;
    'rounds: loop {
        let attempts_before_round = attempts_used;
        let mut next_ready = None;
        // Only failures that could plausibly recover (transport errors, retryable
        // statuses, body-decode errors) justify another round. A round of purely
        // terminal outcomes (e.g. every endpoint unsupported: 404/405/501) must
        // end the request even in unlimited mode instead of looping forever.
        let mut retryable_failure = false;
        'candidates: for (candidate_index, (provider_id, model)) in candidates.iter().enumerate() {
            let last_candidate = candidate_index + 1 == candidates.len();
            let attempts_before_candidate = attempts_used;
            let Some(provider) = providers
                .iter()
                .find(|provider| provider.id == *provider_id)
            else {
                other_local_failure = true;
                continue;
            };
            if persistent.is_some()
                && (provider.protocol != ProviderProtocol::OpenAIResponsesOnly
                    || provider.plugin_id.is_some())
            {
                other_local_failure = true;
                continue;
            }
            if !state
                .store
                .provider_allowed(client.id, provider.id)
                .await
                .unwrap_or(false)
            {
                other_local_failure = true;
                continue;
            }
            // Unified-channel providers fail over across their addresses; a
            // single-channel provider has exactly one address, so the loop below
            // behaves exactly like the address-less path.
            let addresses = match state.store.provider_endpoints(provider.id).await {
                Ok(addresses) if !addresses.is_empty() => addresses,
                _ => vec![crate::store::ProviderEndpoint {
                    id: 0,
                    endpoint: provider.endpoint.clone(),
                }],
            };
            let protocols = candidate_protocols(provider, &inbound);
            'addresses: for (address_index, address) in addresses.iter().enumerate() {
                let last_address = address_index + 1 == addresses.len();
                let target = crate::Provider {
                    endpoint: address.endpoint.clone(),
                    ..provider.clone()
                };
                'legs: for (leg, protocol) in protocols.iter().enumerate() {
                    let last_leg = leg + 1 == protocols.len();
                    let endpoint = crate::relay::endpoint_label(*protocol);
                    // Each leg tries each eligible key ID at most once. Counting
                    // positions would repeat a key when earlier rows are cooling.
                    let scope = (provider.id, address.id, model.as_str(), endpoint);
                    let mut attempted_keys = rejected_keys.get(&scope).cloned().unwrap_or_default();
                    loop {
                        if drain.is_some_and(DrainWatch::interrupted) {
                            break 'rounds;
                        }
                        if let Some(lifecycle) = &response_state
                            && state
                                .store
                                .response(lifecycle.client_key, &lifecycle.id)
                                .await
                                .ok()
                                .flatten()
                                .is_some_and(|response| response.cancel_requested)
                        {
                            let _ = guard.complete("cancelled", 0, 0, None).await;
                            return error(StatusCode::CONFLICT, "response was cancelled");
                        }
                        if max_attempts != 0 && attempts_used >= max_attempts {
                            budget_stopped = Some(
                                candidates.len()
                                    - candidate_index
                                    - usize::from(attempts_used > attempts_before_candidate),
                            );
                            break 'candidates;
                        }
                        let (key_id, secret) = {
                            let health = state.key_health.lock().await;
                            match state
                                .store
                                .upstream_key_for_attempt_excluding(
                                    provider.id,
                                    Some(address.id),
                                    model,
                                    0,
                                    &attempted_keys,
                                    &health.cooldowns,
                                    &mut next_ready,
                                    &state.keys,
                                )
                                .await
                            {
                                Ok(Some(key)) => key,
                                Ok(None) => {
                                    other_local_failure = true;
                                    // A leg with no eligible key (scope miss,
                                    // disabled, cooling) used to be skipped
                                    // without a trace, so the console showed a
                                    // candidate "not routing" with no reason.
                                    record_attempt(
                                        &state,
                                        crate::observability::NewAttempt {
                                            request_id: &request_id,
                                            provider_id: Some(provider.id),
                                            provider_key_id: None,
                                            model,
                                            protocol: Some(protocol.as_str()),
                                            status: "failed",
                                            error: Some(&format!(
                                                "no eligible provider key ({endpoint})"
                                            )),
                                            input_tokens: 0,
                                            output_tokens: 0,
                                            latency_ms: 0,
                                            bytes_to_upstream: 0,
                                            bytes_from_upstream: 0,
                                        },
                                    )
                                    .await;
                                    if last_leg {
                                        continue 'addresses;
                                    }
                                    continue 'legs;
                                }
                                Err(_) => {
                                    other_local_failure = true;
                                    if last_leg {
                                        continue 'addresses;
                                    }
                                    continue 'legs;
                                }
                            }
                        };
                        attempted_keys.push(key_id);
                        let pricing = match state
                            .store
                            .reassign_quota_model(guard.reservation(), provider.id, model)
                            .await
                        {
                            Ok(pricing) => pricing,
                            Err(message) => {
                                if crate::quota::is_quota_denial(&message) {
                                    quota_error = Some(message);
                                    continue 'candidates;
                                }
                                let _ = guard.complete("failed", 0, 0, None).await;
                                return error(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "quota unavailable",
                                );
                            }
                        };
                        // Built-in provider+route rewriting runs before the plugin
                        // upstream hook: prompt rules touch only system text, param
                        // rules rewrite the encoded body, and the effective upstream
                        // model drives the Gemini URL path. Key scopes, logs, strategy
                        // stats and quotas keep the original candidate model.
                        let rewrite = crate::rewrite::merge(&provider.rewrite, &route.rewrite);
                        let mut rewritten_request = request.clone();
                        let fake_stream = request.stream
                            && *protocol == Protocol::Anthropic
                            && snapshot.anthropic_fake_stream;
                        if fake_stream {
                            rewritten_request.stream = false;
                        }
                        crate::rewrite::apply_prompt(
                            &mut rewritten_request,
                            &rewrite.prompt_replace,
                        );
                        // Gemini carries the model in the URL path, not the body, so
                        // its `model` rules have to run on the model string itself;
                        // every other protocol rewrites the encoded body field.
                        let gemini_model = (*protocol == Protocol::Gemini)
                            .then(|| crate::rewrite::effective_model_for(model, &rewrite));
                        let encode_model = gemini_model.as_deref().unwrap_or(model);
                        let encoded = if let Some(body) = &persistent_body {
                            let mut body = body.clone();
                            body["model"] = encode_model.into();
                            if let Some(system) = &rewritten_request.system {
                                body["instructions"] = system.clone().into();
                            }
                            // The native input forwards system/developer items
                            // verbatim, so the projection's rewrite above never
                            // reaches them; apply the same rules to the native
                            // shape (#425).
                            crate::rewrite::apply_prompt_native(&mut body, &rewrite.prompt_replace);
                            Ok(body)
                        } else {
                            crate::protocol::encode_request(
                                *protocol,
                                &rewritten_request,
                                encode_model,
                            )
                        };
                        // Session providers forward the encoded body directly. Other
                        // plugins receive only the shared text and parameter projection.
                        let projects_request = match &provider.plugin_id {
                            Some(id) if encoded.is_ok() => {
                                !state.plugins.read().await.sessions.contains_key(id)
                            }
                            _ => false,
                        };
                        let encoded = encoded.and_then(|body| {
                            if projects_request
                                && rewritten_request.needs_native_plugin_body(*protocol)
                            {
                                Err("unsupported plugin request projection".into())
                            } else {
                                Ok(body)
                            }
                        });
                        let mut encoded_body = match encoded {
                            Ok(body) => body,
                            Err(message) => {
                                if let Some(reason) =
                                    crate::protocol::client_conversion_reason(&message)
                                {
                                    conversion.get_or_insert(reason);
                                } else {
                                    other_local_failure = true;
                                }
                                // Local encoding does not spend an upstream attempt.
                                // A different protocol can still carry this request.
                                record_attempt(
                                    &state,
                                    crate::observability::NewAttempt {
                                        request_id: &request_id,
                                        provider_id: Some(provider.id),
                                        provider_key_id: Some(key_id),
                                        model,
                                        protocol: Some(protocol.as_str()),
                                        status: "failed",
                                        error: Some(&format!(
                                            "encode failed ({endpoint}): {message}"
                                        )),
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        latency_ms: 0,
                                        bytes_to_upstream: 0,
                                        bytes_from_upstream: 0,
                                    },
                                )
                                .await;
                                continue 'legs;
                            }
                        };
                        crate::rewrite::apply_params(&mut encoded_body, &rewrite, *protocol);
                        let effective_model = match gemini_model {
                            Some(rewritten) => rewritten,
                            None => crate::rewrite::effective_model(&encoded_body, model),
                        };
                        let (mut out_body, plugin_headers) = match crate::plugin::rewrite_upstream(
                            &state,
                            &target,
                            &effective_model,
                            &encoded_body,
                            &[],
                        )
                        .await
                        {
                            Ok(value) => value,
                            Err(HookError::SubscriptionsUnavailable(event)) => {
                                return fail_admitted_subscription(
                                    &guard,
                                    &request_id,
                                    event,
                                    pricing,
                                    None,
                                )
                                .await;
                            }
                            Err(HookError::Execution(message)) => {
                                other_local_failure = true;
                                record_attempt(
                                    &state,
                                    crate::observability::NewAttempt {
                                        request_id: &request_id,
                                        provider_id: Some(provider.id),
                                        provider_key_id: Some(key_id),
                                        model,
                                        protocol: Some(protocol.as_str()),
                                        status: "failed",
                                        error: Some(&format!(
                                            "upstream rewrite failed ({endpoint}): {message}"
                                        )),
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        latency_ms: 0,
                                        bytes_to_upstream: 0,
                                        bytes_from_upstream: 0,
                                    },
                                )
                                .await;
                                continue 'candidates;
                            }
                        };
                        // Keep the wire mode consistent after parameter and upstream hooks.
                        if (fake_stream || persistent.is_some())
                            && let Some(body) = out_body.as_object_mut()
                        {
                            body.insert("stream".into(), false.into());
                        }
                        let out_headers = crate::rewrite::merge_headers(
                            crate::rewrite::header_pairs(&rewrite),
                            plugin_headers,
                        );
                        let poll_headers =
                            persistent.filter(|context| context.background).map(|_| {
                                out_headers
                                    .iter()
                                    .filter_map(|(name, value)| {
                                        Some((
                                            name.parse::<axum::http::HeaderName>().ok()?,
                                            value.parse::<axum::http::HeaderValue>().ok()?,
                                        ))
                                    })
                                    .collect::<HeaderMap>()
                            });
                        attempts_used += 1;
                        guard.observe_attempt(provider.id, model);
                        let attempt_started = Instant::now();
                        let inflight = state.routing_stats.inflight_slot(provider.id);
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
                        if drain.is_some_and(DrainWatch::interrupted) {
                            break 'rounds;
                        }
                        // Application-layer bytes sent to the upstream on this
                        // leg, and a counter for the bytes read back.
                        let sent_bytes = out_body.to_string().len() as u64;
                        state
                            .traffic
                            .record_business(crate::traffic::Direction::ToUpstream, sent_bytes);
                        let upstream_bytes =
                            crate::traffic::UpstreamCounter::new(state.traffic.clone());
                        let interrupted = || crate::observability::NewAttempt {
                            request_id: &request_id,
                            provider_id: Some(provider.id),
                            provider_key_id: Some(key_id),
                            model,
                            protocol: Some(protocol.as_str()),
                            status: "cancelled",
                            error: None,
                            input_tokens: 0,
                            output_tokens: 0,
                            latency_ms: attempt_started.elapsed().as_millis() as i64,
                            bytes_to_upstream: sent_bytes,
                            bytes_from_upstream: 0,
                        };
                        let upstream = if provider.plugin_id.is_some() {
                            crate::plugin::provider_fetch(
                                &state,
                                &target,
                                &secret,
                                &rewritten_request,
                                &effective_model,
                                *protocol,
                                &rewrite,
                                &out_headers,
                                Some(out_body),
                                &selection,
                            )
                            .await
                        } else {
                            let overrides = crate::relay::Overrides {
                                body: Some(out_body),
                                headers: out_headers,
                            };
                            let send = crate::relay::call_with_overrides(
                                &selection.client,
                                &target,
                                &secret,
                                &rewritten_request,
                                &effective_model,
                                *protocol,
                                &overrides,
                                crate::relay::Timeouts {
                                    first_byte_seconds: if persistent
                                        .is_some_and(|context| !context.background)
                                    {
                                        crate::relay::PERSISTENT_TIMEOUT_SECONDS
                                    } else {
                                        snapshot.first_byte_timeout_seconds
                                    },
                                    stream_idle_seconds: snapshot.stream_idle_timeout_seconds,
                                },
                            );
                            let Some(result) = DrainWatch::until(drain, send).await else {
                                interrupted_attempt = Some(interrupted());
                                break 'rounds;
                            };
                            result.map(|(response, _)| response)
                        };
                        // Attribute proxy health from the attempt outcome. A
                        // connection-level transport failure or a 407 counts
                        // against the entry; any response that reached us (even
                        // an upstream 5xx) proves the proxy forwarded, so it
                        // clears the streak. A first-byte timeout means the proxy
                        // already forwarded and the upstream was slow — it must
                        // never damage a healthy proxy.
                        if provider.plugin_id.is_none() {
                            let proxy_latency = attempt_started.elapsed().as_millis() as i64;
                            match &upstream {
                                Ok(response) => {
                                    let proxy_ok = response.status()
                                        != StatusCode::PROXY_AUTHENTICATION_REQUIRED;
                                    state
                                        .proxies
                                        .record(
                                            &state.store,
                                            &selection,
                                            proxy_ok,
                                            proxy_latency,
                                            "proxy authentication required",
                                        )
                                        .await;
                                }
                                Err(error) => {
                                    if error.proxy_fault {
                                        state
                                            .proxies
                                            .record(
                                                &state.store,
                                                &selection,
                                                false,
                                                proxy_latency,
                                                &error.message,
                                            )
                                            .await;
                                    }
                                }
                            }
                        }
                        let response = match upstream {
                            Ok(response) => response,
                            Err(error) => {
                                retryable_failure = true;
                                state.routing_stats.record(
                                    route.id,
                                    provider.id,
                                    model,
                                    false,
                                    attempt_started.elapsed().as_millis() as i64,
                                );
                                // A first-byte timeout describes this request's
                                // upstream latency, not the key: cooling the key
                                // would lock a single-key channel out of every
                                // later request for 60 s ("no eligible provider
                                // key"). The other legs of the same address share
                                // the host and would wait out the same budget, so
                                // the walk moves on to the next address/candidate.
                                let timed_out = error.timed_out;
                                // A connection failure through a selected proxy
                                // entry says nothing about the key: cooling it
                                // would strand single-key providers for 60 s and
                                // defeat proxy rotation. Direct connect failures
                                // keep the existing cooldown semantics.
                                if !(timed_out
                                    || error.session_unavailable
                                    || selection.entry_id.is_some() && error.proxy_fault)
                                {
                                    state.key_health.lock().await.cooldowns.insert(
                                        key_id,
                                        chrono::Utc::now() + chrono::Duration::seconds(60),
                                    );
                                }
                                record_attempt(
                                    &state,
                                    crate::observability::NewAttempt {
                                        request_id: &request_id,
                                        provider_id: Some(provider.id),
                                        provider_key_id: Some(key_id),
                                        model,
                                        protocol: Some(protocol.as_str()),
                                        status: "retry",
                                        error: Some(&format!("{} ({endpoint})", error.message)),
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        latency_ms: attempt_started.elapsed().as_millis() as i64,
                                        bytes_to_upstream: sent_bytes,
                                        bytes_from_upstream: 0,
                                    },
                                )
                                .await;
                                if timed_out {
                                    continue 'addresses;
                                }
                                if !last_leg {
                                    continue 'legs;
                                }
                                continue 'addresses;
                            }
                        };
                        let first_byte_ms = attempt_started.elapsed().as_millis() as i64;
                        let request_first_byte_ms = guard.elapsed_ms();
                        if !response.status().is_success() {
                            state.routing_stats.record(
                                route.id,
                                provider.id,
                                model,
                                false,
                                first_byte_ms,
                            );
                        }
                        if !response.status().is_success() {
                            let status = response.status();
                            // 407 counts as retryable ONLY when the attempt went
                            // through a pool entry (proxy-auth fault → rotate
                            // nodes). A direct upstream's own 407 earns no extra
                            // round.
                            // 529 is the upstream "site is overloaded" status: it
                            // describes the moment, not the candidate, so it earns
                            // another round like the 5xx family.
                            let rejected = crate::relay::is_key_rejection(status);
                            let retry = status == StatusCode::TOO_MANY_REQUESTS
                                || status == StatusCode::REQUEST_TIMEOUT
                                || status.as_u16() == 529
                                || (selection.entry_id.is_some()
                                    && status == StatusCode::PROXY_AUTHENTICATION_REQUIRED)
                                || matches!(status.as_u16(), 500 | 502 | 503 | 504);
                            let endpoint_unsupported = matches!(status.as_u16(), 404 | 405 | 501);
                            let delay = response
                                .headers()
                                .get("retry-after")
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| value.parse::<u64>().ok())
                                .unwrap_or(0)
                                .min(snapshot.retry_after_cap_seconds);
                            let body = if snapshot.log_bodies && status.as_u16() != 407 {
                                let Some(body) = DrainWatch::until(
                                    drain,
                                    crate::relay::read_http_error_body(response),
                                )
                                .await
                                else {
                                    interrupted_attempt = Some(interrupted());
                                    break 'rounds;
                                };
                                body
                            } else {
                                None
                            };
                            if let Some(body) = &body {
                                upstream_bytes.record(body.len() as u64);
                            }
                            let error = crate::relay::http_attempt_error(
                                status,
                                endpoint,
                                body.as_deref(),
                                [&secret, &token],
                            );
                            record_attempt(
                                &state,
                                crate::observability::NewAttempt {
                                    request_id: &request_id,
                                    provider_id: Some(provider.id),
                                    provider_key_id: Some(key_id),
                                    model,
                                    protocol: Some(protocol.as_str()),
                                    status: if retry
                                        || rejected
                                        || !last_leg
                                        || !last_address
                                        || !last_candidate
                                        || endpoint_unsupported
                                    {
                                        "retry"
                                    } else {
                                        "failed"
                                    },
                                    error: Some(&error),
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: attempt_started.elapsed().as_millis() as i64,
                                    bytes_to_upstream: sent_bytes,
                                    bytes_from_upstream: upstream_bytes.total(),
                                },
                            )
                            .await;
                            if rejected {
                                rejected_keys.entry(scope).or_default().push(key_id);
                                continue;
                            }
                            if retry {
                                retryable_failure = true;
                                if status == StatusCode::TOO_MANY_REQUESTS {
                                    state.key_health.lock().await.cooldowns.insert(
                                        key_id,
                                        chrono::Utc::now() + chrono::Duration::seconds(60),
                                    );
                                    if delay > 0
                                        && DrainWatch::interrupted_sleep(
                                            drain,
                                            std::time::Duration::from_secs(delay),
                                        )
                                        .await
                                    {
                                        break 'rounds;
                                    }
                                }
                                if !last_leg {
                                    continue 'legs;
                                }
                                continue 'addresses;
                            }
                            // A rejection such as 400/422 describes this
                            // candidate/model pair, not the whole route: try the
                            // other leg, the provider's other addresses, then
                            // later candidates before failing the request. It is
                            // deterministic for the pair, so it never justifies
                            // an extra round in unlimited mode.
                            if !last_leg {
                                continue 'legs;
                            }
                            continue 'addresses;
                        }
                        if request.stream {
                            let feed = async {
                                let mut feed = if fake_stream {
                                    crate::relay::anthropic_replay(
                                        response,
                                        &state,
                                        model,
                                        &upstream_bytes,
                                    )
                                    .await?
                                } else {
                                    crate::relay::upstream_events(
                                        response,
                                        *protocol,
                                        snapshot.stream_idle_timeout_seconds,
                                        upstream_bytes.clone(),
                                    )
                                };
                                if snapshot.normalize_text_tool_calls && !request.tools.is_empty() {
                                    feed = crate::relay::normalize_text_stream(
                                        feed,
                                        request.tools.clone(),
                                        request.allowed_tools.clone(),
                                        request.tool_choice,
                                    );
                                }
                                crate::relay::admit_stream(
                                    feed,
                                    snapshot.retry_empty_stream && *protocol != Protocol::Gemini,
                                )
                                .await
                                .map_err(StreamPreparationError::Other)
                            }
                            .await;
                            let feed = match feed {
                                Ok(feed) => feed,
                                Err(StreamPreparationError::SubscriptionsUnavailable(
                                    event,
                                    usage,
                                )) => {
                                    return fail_admitted_subscription(
                                        &guard,
                                        &request_id,
                                        event,
                                        pricing,
                                        usage,
                                    )
                                    .await;
                                }
                                Err(StreamPreparationError::Other(message)) => {
                                    let retry =
                                        crate::relay::retryable_decode_error(*protocol, &message);
                                    retryable_failure |= retry;
                                    state.routing_stats.record(
                                        route.id,
                                        provider.id,
                                        model,
                                        false,
                                        first_byte_ms,
                                    );
                                    record_attempt(
                                        &state,
                                        crate::observability::NewAttempt {
                                            request_id: &request_id,
                                            provider_id: Some(provider.id),
                                            provider_key_id: Some(key_id),
                                            model,
                                            protocol: Some(protocol.as_str()),
                                            status: if retry { "retry" } else { "failed" },
                                            error: Some(&format!("{message} ({endpoint})")),
                                            input_tokens: 0,
                                            output_tokens: 0,
                                            latency_ms: attempt_started.elapsed().as_millis()
                                                as i64,
                                            bytes_to_upstream: sent_bytes,
                                            bytes_from_upstream: upstream_bytes.total(),
                                        },
                                    )
                                    .await;
                                    if !last_leg {
                                        continue 'legs;
                                    }
                                    continue 'addresses;
                                }
                            };
                            let first_byte_ms = attempt_started.elapsed().as_millis() as i64;
                            let request_first_byte_ms = guard.elapsed_ms();
                            let start = StreamEvent::Start {
                                id: request_id.clone(),
                                model: request.model.clone(),
                            };
                            // The streaming attempt row makes the serving provider and
                            // upstream model resolvable on the in-flight card; the
                            // stream overwrites it with the terminal outcome.
                            let attempt_id = guard
                                .begin_streaming_attempt(crate::observability::NewAttempt {
                                    request_id: &request_id,
                                    provider_id: Some(provider.id),
                                    provider_key_id: Some(key_id),
                                    model,
                                    protocol: Some(protocol.as_str()),
                                    status: "streaming",
                                    error: None,
                                    input_tokens: 0,
                                    output_tokens: 0,
                                    latency_ms: first_byte_ms,
                                    bytes_to_upstream: sent_bytes,
                                    bytes_from_upstream: 0,
                                })
                                .await
                                .inspect_err(|cause| {
                                    eprintln!("begin_streaming_attempt failed: {cause}")
                                })
                                .ok();
                            // First-byte timing is a real measurement already taken;
                            // persist it now so the live card can show TTFT and a
                            // generation-window speed while the body is still arriving.
                            let _ = state
                                .store
                                .set_request_first_byte(&request_id, request_first_byte_ms)
                                .await;
                            // The start hint fired before route selection, so a
                            // console read it triggered saw no provider/TTFT yet.
                            // Re-announce now that the serving attempt and the
                            // measured first byte are persisted — this is the
                            // in-flight card's only mid-stream re-read trigger.
                            state.announce_request();
                            let stream = stream_response(
                                inbound,
                                feed,
                                start,
                                crate::relay::StreamContext {
                                    store: state.store.clone(),
                                    live: state.live.clone(),
                                    attempt_id,
                                    routing_stats: state.routing_stats.clone(),
                                    conversation,
                                    route_id: route.id,
                                    request_id,
                                    provider_id: provider.id,
                                    provider_key_id: key_id,
                                    model: model.clone(),
                                    protocol: *protocol,
                                    pricing,
                                    guard,
                                    started: attempt_started,
                                    first_byte_ms,
                                    request_first_byte_ms,
                                    inflight: Some(inflight),
                                    log_bodies: snapshot.log_bodies,
                                    redactions: redactions.clone(),
                                    inbound_protocol,
                                    traffic: state.traffic.clone(),
                                    client_in,
                                    upstream_sent: sent_bytes,
                                    upstream_bytes: upstream_bytes.clone(),
                                    response_state: response_state
                                        .filter(|_| {
                                            response_context.as_ref().is_some_and(|context| {
                                                context.store || context.background
                                            })
                                        })
                                        .map(|lifecycle| (lifecycle.client_key, lifecycle.id)),
                                    response_context,
                                },
                            );
                            return with_privacy_warning(stream, privacy_warning.as_deref());
                        }
                        let result = match (persistent, poll_headers) {
                            (Some(_), Some(headers)) => {
                                match crate::relay::poll_persistent_response(
                                    &selection.client,
                                    &target,
                                    &secret,
                                    headers,
                                    response,
                                    std::time::Duration::from_secs(
                                        snapshot.first_byte_timeout_seconds,
                                    ),
                                    drain,
                                    &upstream_bytes,
                                )
                                .await
                                {
                                    crate::relay::PersistentResult::Finished(value) => Ok(value),
                                    crate::relay::PersistentResult::InterruptedByMaintenance => {
                                        interrupted_attempt = Some(interrupted());
                                        break 'rounds;
                                    }
                                }
                            }
                            (Some(_), None) => {
                                crate::relay::read_persistent_json(response, &upstream_bytes).await
                            }
                            (None, _) => response
                                .bytes()
                                .await
                                .map_err(|_| "invalid upstream JSON")
                                .and_then(|bytes| {
                                    upstream_bytes.record(bytes.len() as u64);
                                    serde_json::from_slice(&bytes)
                                        .map_err(|_| "invalid upstream JSON")
                                }),
                        };
                        let value = match result {
                            Ok(value) => value,
                            Err(message) => {
                                retryable_failure = true;
                                state.routing_stats.record(
                                    route.id,
                                    provider.id,
                                    model,
                                    false,
                                    first_byte_ms,
                                );
                                record_attempt(
                                    &state,
                                    crate::observability::NewAttempt {
                                        request_id: &request_id,
                                        provider_id: Some(provider.id),
                                        provider_key_id: Some(key_id),
                                        model,
                                        protocol: Some(protocol.as_str()),
                                        status: "retry",
                                        error: Some(&format!("{message} ({endpoint})")),
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        latency_ms: attempt_started.elapsed().as_millis() as i64,
                                        bytes_to_upstream: sent_bytes,
                                        bytes_from_upstream: upstream_bytes.total(),
                                    },
                                )
                                .await;
                                if !last_leg {
                                    continue 'legs;
                                }
                                if !last_address {
                                    continue 'addresses;
                                }
                                continue 'candidates;
                            }
                        };
                        let value =
                            match crate::plugin::rewrite_response(&state, model, &value).await {
                                Ok(value) => value,
                                Err(HookError::SubscriptionsUnavailable(event)) => {
                                    let decoded = if persistent.is_some() {
                                        crate::protocol::decode_persistent_response(value)
                                    } else {
                                        decode_response(*protocol, value)
                                    };
                                    return fail_admitted_subscription(
                                        &guard,
                                        &request_id,
                                        event,
                                        pricing,
                                        decoded.ok().map(ResponseUsage::from),
                                    )
                                    .await;
                                }
                                Err(HookError::Execution(message)) => {
                                    state.routing_stats.record(
                                        route.id,
                                        provider.id,
                                        model,
                                        false,
                                        first_byte_ms,
                                    );
                                    let _ = guard.complete("failed", 0, 0, None).await;
                                    return error(StatusCode::BAD_GATEWAY, message);
                                }
                            };
                        let decoded = if persistent.is_some() {
                            crate::protocol::decode_persistent_response(value)
                        } else {
                            decode_response(*protocol, value)
                        };
                        let mut decoded: ChatResponse = match decoded {
                            Ok(response) => response,
                            Err(message) => {
                                let retry =
                                    crate::relay::retryable_decode_error(*protocol, &message);
                                retryable_failure |= retry;
                                state.routing_stats.record(
                                    route.id,
                                    provider.id,
                                    model,
                                    false,
                                    first_byte_ms,
                                );
                                record_attempt(
                                    &state,
                                    crate::observability::NewAttempt {
                                        request_id: &request_id,
                                        provider_id: Some(provider.id),
                                        provider_key_id: Some(key_id),
                                        model,
                                        protocol: Some(protocol.as_str()),
                                        status: if retry { "retry" } else { "failed" },
                                        error: Some(&format!(
                                            "invalid upstream response ({endpoint}): {message}"
                                        )),
                                        input_tokens: 0,
                                        output_tokens: 0,
                                        latency_ms: attempt_started.elapsed().as_millis() as i64,
                                        bytes_to_upstream: 0,
                                        bytes_from_upstream: 0,
                                    },
                                )
                                .await;
                                if !last_leg {
                                    continue 'legs;
                                }
                                if !last_address {
                                    continue 'addresses;
                                }
                                continue 'candidates;
                            }
                        };
                        if snapshot.normalize_text_tool_calls && persistent.is_none() {
                            crate::relay::normalize_text_response(&mut decoded, &request);
                        }
                        // The reply is restored on the shared model, before any
                        // protocol encoder quotes it for the client.
                        crate::privacy::restore_response(&mut decoded, &redactions);
                        // Reasoning with nothing the client can use — no text,
                        // tool call or other content — is retryable under the
                        // same `retry_empty_stream` switch as the streaming
                        // path (issue #31). A deliberate stop (length, a
                        // content filter, a tool call) is never retried, and
                        // neither is a reply that carries no reasoning at all:
                        // an upstream may legitimately answer with nothing.
                        if snapshot.retry_empty_stream
                            && *protocol != Protocol::Gemini
                            && decoded.native_responses_output.is_none()
                            && decoded.finish_reason == crate::protocol::FinishReason::Stop
                            && decoded.text.trim().is_empty()
                            && decoded.content.iter().any(|block| {
                                matches!(
                                    block,
                                    crate::protocol::ContentBlock::AnthropicThinking(_)
                                        | crate::protocol::ContentBlock::OpenAIReasoning(_)
                                )
                            })
                            && !decoded.content.iter().any(|block| {
                                !matches!(
                                    block,
                                    crate::protocol::ContentBlock::Text(_)
                                        | crate::protocol::ContentBlock::AnthropicThinking(_)
                                        | crate::protocol::ContentBlock::OpenAIReasoning(_)
                                )
                            })
                        {
                            retryable_failure = true;
                            state.routing_stats.record(
                                route.id,
                                provider.id,
                                model,
                                false,
                                first_byte_ms,
                            );
                            record_attempt(
                                &state,
                                crate::observability::NewAttempt { request_id: &request_id,
                                provider_id: Some(provider.id),
                                provider_key_id: Some(key_id),
                                model,
                                protocol: Some(protocol.as_str()),
                                status: "retry",
                                error: Some(&format!(
                                    "upstream returned only reasoning, no text or tool calls ({endpoint})"
                                )),
                                input_tokens: decoded.input_tokens,
                                output_tokens: decoded.output_tokens,
                                latency_ms: attempt_started.elapsed().as_millis() as i64, bytes_to_upstream: 0, bytes_from_upstream: 0 },
                            )
                            .await;
                            if !last_leg {
                                continue 'legs;
                            }
                            if !last_address {
                                continue 'addresses;
                            }
                            continue 'candidates;
                        }
                        // Success telemetry only after the body decoded: headers alone
                        // must not mark the candidate healthy or sticky.
                        let upstream_succeeded = decoded.finish_reason
                            != crate::protocol::FinishReason::Other
                            || (*protocol != Protocol::OpenAIResponses
                                && inbound != InboundProtocol::OpenAIResponses);
                        state.routing_stats.record(
                            route.id,
                            provider.id,
                            model,
                            upstream_succeeded,
                            first_byte_ms,
                        );
                        state.routing_stats.record_conversation(
                            conversation,
                            provider.id,
                            model,
                            upstream_succeeded,
                        );
                        let _ = state
                            .store
                            .set_request_details(
                                &request_id,
                                request_first_byte_ms,
                                decoded.cached_tokens,
                                decoded.cache_write_tokens,
                                decoded.reasoning_tokens,
                            )
                            .await;
                        let cost = pricing.charge(
                            decoded.input_tokens,
                            decoded.output_tokens,
                            decoded.cached_tokens,
                            decoded.cache_write_tokens,
                        );
                        let input_tokens = decoded.input_tokens;
                        let output_tokens = decoded.output_tokens;
                        let mut decoded = Some(decoded);
                        // Encode the client-facing reply first so its byte length
                        // is persisted with the terminal outcome. A Responses
                        // transaction still decides completion versus cancellation
                        // inside `json_response` before accounting.
                        let (response, out_bytes) = if inbound == InboundProtocol::OpenAIResponses {
                            json_response(
                                InboundProtocol::OpenAIResponses,
                                ChatResponse {
                                    id: request_id.clone(),
                                    ..decoded.take().unwrap()
                                },
                                response_context.as_ref(),
                                response_state
                                    .as_ref()
                                    .map(|lifecycle| (lifecycle.client_key, lifecycle.id.clone())),
                                &state,
                            )
                            .await
                        } else {
                            json_response(
                                inbound,
                                ChatResponse {
                                    id: request_id.clone(),
                                    ..decoded.unwrap()
                                },
                                response_context.as_ref(),
                                response_state
                                    .as_ref()
                                    .map(|lifecycle| (lifecycle.client_key, lifecycle.id.clone())),
                                &state,
                            )
                            .await
                        };
                        guard.remember_client_bytes(client_in, out_bytes);
                        state
                            .traffic
                            .record_business(crate::traffic::Direction::ToClient, out_bytes);
                        let status = match response.status() {
                            StatusCode::CONFLICT => "cancelled",
                            status if !status.is_success() => "failed",
                            _ if !upstream_succeeded => "failed",
                            _ => "success",
                        };
                        record_attempt(
                            &state,
                            crate::observability::NewAttempt {
                                request_id: &request_id,
                                provider_id: Some(provider.id),
                                provider_key_id: Some(key_id),
                                model,
                                protocol: Some(protocol.as_str()),
                                status,
                                error: if status == "success" {
                                    None
                                } else if !upstream_succeeded {
                                    Some("upstream response failed")
                                } else {
                                    Some("response finalization did not complete")
                                },
                                input_tokens,
                                output_tokens,
                                latency_ms: attempt_started.elapsed().as_millis() as i64,
                                bytes_to_upstream: sent_bytes,
                                bytes_from_upstream: upstream_bytes.total(),
                            },
                        )
                        .await;
                        if guard
                            .complete(status, input_tokens, output_tokens, cost)
                            .await
                            .is_err()
                        {
                            return error(
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "request settlement unavailable",
                            );
                        }
                        return with_privacy_warning(response, privacy_warning.as_deref());
                    }
                }
            }
        }
        if max_attempts != 0 {
            break;
        }
        if quota_error.is_some() {
            break;
        }
        if attempts_used > attempts_before_round {
            if !retryable_failure {
                break;
            }
            // Every candidate failed this round; wait before the next round so
            // an all-down upstream is not hammered. Retry-After and key cooldowns
            // are still honored inside the round.
            if DrainWatch::interrupted_sleep(drain, std::time::Duration::from_secs(5)).await {
                break;
            }
            continue;
        }
        // No attempt ran: every key is cooling down (429/transport errors). Wait
        // for the earliest cooldown to expire and try again; without any cooldown
        // the candidates are permanently unavailable (no key / all excluded).
        match next_ready {
            Some(until) => {
                let wait = (until - chrono::Utc::now())
                    .to_std()
                    .unwrap_or(std::time::Duration::from_secs(1))
                    .clamp(
                        std::time::Duration::from_secs(1),
                        std::time::Duration::from_secs(60),
                    );
                if DrainWatch::interrupted_sleep(drain, wait).await {
                    break;
                }
            }
            None => break,
        }
    }
    if let Some(lifecycle) = &response_state
        && drain.is_some_and(DrainWatch::interrupted)
    {
        return lifecycle
            .finish_drain(&state, Some(&guard), interrupted_attempt)
            .await;
    }
    if let Some(message) = quota_error {
        let _ = guard.complete("quota_denied", 0, 0, None).await;
        return error(StatusCode::TOO_MANY_REQUESTS, message);
    }
    if let Some(remaining) = budget_stopped {
        // The request-level row has no provider on purpose: no channel failed
        // here, the configured budget ran out before those candidates were
        // contacted. It carries only counters and the requested model.
        let detail = if remaining > 0 {
            format!("{remaining} candidate(s) were not tried")
        } else {
            "the last candidate was not fully tried".to_string()
        };
        let message = format!(
            "attempt budget exhausted: {attempts_used} of {max_attempts} attempts used; {detail}"
        );
        record_attempt(
            &state,
            crate::observability::NewAttempt {
                request_id: &request_id,
                provider_id: None,
                provider_key_id: None,
                model: &request.model,
                protocol: None,
                status: "failed",
                error: Some(&message),
                input_tokens: 0,
                output_tokens: 0,
                latency_ms: 0,
                bytes_to_upstream: 0,
                bytes_from_upstream: 0,
            },
        )
        .await;
        let _ = guard.complete("failed", 0, 0, None).await;
        return error(StatusCode::SERVICE_UNAVAILABLE, message);
    }
    if attempts_used == 0
        && !other_local_failure
        && let Some(reason) = conversion
    {
        // Quota has already been reserved. Settle it before reporting a client error.
        if guard.complete("invalid", 0, 0, None).await.is_err() {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "request settlement unavailable",
            );
        }
        return error(StatusCode::BAD_REQUEST, reason);
    }
    let _ = guard.complete("failed", 0, 0, None).await;
    // Every candidate that could produce an attempt did so and failed; the
    // upstreams answered, so this must not read as "all channels unavailable".
    let message = if attempts_used == 0 && persistent.is_some() {
        "persistent reasoning requires an available Responses-only HTTP provider".to_string()
    } else if attempts_used == 0 {
        "no upstream attempt could be started".to_string()
    } else {
        format!("all {attempts_used} upstream attempt(s) failed")
    };
    error(StatusCode::SERVICE_UNAVAILABLE, message)
}
/// Attempt records are observability: a write failure is logged and the
/// request continues, exactly like the streaming path. Returning 500 here
/// used to discard already-successful upstream replies.
async fn record_attempt(state: &AppState, attempt: crate::observability::NewAttempt<'_>) {
    let request_id = attempt.request_id.to_owned();
    if let Err(cause) = state.store.record_attempt(attempt).await {
        eprintln!("record_attempt failed for {request_id}: {cause}");
    }
}
pub fn glob(pattern: &str, value: &str) -> bool {
    let (pattern, value) = (pattern.as_bytes(), value.as_bytes());
    let (mut p, mut v, mut star, mut retry) = (0, 0, None, 0);
    while v < value.len() {
        if p < pattern.len() && pattern[p] == value[v] {
            p += 1;
            v += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some(p);
            p += 1;
            retry = v;
        } else if let Some(position) = star {
            retry += 1;
            v = retry;
            p = position + 1;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}
