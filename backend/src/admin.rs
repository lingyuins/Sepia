use crate::store::{AdminSession, ProviderListDetails, UserRole};
use crate::updates::ProviderUpdate;
use crate::{NewProvider, NewRoute, UpsertClientKey, server::AppState};
use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, FromRequest, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
    routing::{get, post, put},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::convert::Infallible;
pub struct PasswordLoginLimiter {
    attempts: std::sync::Mutex<
        std::collections::HashMap<(std::net::IpAddr, String), (u32, std::time::Instant)>,
    >,
    by_ip: std::sync::Mutex<std::collections::HashMap<std::net::IpAddr, (u32, std::time::Instant)>>,
    verifications: std::sync::Arc<tokio::sync::Semaphore>,
    admissions: std::sync::Arc<tokio::sync::Semaphore>,
}
impl Default for PasswordLoginLimiter {
    fn default() -> Self {
        Self {
            attempts: Default::default(),
            by_ip: Default::default(),
            verifications: std::sync::Arc::new(tokio::sync::Semaphore::new(4)),
            admissions: std::sync::Arc::new(tokio::sync::Semaphore::new(36)),
        }
    }
}
struct LoginReservation {
    limiter: std::sync::Arc<PasswordLoginLimiter>,
    account: (std::net::IpAddr, String),
    ip: std::net::IpAddr,
    account_started: std::time::Instant,
    ip_started: std::time::Instant,
    retain: bool,
}
impl LoginReservation {
    fn retain_failure(&mut self) {
        self.retain = true;
    }
}
impl Drop for LoginReservation {
    fn drop(&mut self) {
        if self.retain {
            return;
        }
        if let Ok(mut attempts) = self.limiter.attempts.lock()
            && let Some((count, started)) = attempts.get_mut(&self.account)
            && *started == self.account_started
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                attempts.remove(&self.account);
            }
        }
        if let Ok(mut by_ip) = self.limiter.by_ip.lock()
            && let Some((count, started)) = by_ip.get_mut(&self.ip)
            && *started == self.ip_started
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                by_ip.remove(&self.ip);
            }
        }
    }
}
struct LoginPermit {
    verification: Option<tokio::sync::OwnedSemaphorePermit>,
    _admission: tokio::sync::OwnedSemaphorePermit,
    reservation: LoginReservation,
}
impl LoginPermit {
    fn take_verification(&mut self) -> tokio::sync::OwnedSemaphorePermit {
        self.verification
            .take()
            .expect("verification permit used once")
    }
    fn retain_failure(&mut self) {
        self.reservation.retain_failure();
    }
}
impl PasswordLoginLimiter {
    async fn acquire(
        self: &std::sync::Arc<Self>,
        ip: std::net::IpAddr,
        username: &str,
    ) -> Option<LoginPermit> {
        let admission = self.admissions.clone().try_acquire_owned().ok()?;
        let now = std::time::Instant::now();
        let window = std::time::Duration::from_secs(60);
        let account = (ip, crate::crypto::token_hash(username));
        let account_started;
        let ip_started;
        {
            let mut attempts = self.attempts.lock().unwrap();
            let mut by_ip = self.by_ip.lock().unwrap();
            attempts.retain(|_, (_, started)| now.duration_since(*started) < window);
            by_ip.retain(|_, (_, started)| now.duration_since(*started) < window);
            if by_ip.len() >= 4096 && !by_ip.contains_key(&ip)
                || attempts
                    .get(&account)
                    .is_some_and(|(count, _)| *count >= 10)
                || by_ip.get(&ip).is_some_and(|(count, _)| *count >= 30)
            {
                return None;
            }
            if attempts.len() >= 4096 && !attempts.contains_key(&account) {
                return None;
            }
            account_started = {
                let entry = attempts.entry(account.clone()).or_insert((0, now));
                entry.0 += 1;
                entry.1
            };
            ip_started = {
                let entry = by_ip.entry(ip).or_insert((0, now));
                entry.0 += 1;
                entry.1
            };
        }
        let reservation = LoginReservation {
            limiter: self.clone(),
            account,
            ip,
            account_started,
            ip_started,
            retain: false,
        };
        let verification = self.verifications.clone().acquire_owned().await.ok()?;
        Some(LoginPermit {
            verification: Some(verification),
            _admission: admission,
            reservation,
        })
    }
}
#[derive(Deserialize)]
struct UserInput {
    username: String,
    password: String,
    role: UserRole,
}
#[derive(Deserialize)]
struct RoleInput {
    role: UserRole,
}
#[derive(Deserialize)]
struct PasswordInput {
    password: String,
}

fn default_true() -> bool {
    true
}
fn default_group() -> String {
    "official".into()
}
#[derive(Deserialize)]
pub struct Credentials {
    username: String,
    password: String,
}
#[derive(Deserialize)]
pub struct Bootstrap {
    username: String,
    password: String,
    token: String,
    /// `primary` (default) or `replica`; see `replication.rs`.
    #[serde(default)]
    site_role: Option<String>,
}
#[derive(Deserialize)]
pub struct ProviderInput {
    name: String,
    protocol: crate::ProviderProtocol,
    endpoint: String,
    models: Vec<String>,
    secret: String,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    key_models: Vec<KeyModelsInput>,
    #[serde(default)]
    key_updates: Vec<ProviderKeyUpdateInput>,
    #[serde(default)]
    key_replacements: Vec<crate::store::ProviderKeyReplacement>,
    #[serde(default)]
    removed_key_ids: Vec<i64>,
    #[serde(default = "default_group")]
    group_id: String,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default, deserialize_with = "double_option")]
    plugin_id: Option<Option<String>>,
    /// Outbound proxy pool binding: omitted keeps the stored value (create:
    /// direct), null clears it, a value binds the pool.
    #[serde(default, deserialize_with = "double_option")]
    proxy_pool_id: Option<Option<i64>>,
    #[serde(default = "default_mode")]
    mode: String,
    /// When supplied, the first address takes precedence over the legacy
    /// top-level endpoint for both discovery and storage, even in single mode.
    #[serde(default)]
    endpoints: Vec<ProviderEndpointInput>,
    /// Built-in outbound request rewriting (headers/params/prompt/defaults).
    #[serde(default)]
    headers: Vec<crate::rewrite::HeaderRule>,
    #[serde(default)]
    param_replace: Vec<crate::rewrite::ParamReplaceRule>,
    #[serde(default)]
    prompt_replace: Vec<crate::rewrite::PromptReplaceRule>,
    #[serde(default)]
    param_defaults: Vec<crate::rewrite::ParamDefaultRule>,
    /// Health monitor toggle, folded into the save so one user action is one
    /// write and one runtime refresh. Omitted leaves the stored monitor row
    /// untouched, so callers that predate it never move the monitor.
    #[serde(default)]
    monitor: Option<bool>,
}
#[derive(Deserialize)]
pub struct ProviderPreviewInput {
    protocol: crate::ProviderProtocol,
    endpoint: String,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    plugin_id: Option<String>,
    /// Preview discovery may run through a pool before the provider is saved.
    #[serde(default)]
    proxy_pool_id: Option<i64>,
    /// Draft static request headers for this preview; omitted means none.
    #[serde(default)]
    headers: Option<Vec<crate::rewrite::HeaderRule>>,
}
#[derive(Deserialize, Clone)]
pub struct KeyModelsInput {
    secret: String,
    models: Vec<String>,
}
#[derive(Deserialize, Clone)]
struct ProviderKeyUpdateInput {
    id: i64,
    models: Option<Vec<String>>,
}
#[derive(Deserialize, Clone)]
pub struct ProviderEndpointInput {
    #[serde(default, deserialize_with = "double_option")]
    id: Option<Option<i64>>,
    endpoint: String,
    #[serde(default)]
    endpoint_requires_edit: bool,
    #[serde(default)]
    secrets: Vec<String>,
    #[serde(default)]
    key_models: Vec<KeyModelsInput>,
}
fn default_mode() -> String {
    "single".into()
}
/// Explicit weights (even an empty list) must cover every candidate; omitting
/// the field (`None`) leaves stored weights or defaults untouched.
fn validate_route_input_weights(candidates: usize, weights: Option<&[i64]>) -> Result<(), String> {
    if let Some(weights) = weights
        && weights.len() != candidates
    {
        return Err("weights must match candidates".into());
    }
    Ok(())
}
#[derive(Deserialize)]
pub struct ProviderKeyModelsUpdate {
    models: Option<Vec<String>>,
}
#[derive(Deserialize, Default)]
pub struct ProviderTestInput {
    protocol: Option<crate::ProviderProtocol>,
    endpoint: Option<String>,
    secret: Option<String>,
    #[serde(default)]
    key_index: Option<usize>,
    #[serde(default)]
    key_id: Option<i64>,
    #[serde(default)]
    plugin_id: Option<String>,
    // One-shot detection override: missing keeps the stored binding, null
    // forces direct, a value selects that pool for this probe only.
    #[serde(default, deserialize_with = "double_option")]
    proxy_pool_id: Option<Option<i64>>,
    /// Draft static headers for this test/probe only: omitted keeps the
    /// stored headers, an explicit empty list clears them.
    #[serde(default)]
    headers: Option<Vec<crate::rewrite::HeaderRule>>,
}
#[derive(Deserialize, Default)]
pub struct ProviderProbeInput {
    model: Option<String>,
    #[serde(flatten)]
    test: ProviderTestInput,
}
impl ProviderTestInput {
    /// A catalog test against one saved key (by id, or the first key of the
    /// first address when `None`): no draft secret, endpoint, protocol or
    /// header override. The MCP surface only tests stored configuration.
    pub(crate) fn for_saved_key(key_id: Option<i64>) -> Self {
        Self {
            key_id,
            ..Default::default()
        }
    }
}
impl ProviderProbeInput {
    /// An inference probe of `model` (the provider's first model when `None`)
    /// through a saved key; see [`ProviderTestInput::for_saved_key`].
    pub(crate) fn for_saved_key(model: Option<String>, key_id: Option<i64>) -> Self {
        Self {
            model,
            test: ProviderTestInput::for_saved_key(key_id),
        }
    }
}
#[derive(Deserialize)]
struct FingerprintInput {
    model: String,
}
#[derive(Deserialize)]
struct ContextProbeInput {
    model: String,
    #[serde(default)]
    key_id: Option<i64>,
}
#[derive(Deserialize)]
pub struct RouteInput {
    slug: String,
    name: String,
    description: String,
    patterns: Vec<String>,
    candidates: Vec<(i64, String)>,
    #[serde(default)]
    is_default: bool,
    #[serde(default = "default_true")]
    list_members: bool,
    #[serde(default = "default_true")]
    enabled: bool,
    /// Ordering strategy id; omitted keeps the default `priority`.
    #[serde(default)]
    strategy: Option<String>,
    /// Per-candidate weights parallel to `candidates`; omitted defaults to 1.
    #[serde(default)]
    weights: Option<Vec<i64>>,
    /// Per-route attempt-budget override. Three-state: omitted preserves the
    /// stored value (imports and partial edits never clear it), null clears it
    /// (inherit the gateway setting), 0-64 sets it (0 = unlimited).
    #[serde(default, deserialize_with = "double_option")]
    max_attempts: Option<Option<i64>>,
    /// Built-in outbound request rewriting; overrides the provider's rules.
    #[serde(default)]
    headers: Vec<crate::rewrite::HeaderRule>,
    #[serde(default)]
    param_replace: Vec<crate::rewrite::ParamReplaceRule>,
    #[serde(default)]
    prompt_replace: Vec<crate::rewrite::PromptReplaceRule>,
    #[serde(default)]
    param_defaults: Vec<crate::rewrite::ParamDefaultRule>,
}
/// Deserialize a three-state optional field: missing → None, null → Some(None),
/// value → Some(Some(value)).
fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    Ok(Some(Option::deserialize(deserializer)?))
}
#[derive(Deserialize)]
pub struct PriceInput {
    provider_id: i64,
    model: String,
    input_price_micros: i64,
    output_price_micros: i64,
    #[serde(default)]
    cache_read_price_micros: i64,
    #[serde(default)]
    cache_write_price_micros: i64,
}
#[derive(Deserialize)]
pub struct KeyInput {
    name: String,
    models: Vec<String>,
    #[serde(default)]
    token_limit: i64,
    #[serde(default)]
    max_amount_micros: i64,
    #[serde(default)]
    rpm: i64,
    #[serde(default)]
    tpm: i64,
    expires_at: Option<String>,
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    mcp_enabled: Option<bool>,
    #[serde(default)]
    mcp_write: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    policy: Option<crate::policy::ClientPolicy>,
}
fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error":{"message":message.into()}}))).into_response()
}
pub(crate) fn session_cookie(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::COOKIE)?
        .to_str()
        .ok()?
        .split(';')
        .find_map(|part| part.trim().strip_prefix("sepia_session="))
}
async fn status(State(state): State<AppState>) -> Response {
    match state.store.initialized().await {
        Ok(initialized) => {
            // The theme shared by every console of this gateway is public:
            // the sign-in page shows it before any session exists. A settings
            // read that fails here only withholds the theme; a sign-in that
            // cannot read settings fails on its own terms afterwards.
            let theme = state
                .store
                .settings()
                .await
                .ok()
                .and_then(|settings| crate::Store::shared_theme_value(&settings));
            Json(json!({"initialized":initialized, "theme": theme})).into_response()
        }
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn bootstrap(State(state): State<AppState>, Json(input): Json<Bootstrap>) -> Response {
    let site_role = match input
        .site_role
        .as_deref()
        .map(crate::replication::SiteRole::parse)
    {
        None => None,
        Some(Some(role)) => Some(role),
        Some(None) => {
            return error(
                StatusCode::BAD_REQUEST,
                "site_role must be primary or replica",
            );
        }
    };
    match state
        .store
        .bootstrap_with_role(
            &input.username,
            &input.password,
            &input.token,
            &state.bootstrap_token,
            site_role,
        )
        .await
    {
        Ok(()) => {
            if let Err(error) = crate::bootstrap::remove_token(&state.data_directory).await {
                eprintln!("failed to remove bootstrap token file after initialization: {error}");
            }
            Json(json!({"initialized":true})).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn login(
    State(state): State<AppState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(input): Json<Credentials>,
) -> Response {
    let ip = crate::client_ip::client_ip(&headers, peer.ip(), state.trusted_proxy);
    let limiter = state.password_login_limiter.clone();
    let Some(mut permit) = limiter.acquire(ip, &input.username).await else {
        return error(StatusCode::TOO_MANY_REQUESTS, "too many login attempts");
    };
    match state
        .store
        .login_bounded(&input.username, &input.password, permit.take_verification())
        .await
    {
        Ok((token, role)) => Response::builder()
            .header(
                header::SET_COOKIE,
                format!(
                    "sepia_session={token}; HttpOnly; SameSite=Strict; Path=/; Max-Age=43200{}",
                    if state.secure_cookie { "; Secure" } else { "" }
                ),
            )
            .body(
                Json(json!({"authenticated":true,"username":input.username,"role":role}))
                    .into_response()
                    .into_body(),
            )
            .unwrap(),
        Err(message) => {
            if message == "invalid credentials" {
                permit.retain_failure();
            }
            error(StatusCode::UNAUTHORIZED, message)
        }
    }
}

pub(crate) async fn verify_current_password(
    state: &AppState,
    headers: &HeaderMap,
    peer: std::net::IpAddr,
    username: &str,
    password: &str,
) -> Result<(), StatusCode> {
    let ip = crate::client_ip::client_ip(headers, peer, state.trusted_proxy);
    let limiter = state.password_login_limiter.clone();
    let Some(mut permit) = limiter.acquire(ip, username).await else {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    };
    match state
        .store
        .verify_console_password_bounded(username, password, permit.take_verification())
        .await
    {
        Ok((UserRole::Admin, _)) => Ok(()),
        Ok(_) => Err(StatusCode::FORBIDDEN),
        Err(message) if message == "invalid credentials" => {
            permit.retain_failure();
            Err(StatusCode::UNAUTHORIZED)
        }
        Err(_) => Err(StatusCode::INTERNAL_SERVER_ERROR),
    }
}
async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Some(token) = session_cookie(&headers) {
        let _ = state.store.logout(token).await;
    }
    Response::builder()
        .header(
            header::SET_COOKIE,
            format!(
                "sepia_session=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0{}",
                if state.secure_cookie { "; Secure" } else { "" }
            ),
        )
        .body(axum::body::Body::empty())
        .unwrap()
}
async fn session(State(state): State<AppState>, headers: HeaderMap) -> Response {
    match session_cookie(&headers) {
        Some(token) => match state.store.session(token).await {
            Ok(Some(session)) => Json(json!({
            "username":session.username,
            "role":session.role,
            "can_edit":session.role.can_edit(),
            "site_role":state.store.site_role().await.as_str()
            }))
            .into_response(),
            _ => error(StatusCode::UNAUTHORIZED, "invalid session"),
        },
        None => error(StatusCode::UNAUTHORIZED, "missing session"),
    }
}
async fn auth(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if request.method() != axum::http::Method::GET
        && let Some(origin) = request
            .headers()
            .get("origin")
            .and_then(|value| value.to_str().ok())
    {
        let host = request
            .headers()
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let allowed = ["http://localhost:5173", "http://127.0.0.1:5173"].contains(&origin)
            || origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
                == Some(host);
        if !allowed {
            return error(StatusCode::FORBIDDEN, "management origin rejected");
        }
    }
    let Some(token) = session_cookie(request.headers()) else {
        return error(StatusCode::UNAUTHORIZED, "missing session");
    };
    match state.store.session(token).await {
        Ok(Some(session)) => {
            if request.method() != axum::http::Method::GET {
                // The router is nested under /api/v1, so axum strips that prefix
                // from the URI seen here; accept both forms defensively.
                let raw = request.uri().path();
                let path = raw.strip_prefix("/api/v1").unwrap_or(raw);
                // A replica mirrors its primary's configuration: every
                // management write outside the site-local paths is refused
                // (`replication::replica_allows`); read-only roles below
                // still see their own message.
                if !crate::replication::replica_allows(request.method(), path)
                    && state.store.site_role().await == crate::replication::SiteRole::Replica
                {
                    return crate::replication::replica_readonly_response();
                }
                let admin_only = path.starts_with("/backups")
                    || path.starts_with("/users")
                    || path.starts_with("/settings")
                    || path.starts_with("/auth/totp/")
                    || path.starts_with("/update")
                    || path == "/database"
                    || path.starts_with("/database/")
                    || path.starts_with("/ai/pool")
                    || path == "/keys"
                    || path.starts_with("/keys/")
                    || path.starts_with("/plugins/")
                    || path.starts_with("/proxy-pools")
                    || (path.starts_with("/requests")
                        && request.method() == axum::http::Method::DELETE)
                    || (path == "/routes" && request.method() == axum::http::Method::DELETE);
                if admin_only && session.role != UserRole::Admin {
                    return error(StatusCode::FORBIDDEN, "administrator role required");
                }
                // Passkey self-service: every role manages its own
                // credentials (register/delete own passkeys).
                let self_service = path.starts_with("/auth/passkey/register/")
                    || path == "/passkeys"
                    || path.starts_with("/passkeys/");
                if !admin_only && !self_service && !session.role.can_edit() {
                    return error(StatusCode::FORBIDDEN, "read-only role");
                }
            }
            let mut request = request;
            request.extensions_mut().insert(session);
            next.run(request).await
        }
        _ => error(StatusCode::UNAUTHORIZED, "invalid session"),
    }
}
#[derive(Deserialize)]
struct BackupRecoveryInput {
    recovery_password: String,
}
#[derive(Deserialize)]
struct BackupConfigInput {
    enabled: bool,
    daily_time: String,
    include_bodies: bool,
    keep_daily: usize,
    keep_weekly: usize,
    keep_monthly: usize,
    max_bytes: u64,
}
#[derive(Deserialize)]
struct BackupCreateInput {
    include_bodies: bool,
}
#[derive(Deserialize)]
struct BackupRemoteEnabledInput {
    enabled: bool,
}
#[derive(Deserialize)]
struct BackupRemoteHostKeyInput {
    host: String,
    #[serde(default)]
    port: Option<u16>,
}
fn admin_only(session: &AdminSession) -> Option<Response> {
    (session.role != UserRole::Admin)
        .then(|| error(StatusCode::FORBIDDEN, "administrator role required"))
}
/// Shared internal-error answer of the site-role endpoints.
pub(crate) fn site_internal_error(message: impl Into<String>) -> Response {
    error(StatusCode::INTERNAL_SERVER_ERROR, message)
}

// --- Primary / replica site roles (`replication.rs`) ---

async fn site_value(state: &AppState, session: &AdminSession) -> Result<Value, String> {
    let link = state
        .store
        .replica_link(&state.keys)
        .await?
        .map(|(link, _)| link);
    let (providers, routes, keys) = state.store.comparison_counts().await?;
    let mut value = json!({
        "role": state.store.site_role().await.as_str(),
        "config_version": state.store.config_version().await?,
        "link": link,
        "local": {"providers": providers, "routes": routes, "keys": keys},
        "sync_interval_seconds": crate::replication::SYNC_INTERVAL.as_secs(),
    });
    let now = chrono::Utc::now();
    if let Some(link) = &link
        && let Some(object) = value.get_mut("link").and_then(Value::as_object_mut)
    {
        // The primary's state as this replica last saw it: `never` before the
        // first answer, `online` while it keeps answering, else `offline`.
        object.insert(
            "contact_state".into(),
            json!(crate::replication::presence(
                link.last_contact_at.as_deref(),
                now
            )),
        );
    }
    // Each replica's state as this primary last saw it. Every role gets the
    // counts; only administrators see which replicas they belong to.
    let config_version = value["config_version"].as_i64().unwrap_or(0);
    let pairings = state.store.pairings().await?;
    let (mut online, mut behind, mut outdated) = (0, 0, 0);
    let mut described = Vec::with_capacity(pairings.len());
    for pairing in &pairings {
        let is_online =
            crate::replication::presence(pairing.last_seen_at.as_deref(), now) == "online";
        let is_behind = pairing
            .sync_version
            .is_none_or(|version| version < config_version);
        let is_outdated = pairing
            .replica_version
            .as_deref()
            .is_some_and(|version| version != crate::self_update::CURRENT_VERSION);
        online += usize::from(is_online);
        behind += usize::from(is_behind);
        outdated += usize::from(is_outdated);
        let mut entry = serde_json::to_value(pairing).map_err(|e| e.to_string())?;
        entry["online"] = json!(is_online);
        entry["behind"] = json!(is_behind);
        entry["outdated"] = json!(is_outdated);
        described.push(entry);
    }
    value["replicas"] = json!({
        "total": pairings.len(),
        "online": online,
        "behind": behind,
        "outdated": outdated,
    });
    if session.role == UserRole::Admin {
        value["pairings"] = json!(described);
    }
    Ok(value)
}

/// `GET /api/v1/site`: this gateway's role, its link to a primary (a replica)
/// and, for administrators, the pairings it issued (a primary).
async fn site_status(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    match site_value(&state, &session).await {
        Ok(value) => Json(value).into_response(),
        Err(message) => site_internal_error(message),
    }
}

#[derive(Deserialize)]
struct SitePairInput {
    primary_url: String,
    token: String,
    #[serde(default)]
    confirm: bool,
}

/// `POST /api/v1/site/pair`: turns this gateway into a replica of the given
/// primary. An existing primary whose channels far outnumber the primary's is
/// only converted after the console re-posts with `confirm`.
async fn site_pair(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<SitePairInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::replication::pair_with_primary(
        &state,
        &input.primary_url,
        &input.token,
        input.confirm,
    )
    .await
    {
        Ok(outcome) => Json(json!({
            "status": outcome.status,
            "comparison": outcome.comparison,
            "link": outcome.link,
            "sync_error": outcome.sync_error,
        }))
        .into_response(),
        Err(crate::replication::PairError::InvalidUrl) => coded_error(
            StatusCode::BAD_REQUEST,
            "invalid_primary_url",
            "primary address must be an http(s) origin without credentials, query or fragment",
        ),
        Err(crate::replication::PairError::InvalidToken) => coded_error(
            StatusCode::BAD_REQUEST,
            "invalid_pairing_token",
            "pairing token must be a non-empty token without whitespace",
        ),
        Err(crate::replication::PairError::Primary(failure)) => coded_error(
            StatusCode::BAD_GATEWAY,
            &failure.code(),
            "the primary refused or could not answer the pairing request",
        ),
        Err(crate::replication::PairError::Storage(message)) => site_internal_error(message),
    }
}

/// `PUT /api/v1/site`: a replica stops mirroring and becomes a primary.
async fn site_promote(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    // A sync cycle in flight would still apply the primary's snapshot after
    // the promotion and drop whatever this site saved as a primary in
    // between. The promotion waits for the cycle to end; the next cycle
    // finds no replica link and does nothing.
    let _turn = crate::site_sync::sync_turn().await;
    match state.store.promote_to_primary().await {
        Ok(()) => Json(json!({"role": "primary", "link": null})).into_response(),
        Err(message) => site_internal_error(message),
    }
}

/// `POST /api/v1/site/sync`: a replica mirrors its primary now, whatever the
/// announced version. The sync runs as a job off this request; a second call
/// while it runs joins it.
async fn site_sync(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    if state.store.site_role().await != crate::replication::SiteRole::Replica {
        return coded_error(
            StatusCode::CONFLICT,
            "not_a_replica",
            "only a replica can sync with a primary",
        );
    }
    let snapshot = state.site_sync_jobs.start(|task_job| {
        let task_state = state.clone();
        async move {
            let outcome = crate::replication::sync_once(&task_state, true, Some(&task_job)).await;
            let ok = match &outcome {
                Ok(_) => true,
                Err(failure) => {
                    crate::replication::record_failure(&task_state, *failure).await;
                    false
                }
            };
            // The failure is recorded first, so the value's link carries
            // the code the console translates.
            let value = site_value(&task_state, &session)
                .await
                .ok()
                .map(|mut value| {
                    value["ok"] = json!(ok);
                    value
                });
            task_job.end(
                if ok { "done" } else { "failed" },
                value,
                outcome.err().map(|failure| failure.code()),
            );
        }
    });
    (StatusCode::ACCEPTED, Json(snapshot)).into_response()
}

/// `GET /api/v1/site/sync`: the newest manual sync job of this process,
/// `null` before any. Every role may follow the sync; the result's pairings
/// stay administrator-only as on `GET /api/v1/site`.
async fn site_sync_job(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    let Some(job) = state.site_sync_jobs.get() else {
        return Json(Value::Null).into_response();
    };
    let mut snapshot = serde_json::to_value(job.snapshot()).unwrap_or(Value::Null);
    if session.role != UserRole::Admin
        && let Some(result) = snapshot.get_mut("result").and_then(Value::as_object_mut)
    {
        result.remove("pairings");
    }
    Json(snapshot).into_response()
}

#[derive(Deserialize)]
struct PairingInput {
    name: String,
}

/// `POST /api/v1/site/pairings`: issues a pairing token; the token is
/// returned once and only its hash is stored.
async fn site_pairing_create(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<PairingInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    if state.store.site_role().await != crate::replication::SiteRole::Primary {
        return coded_error(
            StatusCode::CONFLICT,
            "not_a_primary",
            "only a primary issues pairings",
        );
    }
    let name = match crate::replication::validate_pairing_name(&input.name) {
        Ok(name) => name,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    let token = crate::crypto::random_token("sepia_replica_");
    let hash = crate::crypto::token_hash(&token);
    match state.store.create_pairing(&name, &hash).await {
        Ok(id) => (
            StatusCode::CREATED,
            Json(json!({"id": id, "name": name, "token": token})),
        )
            .into_response(),
        Err(message) => site_internal_error(message),
    }
}

/// `DELETE /api/v1/site/pairings/{id}`: revokes a pairing; the replica keeps
/// its last configuration and stops receiving updates.
async fn site_pairing_delete(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<i64>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match state.store.delete_pairing(id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error(StatusCode::NOT_FOUND, "pairing not found"),
        Err(message) => site_internal_error(message),
    }
}
/// An error whose reason the console can translate by `code`.
pub(crate) fn coded_error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    (
        status,
        Json(json!({"error":{"message":message.into(),"code":code}})),
    )
        .into_response()
}
fn remote_save_error(failure: crate::backup::RemoteSaveError) -> Response {
    use crate::backup::RemoteSaveError;
    match failure {
        RemoteSaveError::Rejected(rejected) => {
            coded_error(StatusCode::BAD_REQUEST, rejected.code, rejected.message)
        }
        RemoteSaveError::TooLarge => {
            error(StatusCode::BAD_REQUEST, "remote copy settings too large")
        }
        RemoteSaveError::Storage(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn backup_status(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    Json(json!({"configured":crate::backup::recovery_configured(&state.data_directory),"config":crate::backup::config(&state.data_directory),"schedule":crate::backup::schedule_status(&state.data_directory),"remotes":crate::backup::remote_status(&state.data_directory),"backups":crate::backup::status_backups(&state.data_directory,&state.backup_jobs),"creations":state.backup_jobs.creations().iter().map(|job| job.snapshot()).collect::<Vec<_>>()})).into_response()
}
async fn backup_remote_create(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<crate::backup::RemoteInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::create_remote(&state.data_directory, &state.keys, &input) {
        Ok(id) => (StatusCode::CREATED, Json(json!({"id": id}))).into_response(),
        Err(error) => remote_save_error(error),
    }
}
async fn backup_remote_update(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
    Json(input): Json<crate::backup::RemoteInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::update_remote(&state.data_directory, &state.keys, &id, &input) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => remote_save_error(error),
    }
}
async fn backup_remote_delete(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::delete_remote(&state.data_directory, &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => remote_save_error(error),
    }
}
async fn backup_remote_enabled(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
    Json(input): Json<BackupRemoteEnabledInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::set_remote_enabled(&state.data_directory, &id, input.enabled) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => remote_save_error(error),
    }
}
async fn backup_remote_host_key(
    Extension(session): Extension<AdminSession>,
    Json(input): Json<BackupRemoteHostKeyInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::sftp_host_key_fingerprint(&input.host, input.port.unwrap_or(22)).await {
        Ok(fingerprint) => Json(json!({"fingerprint": fingerprint})).into_response(),
        Err(rejected) => coded_error(StatusCode::BAD_REQUEST, rejected.code, rejected.message),
    }
}
async fn backup_recovery_setup(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<BackupRecoveryInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    // Deriving the wrap key is an Argon2 run; it stays off the async workers.
    let configured = {
        let (directory, keys, phrase) = (
            state.data_directory.clone(),
            state.keys.clone(),
            input.recovery_password.clone(),
        );
        // A disconnected request must not leave an old-key write running
        // past the restore's final check of the settings it will retain.
        let activity = state.maintenance().track();
        crate::backup::blocking(move || {
            let _activity = activity;
            crate::backup::configure_recovery(&directory, &keys, &phrase)
        })
        .await
    };
    match configured {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}
async fn backup_config(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<BackupConfigInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    let value = crate::backup::BackupConfig {
        enabled: input.enabled,
        daily_time: input.daily_time,
        include_bodies: input.include_bodies,
        keep_daily: input.keep_daily,
        keep_weekly: input.keep_weekly,
        keep_monthly: input.keep_monthly,
        max_bytes: input.max_bytes,
    };
    if value.enabled && !crate::backup::recovery_configured(&state.data_directory) {
        return error(
            StatusCode::BAD_REQUEST,
            "configure a backup recovery password first",
        );
    }
    match crate::backup::save_config(&state.data_directory, &value) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

async fn backup_create(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<BackupCreateInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    // The archive is written off the request: the answer is the job the
    // console follows through the status listing.
    match crate::backup::start_create(&state, input.include_bodies) {
        Ok(job) => (
            StatusCode::ACCEPTED,
            Json(json!({"create": job.snapshot()})),
        )
            .into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
async fn backup_verify(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
    Json(input): Json<BackupRecoveryInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::start_check(
        &state,
        &id,
        crate::backup::CheckKind::Verify,
        &input.recovery_password,
    ) {
        Ok(job) => (StatusCode::ACCEPTED, Json(json!({"check": job.snapshot()}))).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}
#[derive(Deserialize)]
struct BackupRestoreInput {
    recovery_password: String,
    confirm: bool,
}
#[derive(Deserialize)]
struct BackupImportBeginInput {
    total_bytes: u64,
    token: Option<String>,
}
#[derive(Deserialize)]
struct BackupImportFinishInput {
    upload_id: String,
    recovery_password: String,
    token: Option<String>,
}
#[derive(Deserialize)]
struct BackupImportChunkQuery {
    upload_id: String,
    offset: u64,
}

/// Largest archive the console accepts, independent of the inference body cap.
const BACKUP_IMPORT_LIMIT: u64 = 64 << 30;

fn valid_upload_id(id: &str) -> bool {
    // One spelling per file, including on case-insensitive filesystems.
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}
fn upload_part_path(directory: &std::path::Path, id: &str) -> std::path::PathBuf {
    directory.join("backups").join(format!(".upload-{id}.part"))
}

/// The bootstrap token of a recovery upload. A chunk's body is raw archive
/// bytes, so on a gateway without an administrator the token travels in a
/// header.
const BOOTSTRAP_TOKEN_HEADER: &str = "x-sepia-bootstrap-token";

fn header_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(BOOTSTRAP_TOKEN_HEADER)
        .and_then(|value| value.to_str().ok())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ImportCaller {
    Administrator,
    Recovery,
}

/// Every import endpoint requires one of two callers: an administrator
/// session, or — only while no administrator exists, so that a new gateway
/// can recover from a backup instead of creating a throwaway account — the
/// bootstrap token, the same secret that creates the first account. An
/// upload id alone authorises nothing.
async fn import_caller(
    state: &AppState,
    headers: &HeaderMap,
    token: Option<&str>,
) -> Result<ImportCaller, (StatusCode, &'static str)> {
    if let Some(token) = session_cookie(headers)
        && let Ok(Some(session)) = state.store.session(token).await
        && session.role == UserRole::Admin
    {
        return Ok(ImportCaller::Administrator);
    }
    if state.store.initialized().await.unwrap_or(true) {
        return Err((StatusCode::UNAUTHORIZED, "administrator role required"));
    }
    let supplied = token.unwrap_or_default();
    if supplied.is_empty()
        || crate::crypto::token_hash(supplied) != crate::crypto::token_hash(&state.bootstrap_token)
    {
        return Err((StatusCode::UNAUTHORIZED, "bootstrap token required"));
    }
    Ok(ImportCaller::Recovery)
}

/// Starts restoring a backup and returns the restore's id at once.
///
/// The restore runs as one task from the decrypt on: the phrase, the
/// snapshot's integrity and schema, and whether this installation can adopt
/// the backup's master key are all checked inside it, before the gateway is
/// frozen, and a failure there ends in the restore record as `failed` like
/// one later on. The import job of a recovery-mode upload starts it from
/// `backup_import.rs`.
pub(crate) async fn start_restore(
    state: AppState,
    backup_id: &str,
    recovery_password: &str,
) -> Result<String, (StatusCode, String)> {
    if let Err(message) = crate::backup::validate_id(backup_id) {
        return Err((StatusCode::BAD_REQUEST, message));
    }
    let backups = state.data_directory.join("backups");
    let archive = backups.join(format!("{backup_id}.sepia"));
    if !archive.is_file() {
        return Err((StatusCode::NOT_FOUND, "backup not found".into()));
    }
    let operation = state.maintenance().try_operation().map_err(|_| {
        (
            StatusCode::CONFLICT,
            crate::backup::operation_busy(
                &state,
                "a backup, restore or database transition is already in progress",
            ),
        )
    })?;
    let snapshot = backups.join(format!(".{backup_id}.restore.db"));
    let _ = std::fs::remove_file(&snapshot);
    // The record precedes the task: the console follows the restore through
    // it from the decrypt on, whatever ends it.
    let record = crate::restore::begin_restore(&state.data_directory, backup_id)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
    let restore_id = record.id.clone();
    let recovery_password = recovery_password.to_string();
    tokio::spawn(async move {
        let _ = crate::restore::restore_archive(
            state,
            crate::database_admin::LiveRuntime,
            record,
            archive,
            snapshot,
            &recovery_password,
            operation,
        )
        .await;
    });
    Ok(restore_id)
}

async fn backup_import_begin(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<BackupImportBeginInput>,
) -> Response {
    if input.total_bytes == 0 || input.total_bytes > BACKUP_IMPORT_LIMIT {
        return error(StatusCode::BAD_REQUEST, "backup file size is unsupported");
    }
    if let Err((status, message)) = import_caller(&state, &headers, input.token.as_deref()).await {
        return error(status, message);
    }
    let dir = state.data_directory.join("backups");
    if crate::private_file::ensure_directory(&dir).is_err() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup directory unavailable",
        );
    }
    // An upload nothing has been written to for a day was abandoned; a live
    // one keeps its file, so two uploads no longer discard each other.
    const ABANDONED_UPLOAD: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_prefix(".upload-"))
            .and_then(|name| name.strip_suffix(".part"))
            .filter(|id| valid_upload_id(id))
        else {
            continue;
        };
        let path = entry.path();
        let abandoned = || {
            std::fs::symlink_metadata(&path)
                .ok()
                .filter(|metadata| metadata.is_file())
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|idle| idle > ABANDONED_UPLOAD)
        };
        // Never take the writer away from a fresh upload. A resumed chunk
        // might have just finished, so recheck the age under the same guard.
        if abandoned()
            && let Some(_writer) = state.backup_import_jobs.try_writer(id)
            && abandoned()
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    let id = hex::encode(rand::random::<[u8; 16]>());
    let part = upload_part_path(&state.data_directory, &id);
    if crate::db_settings::write_private_file(&part, &[]).is_err() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup upload could not be started",
        );
    }
    Json(json!({"upload_id": id})).into_response()
}

async fn backup_import_chunk(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BackupImportChunkQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err((status, message)) = import_caller(&state, &headers, header_token(&headers)).await {
        return error(status, message);
    }
    if !valid_upload_id(&query.upload_id) {
        return error(StatusCode::NOT_FOUND, "backup upload not found");
    }
    // Declare the guard before the file so the descriptor closes first, even
    // on an early return. Never queue a chunk behind a pending finish.
    let Some(_writer) = state.backup_import_jobs.try_writer(&query.upload_id) else {
        return error(StatusCode::CONFLICT, "backup upload busy or sealed");
    };
    let part = upload_part_path(&state.data_directory, &query.upload_id);
    let Ok(current) = std::fs::metadata(&part) else {
        return error(StatusCode::NOT_FOUND, "backup upload not found");
    };
    // The offset is the uploader's resume position: a replayed or skipped
    // chunk can never append to the wrong place.
    if current.len() != query.offset || current.len() + body.len() as u64 > BACKUP_IMPORT_LIMIT {
        return error(StatusCode::CONFLICT, "backup upload offset mismatch");
    }
    let Ok(mut file) = std::fs::OpenOptions::new().append(true).open(&part) else {
        return error(StatusCode::NOT_FOUND, "backup upload not found");
    };
    if std::io::Write::write_all(&mut file, &body).is_err() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup upload write failed",
        );
    }
    Json(json!({"bytes": current.len() + body.len() as u64})).into_response()
}

async fn backup_import_finish(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<BackupImportFinishInput>,
) -> Response {
    let caller = match import_caller(&state, &headers, input.token.as_deref()).await {
        Ok(caller) => caller,
        Err((status, message)) => return error(status, message),
    };
    if !valid_upload_id(&input.upload_id) {
        return error(StatusCode::NOT_FOUND, "backup upload not found");
    }
    let part = upload_part_path(&state.data_directory, &input.upload_id);
    // Decrypting the whole archive to validate it takes as long as the
    // archive is large, so it runs as a job the console follows by upload id.
    match crate::backup_import::start_import(
        &state,
        &input.upload_id,
        part,
        &input.recovery_password,
        caller == ImportCaller::Recovery,
    )
    .await
    {
        Ok(job) => (StatusCode::ACCEPTED, Json(job.snapshot())).into_response(),
        Err(err) => match err.kind() {
            std::io::ErrorKind::AlreadyExists => {
                error(StatusCode::CONFLICT, "backup import already running")
            }
            std::io::ErrorKind::NotFound => error(StatusCode::NOT_FOUND, "backup upload not found"),
            _ => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "backup upload unavailable",
            ),
        },
    }
}

/// `GET /backups/import/{import_id}` — the import job by its random upload
/// id, readable without a session exactly like the restore record: a
/// recovery-mode import runs before any administrator exists, and the job
/// carries no key material.
async fn backup_import_status(
    State(state): State<AppState>,
    Path(import_id): Path<String>,
) -> Response {
    match state
        .backup_import_jobs
        .get(&import_id)
        .filter(|_| valid_upload_id(&import_id))
    {
        Some(job) => Json(job.snapshot()).into_response(),
        None => error(StatusCode::NOT_FOUND, "backup import not found"),
    }
}

async fn backup_import_abort(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BackupImportChunkQuery>,
) -> Response {
    if let Err((status, message)) = import_caller(&state, &headers, header_token(&headers)).await {
        return error(status, message);
    }
    if !valid_upload_id(&query.upload_id) {
        return StatusCode::NO_CONTENT.into_response();
    }
    let Some(_writer) = state.backup_import_jobs.try_writer(&query.upload_id) else {
        return error(StatusCode::CONFLICT, "backup upload busy or sealed");
    };
    let _ = std::fs::remove_file(upload_part_path(&state.data_directory, &query.upload_id));
    StatusCode::NO_CONTENT.into_response()
}

async fn backup_restore(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
    Json(input): Json<BackupRestoreInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    if !input.confirm {
        return error(StatusCode::BAD_REQUEST, "confirm the restore");
    }
    match start_restore(state, &id, &input.recovery_password).await {
        Ok(restore_id) => (
            StatusCode::ACCEPTED,
            Json(json!({"restore_id": restore_id, "phase": "decrypting"})),
        )
            .into_response(),
        Err((status, message)) => error(status, message),
    }
}

/// `GET /backups/restore/{id}` — progress by 256-bit id only, readable while
/// the gateway freezes and restarts. Carries no connection or key material.
async fn backup_restore_status(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match crate::restore::read_restore_state(&state.data_directory) {
        Ok(Some(record)) if valid_upload_id(&id) && record.id == id => Json(record).into_response(),
        _ => error(StatusCode::NOT_FOUND, "restore not found"),
    }
}

async fn backup_delete(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    // The archive is still being copied away in this process; deleting it
    // now would leave the record pointing at a missing file.
    if state.backup_jobs.is_running(&id) {
        return error(StatusCode::CONFLICT, "remote copy in progress");
    }
    // A check is still reading the archive in this process; deleting it
    // now would fail that check on a missing file.
    if state.backup_jobs.running_check(&id).is_some() {
        return error(StatusCode::CONFLICT, "check in progress");
    }
    match crate::backup::delete(&state.data_directory, &id) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::CONFLICT, e),
    }
}
async fn backup_download(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    if let Err(e) = crate::backup::validate_id(&id) {
        return error(StatusCode::BAD_REQUEST, e);
    }
    let path = state
        .data_directory
        .join("backups")
        .join(format!("{id}.sepia"));
    let Ok(file) = tokio::fs::File::open(path).await else {
        return error(StatusCode::NOT_FOUND, "backup not found");
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"sepia-backup.sepia\"",
            ),
        ],
        Body::from_stream(backup_download_stream(file)),
    )
        .into_response()
}

fn backup_download_stream(
    mut reader: impl tokio::io::AsyncRead + Unpin,
) -> impl futures_util::Stream<Item = std::io::Result<bytes::Bytes>> {
    async_stream::try_stream! {
        use tokio::io::AsyncReadExt;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            yield bytes::Bytes::copy_from_slice(&buffer[..n]);
        }
    }
}

async fn backup_restore_check(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
    Json(input): Json<BackupRecoveryInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::start_check(
        &state,
        &id,
        crate::backup::CheckKind::RestoreCheck,
        &input.recovery_password,
    ) {
        Ok(job) => (StatusCode::ACCEPTED, Json(json!({"check": job.snapshot()}))).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}

/// Cancels the running check of one record: the decrypt stops between two
/// chunks, nothing is left behind and the record stays as it was.
async fn backup_check_cancel(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Path(id): Path<String>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match state.backup_jobs.running_check(&id) {
        Some(job) => {
            job.cancel();
            (StatusCode::ACCEPTED, Json(json!({"check": job.snapshot()}))).into_response()
        }
        None => error(StatusCode::CONFLICT, "no backup check in progress"),
    }
}

async fn users(State(state): State<AppState>) -> Response {
    match state.store.users().await {
        Ok(users) => Json(json!({
            "users": users.iter().map(|user| json!({
                "id":user.id,"username":user.username,"role":user.role,"created_at":user.created_at
            })).collect::<Vec<_>>()
        }))
        .into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn create_user(State(state): State<AppState>, Json(input): Json<UserInput>) -> Response {
    match state
        .store
        .create_user(&input.username, &input.password, input.role)
        .await
    {
        Ok(user) => Json(json!({
            "id":user.id,"username":user.username,"role":user.role,"created_at":user.created_at
        }))
        .into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn set_user_role(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<RoleInput>,
) -> Response {
    match state.store.set_user_role(id, input.role).await {
        Ok(()) => Json(json!({"updated":true})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn reset_user_password(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<PasswordInput>,
) -> Response {
    match state.store.reset_user_password(id, &input.password).await {
        Ok(()) => Json(json!({"updated":true})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_user(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.delete_user(id).await {
        Ok(()) => Json(json!({"deleted":true})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn providers(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    let (providers, details) = match state.store.provider_list().await {
        Ok(list) => list,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let ProviderListDetails {
        mut keys,
        modes,
        mut endpoints,
        mut sync_states,
        mut monitors,
    } = details;
    let mut output = Vec::with_capacity(providers.len());
    for provider in providers {
        let Some(mode) = modes.get(&provider.id) else {
            continue;
        };
        let keys = keys.remove(&provider.id).unwrap_or_default();
        let endpoints = endpoints.remove(&provider.id).unwrap_or_default();
        let sync = sync_states
            .remove(&provider.id)
            .unwrap_or((false, None, String::new()));
        let monitor = monitors
            .remove(&provider.id)
            .unwrap_or_else(|| crate::store::Store::default_provider_monitor(provider.id));
        let headers = if session.role == UserRole::Admin {
            provider.rewrite.headers.clone()
        } else {
            crate::rewrite::redacted_headers(&provider.rewrite.headers)
        };
        let project = |mut row: Value, endpoint: &str| {
            if crate::updates::validate_provider_endpoint(endpoint, provider.plugin_id.as_deref())
                .is_ok()
            {
                row["endpoint"] = json!(endpoint);
            } else {
                row["endpoint"] = json!("");
                row["endpoint_requires_edit"] = json!(true);
            }
            row
        };
        let endpoints: Vec<_> = endpoints
            .iter()
            .map(|entry| {
                let keys: Vec<_> = keys
                    .iter()
                    .filter(|key| key.endpoint_id == Some(entry.id))
                    .map(|key| json!({"id":key.id, "models":key.models}))
                    .collect();
                project(json!({"id":entry.id, "keys":keys}), &entry.endpoint)
            })
            .collect();
        let row = json!({
            "id":provider.id, "name":provider.name, "protocol":provider.protocol,
            "models":provider.models, "key_count":provider.key_count, "group_id":provider.group_id,
            "enabled":provider.enabled, "plugin_id":provider.plugin_id, "proxy_pool_id":provider.proxy_pool_id,
            "auto_sync_models":sync.0, "model_sync_last_attempt_at":sync.1,
            "model_sync_last_error":sync.2, "model_sync_status":crate::model_sync::SyncStatus::parse(&sync.2),
            "mode":mode, "monitor":monitor, "headers":headers,
            "param_replace":provider.rewrite.param_replace, "prompt_replace":provider.rewrite.prompt_replace,
            "param_defaults":provider.rewrite.param_defaults,
            "keys":keys.iter().map(|key| json!({"id":key.id,"models":key.models,"endpoint_id":key.endpoint_id})).collect::<Vec<_>>(),
            "endpoints":endpoints,
        });
        output.push(project(row, &provider.endpoint));
    }
    Json(output).into_response()
}
#[derive(Deserialize)]
struct ProviderModelSyncInput {
    enabled: bool,
}

#[derive(Deserialize)]
struct ProviderMonitorInput {
    #[serde(default)]
    enabled: bool,
    interval_seconds: Option<i64>,
    timeout_seconds: Option<i64>,
    failure_threshold: Option<i64>,
    recovery_threshold: Option<i64>,
}

#[derive(Deserialize)]
struct ProviderMonitorHistoryQuery {
    #[serde(default = "default_monitor_history_limit")]
    limit: i64,
}
fn default_monitor_history_limit() -> i64 {
    24
}

async fn provider_monitor_history(
    State(state): State<AppState>,
    Query(query): Query<ProviderMonitorHistoryQuery>,
) -> Response {
    if !(1..=128).contains(&query.limit) {
        return error(
            StatusCode::BAD_REQUEST,
            "monitor history limit must be between 1 and 128",
        );
    }
    match state.store.provider_monitor_history(query.limit).await {
        Ok(checks) => Json(json!({ "checks": checks })).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

async fn set_provider_monitor(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<ProviderMonitorInput>,
) -> Response {
    let current = match state.store.provider_monitor(id).await {
        Ok(monitor) => monitor,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let monitor = match state
        .store
        .update_provider_monitor(
            id,
            input.enabled,
            input.interval_seconds.unwrap_or(current.interval_seconds),
            input.timeout_seconds.unwrap_or(current.timeout_seconds),
            input.failure_threshold.unwrap_or(current.failure_threshold),
            input
                .recovery_threshold
                .unwrap_or(current.recovery_threshold),
        )
        .await
    {
        Ok(monitor) => monitor,
        Err(message) if message == "provider not found" => {
            return error(StatusCode::NOT_FOUND, message);
        }
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    if let Some(response) = refresh_runtime_after_write(&state, &["providers", "routes"]).await {
        return response;
    }
    Json(monitor).into_response()
}

async fn set_provider_model_sync(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<ProviderModelSyncInput>,
) -> Response {
    match state.store.provider(id).await {
        Ok(_) => {}
        Err(message) if message == "provider not found" => {
            return error(StatusCode::NOT_FOUND, message);
        }
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
    match state.store.set_provider_model_sync(id, input.enabled).await {
        Ok(()) => {
            state.events.publish(&["providers"]);
            Json(json!({"enabled":input.enabled})).into_response()
        }
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

/// Starts the provider's model sync as a job and answers at once with its
/// progress: the keys are probed in the background and the console follows
/// them through the GET below. A job already running for the provider is
/// returned instead of a second one. (MCP and the hourly sweep start the same
/// job and wait for it.)
async fn sync_provider_models(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match crate::model_sync::start_sync(&state, id).await {
        Ok(job) => (StatusCode::ACCEPTED, Json(job.snapshot())).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}
/// The provider's newest model sync job of this process, running or finished;
/// `null` when this process has not synced the provider.
async fn provider_model_sync_job(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.model_sync_jobs.get(id) {
        Some(job) => Json(job.snapshot()).into_response(),
        None => Json(Value::Null).into_response(),
    }
}
/// Cancels the provider's running model sync job: the keys still waiting are
/// released at once and no catalog is applied.
async fn cancel_provider_model_sync(
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> Response {
    match state.model_sync_jobs.running(id) {
        Some(job) => {
            if job.try_cancel() {
                (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
            } else {
                error(StatusCode::CONFLICT, "model sync is already writing")
            }
        }
        None => error(StatusCode::CONFLICT, "no model sync in progress"),
    }
}

/// Starts the metadata sync as a job and answers at once with its progress:
/// the sources are fetched in the background and the console follows them
/// through the GET below. A job already running is returned instead of a
/// second one. (MCP runs the same sync and waits for its result.)
async fn sync_model_metadata(State(state): State<AppState>) -> Response {
    let job = crate::metadata_sync::start_sync(&state);
    (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
}
/// The gateway's newest metadata sync job of this process, running or
/// finished; `null` when this process has not synced.
async fn metadata_sync_job(State(state): State<AppState>) -> Response {
    match state.metadata_sync_jobs.get() {
        Some(job) => Json(job.snapshot()).into_response(),
        None => Json(Value::Null).into_response(),
    }
}
/// Cancels the running metadata sync job: the sources still being fetched
/// are released at once and no catalog is applied.
async fn cancel_metadata_sync(State(state): State<AppState>) -> Response {
    match state.metadata_sync_jobs.get() {
        Some(job) if job.try_cancel() => {
            (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
        }
        Some(job) if job.is_running() => {
            error(StatusCode::CONFLICT, "metadata sync is already writing")
        }
        _ => error(StatusCode::CONFLICT, "no metadata sync in progress"),
    }
}
/// Multi-source model metadata sync shared by the console's job and the MCP
/// `sync_model_metadata` tool. Returns the same summary; the error carries
/// the console's HTTP status. A console job (`Some`) reports each source as
/// it lands and stops at once when cancelled; the catalog write that follows
/// the fetches is one transaction and never interrupted.
pub(crate) async fn sync_model_metadata_value(
    state: &AppState,
    job: Option<&crate::metadata_sync::MetadataSyncJob>,
) -> Result<serde_json::Value, (StatusCode, String)> {
    use crate::metadata_sync::{CANCELLED, Source};
    let cancelled = || (StatusCode::CONFLICT, CANCELLED.to_string());
    let source = state.metadata_source.clone();
    let client = state.http();
    // Fetch all configured sources concurrently. Every source is best-effort
    // on its own: the sync only fails when no source yields any model.
    let fetch = |slot, url| {
        crate::metadata_sync::fetch_source(client.clone(), url, job, slot, &state.traffic)
    };
    let primary = fetch(Source::Primary, source.clone());
    let litellm = async {
        if state.litellm_source.is_empty() {
            None
        } else {
            Some(fetch(Source::LiteLLM, state.litellm_source.clone()).await)
        }
    };
    let openrouter = async {
        if state.openrouter_source.is_empty() {
            None
        } else {
            Some(fetch(Source::OpenRouter, state.openrouter_source.clone()).await)
        }
    };
    // A cancelled job stops waiting for its sources at once: the fetches
    // still pending are dropped and nothing below runs.
    let fetches = async { tokio::join!(primary, litellm, openrouter) };
    let (primary, litellm, openrouter) = match job {
        Some(job) => tokio::select! {
            fetched = fetches => fetched,
            _ = job.wait_for_cancel() => return Err(cancelled()),
        },
        None => fetches.await,
    };
    let mut warnings: Vec<String> = Vec::new();
    // Short labels for the stored/displayed source line; the full URLs stay
    // in `sources` for diagnostics.
    let label = crate::metadata_sync::source_label;
    let mut labels: Vec<String> = Vec::new();
    let mut sources: Vec<String> = Vec::new();
    let mut snapshots = crate::metadata::SourceSnapshots::default();
    // The primary source is either a models.dev catalog object or an
    // OpenAI-style `{data: [...]}` list (SEPIA_METADATA_SOURCE override).
    let mut entries: Vec<(String, crate::metadata::ModelMeta)> = match primary {
        Ok(body) => {
            let (slot, mut parsed) = if let Some(items) = body.get("data").and_then(Value::as_array)
            {
                ("primary", crate::metadata::parse_openrouter(items))
            } else {
                ("models_dev", crate::metadata::parse_models_dev(&body))
            };
            if parsed.is_empty() {
                warnings.push("primary source returned no models".to_string());
            } else {
                snapshots.capture(slot, &mut parsed);
                labels.push(label(
                    &source,
                    crate::metadata::DEFAULT_SOURCE,
                    "models.dev",
                ));
                sources.push(source.clone());
            }
            parsed
        }
        Err(message) => {
            warnings.push(format!("primary source skipped: {message}"));
            Vec::new()
        }
    };
    if let Some(result) = openrouter {
        match result {
            Ok(body) => {
                let mut overlay = body
                    .get("data")
                    .and_then(serde_json::Value::as_array)
                    .map(|items| crate::metadata::parse_openrouter(items))
                    .unwrap_or_default();
                if overlay.is_empty() {
                    warnings.push("openrouter source returned no models".to_string());
                } else {
                    snapshots.capture("openrouter", &mut overlay);
                    entries = crate::metadata::merge_entries(entries, overlay);
                    labels.push(label(
                        &state.openrouter_source,
                        crate::metadata::DEFAULT_OPENROUTER_SOURCE,
                        "OpenRouter",
                    ));
                    sources.push(state.openrouter_source.clone());
                }
            }
            Err(message) => warnings.push(format!("openrouter source skipped: {message}")),
        }
    }
    if let Some(result) = litellm {
        match result {
            Ok(body) => {
                let mut table = crate::metadata::parse_litellm(&body);
                if table.is_empty() {
                    warnings.push("litellm source returned no prices".to_string());
                } else {
                    snapshots.capture("litellm", &mut table);
                    if entries.is_empty() {
                        // Last-resort base catalog: when the primary and the
                        // overlay yielded nothing, the LiteLLM table keeps
                        // the sync alive instead of failing it.
                        entries = table.clone();
                    }
                    crate::metadata::calibrate_prices(&mut entries, &table);
                    labels.push(label(
                        &state.litellm_source,
                        crate::metadata::DEFAULT_LITELLM_SOURCE,
                        "LiteLLM",
                    ));
                    sources.push(state.litellm_source.clone());
                }
            }
            Err(message) => warnings.push(format!("litellm source skipped: {message}")),
        }
    }
    if let Some(job) = job {
        job.set_warnings(&warnings);
    }
    if entries.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "no metadata source returned models".to_string(),
        ));
    }
    let source_label = labels.join(" + ");
    if let Some(job) = job {
        #[cfg(test)]
        job.before_write.wait().await;
        if !job.try_begin_write() {
            return Err(cancelled());
        }
        #[cfg(test)]
        job.writing.wait().await;
    }
    let prices_filled = match state
        .store
        .replace_catalog(&source_label, &entries, &snapshots)
        .await
    {
        Ok(filled) => filled,
        Err(message) => return Err((StatusCode::INTERNAL_SERVER_ERROR, message)),
    };
    // Both the console job and MCP bypass the HTTP mutation middleware.
    // The catalog is committed; the callers already publish the console hints.
    state.store.notify_replicas().await;
    #[cfg(test)]
    if let Some(job) = job {
        job.committed.wait().await;
    }
    // Prices/contexts feed cost-optimized and context-fit ordering.
    if let Err(message) = state.snapshots.refresh(&state.store).await {
        eprintln!("management: runtime snapshot refresh failed: {message}");
        state.events.publish(&["providers", "routes"]);
        return Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration saved; runtime snapshot refresh failed; the gateway is still serving the previous runtime snapshot".to_string(),
        ));
    }
    let (_, fetched_at) = state.store.catalog_meta().await.unwrap_or((None, None));
    Ok(
        json!({"count": entries.len(), "prices_filled": prices_filled, "source": source_label, "sources": sources, "warnings": warnings, "fetched_at": fetched_at}),
    )
}
#[derive(Deserialize)]
struct ModelSourcesQuery {
    model: String,
}

async fn model_sources(
    State(state): State<AppState>,
    Query(query): Query<ModelSourcesQuery>,
) -> Response {
    match state.store.model_sources(&query.model).await {
        Ok(sources) => Json(sources).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

async fn model_catalog(State(state): State<AppState>) -> Response {
    match model_catalog_value(&state).await {
        Ok(catalog) => Json(catalog).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// The model-catalog projection shared with the MCP `get_model_catalog` tool:
/// every provider model with its channel prices, scoped key count and owning
/// enabled routes, plus the synced reference metadata. One source of truth so
/// the console and MCP never drift.
pub(crate) async fn model_catalog_value(state: &AppState) -> Result<Value, String> {
    let providers = state.store.providers().await?;
    let routes = state.store.routes().await?;
    let mut keys = state.store.provider_keys_map().await?;
    // Display reads every price row (input-only embedding fills included);
    // billing and cost-optimized ordering keep the dual-price gate.
    let prices = state.store.channel_price_rows().await?;
    let metadata = state.store.model_metadata().await?;
    let rules = crate::normalize::rules_from_settings(&state.store.settings().await?)?;
    let references = crate::metadata::ReferenceIndex::new(
        &metadata,
        crate::normalize::ModelNormalizer::new(&rules),
    );
    let (source, fetched_at) = state.store.catalog_meta().await?;
    // All-time served tokens per provider: ONE window read of the
    // `served_provider` dimension (successful requests only) for the whole
    // catalog, never one query per channel. `from = None` starts at
    // MIN(created_at); the read rolls at most READ_ROLL_HOURS closed hours
    // itself and scans every hour outside the rollup coverage raw, so the
    // first catalog reads after the rollup upgrade — or on a long history
    // the background task has not walked back yet — can be slow until
    // coverage catches up. Answers stay exact either way.
    let served_tokens: std::collections::HashMap<i64, i64> = state
        .store
        .rollup_window(
            &[crate::rollup::SERVED_PROVIDER_DIM],
            None,
            None,
            crate::rollup::Bucket::None,
            None,
        )
        .await?
        .iter()
        .filter_map(|row| {
            row.group
                .parse::<i64>()
                .ok()
                .map(|id| (id, row.input_tokens + row.output_tokens))
        })
        .collect();
    let mut models: Vec<(String, serde_json::Value)> = Vec::new();
    for provider in &providers {
        let keys = keys.remove(&provider.id).unwrap_or_default();
        for model in &provider.models {
            let price = prices.iter().find(|(provider_id, priced, _, _, _, _)| {
                *provider_id == provider.id && priced == model
            });
            let entry = json!({
                "provider_id": provider.id,
                "provider": provider.name,
                "group_id": provider.group_id,
                "protocol": provider.protocol,
                "enabled": provider.enabled,
                "key_count": keys.iter().filter(|key| key.models.as_ref().is_none_or(|models| models.iter().any(|item| item == model))).count(),
                "tokens": served_tokens.get(&provider.id).copied().unwrap_or(0),
                "input_price_micros": price.and_then(|(_, _, input, _, _, _)| (*input > 0).then_some(*input)),
                "output_price_micros": price.and_then(|(_, _, _, output, _, _)| (*output > 0).then_some(*output)),
                "cache_read_price_micros": price.and_then(|(_, _, _, _, cache, _)| (*cache > 0).then_some(*cache)),
                "cache_write_price_micros": price.and_then(|(_, _, _, _, _, write)| (*write > 0).then_some(*write)),
                "routes": routes.iter().filter(|route| route.enabled && route.candidates.iter().any(|(candidate_provider, candidate)| *candidate_provider == provider.id && candidate == model)).map(|route| json!({"slug":route.slug,"name":route.name,"strategy":route.strategy})).collect::<Vec<_>>(),
            });
            match models.iter_mut().find(|(name, _)| name == model) {
                Some((_, serde_json::Value::Array(channels))) => channels.push(entry),
                _ => models.push((model.clone(), json!([entry]))),
            }
        }
    }
    models.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(json!({
        "source": source,
        "fetched_at": fetched_at,
        "models": models.into_iter().map(|(model, channels)| {
            let meta = references.display(&model);
            json!({
                "model": model,
                "base_model": crate::metadata::base_model(&model),
                "metadata": meta,
                "channels": channels,
            })
        }).collect::<Vec<_>>(),
    }))
}
async fn preview_provider_models(
    State(state): State<AppState>,
    Json(input): Json<ProviderPreviewInput>,
) -> Response {
    if let Err(message) =
        crate::updates::validate_provider_endpoint(&input.endpoint, input.plugin_id.as_deref())
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let rewrite = crate::rewrite::RewriteConfig {
        headers: input.headers.unwrap_or_default(),
        ..Default::default()
    };
    if let Err(message) = crate::rewrite::validate(&rewrite) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let secret = if input.secret.trim().is_empty() {
        input
            .secrets
            .iter()
            .find(|value| !value.trim().is_empty())
            .map(String::as_str)
            .unwrap_or("")
    } else {
        input.secret.as_str()
    };
    let provider = crate::Provider {
        id: 0,
        name: String::new(),
        protocol: input.protocol,
        endpoint: input.endpoint,
        models: Vec::new(),
        key_count: 0,
        group_id: String::new(),
        enabled: false,
        plugin_id: input.plugin_id.clone(),
        proxy_pool_id: input.proxy_pool_id,
        rewrite,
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
    let (result, proxy_health) = if provider.plugin_id.is_some() {
        crate::plugin::provider_models(&state, &provider, secret, &selection).await
    } else {
        crate::discovery::discover_models(&selection.client, &provider, secret, &state.traffic)
            .await
    };
    if let Some(healthy) = proxy_health {
        state
            .proxies
            .record(
                &state.store,
                &selection,
                healthy,
                0,
                "provider discovery failed",
            )
            .await;
    }
    match result {
        Ok(models) => Json(json!({"models":models})).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}
async fn create_provider(
    State(state): State<AppState>,
    Json(input): Json<ProviderInput>,
) -> Response {
    let ProviderInput {
        name,
        protocol,
        endpoint,
        mut models,
        secret,
        secrets,
        key_models,
        key_updates,
        key_replacements,
        removed_key_ids,
        group_id,
        enabled,
        plugin_id,
        proxy_pool_id,
        mode,
        endpoints,
        headers,
        param_replace,
        prompt_replace,
        param_defaults,
        monitor,
    } = input;
    let plugin_id = plugin_id.flatten();
    if !key_updates.is_empty() || !removed_key_ids.is_empty() || !key_replacements.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "new providers cannot modify stored keys",
        );
    }
    let rewrite = crate::rewrite::RewriteConfig {
        headers,
        param_replace,
        prompt_replace,
        param_defaults,
    };
    if let Err(message) = crate::rewrite::validate(&rewrite) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if mode != "single" && mode != "unified" {
        return error(StatusCode::BAD_REQUEST, "mode must be single or unified");
    }
    if endpoints.iter().any(|entry| entry.id.flatten().is_some()) {
        return error(
            StatusCode::BAD_REQUEST,
            "new provider endpoints cannot supply an id",
        );
    }
    if endpoints.iter().any(|entry| entry.id.is_some())
        && endpoints.iter().any(|entry| entry.id.is_none())
    {
        return error(
            StatusCode::BAD_REQUEST,
            "endpoint ids must be supplied for every address or omitted for all",
        );
    }
    if mode == "single" && endpoints.len() > 1 {
        return error(StatusCode::BAD_REQUEST, "single mode requires one endpoint");
    }
    let unified = mode == "unified";
    let (endpoint, secret, secrets, key_models, extra_endpoints) =
        if unified || !endpoints.is_empty() {
            let mut entries = endpoints;
            for entry in &mut entries {
                entry.secrets = entry
                    .secrets
                    .iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect();
            }
            if entries.is_empty()
                || (unified && entries.iter().any(|entry| entry.endpoint.trim().is_empty()))
            {
                return error(StatusCode::BAD_REQUEST, "at least one endpoint required");
            }
            for entry in &entries {
                if entry.secrets.is_empty() {
                    return error(
                        StatusCode::BAD_REQUEST,
                        "each unified endpoint needs at least one key",
                    );
                }
            }
            let first = &entries[0];
            (
                first.endpoint.clone(),
                first.secrets[0].clone(),
                first.secrets[1..].to_vec(),
                first.key_models.clone(),
                entries[1..].to_vec(),
            )
        } else {
            (endpoint, secret, secrets, key_models, Vec::new())
        };
    // Discovery must not run if even a later address would fail the save.
    for address in
        std::iter::once(&endpoint).chain(extra_endpoints.iter().map(|entry| &entry.endpoint))
    {
        if let Err(message) =
            crate::updates::validate_provider_endpoint(address, plugin_id.as_deref())
        {
            return error(StatusCode::BAD_REQUEST, message);
        }
    }
    let key_scopes: Vec<(String, Vec<String>)> = key_models
        .into_iter()
        .map(|entry| (entry.secret, entry.models))
        .collect();
    if models.is_empty() {
        let candidate = crate::Provider {
            id: 0,
            name: name.clone(),
            protocol,
            endpoint: endpoint.clone(),
            models: Vec::new(),
            key_count: 0,
            group_id: group_id.clone(),
            enabled,
            plugin_id: plugin_id.clone(),
            proxy_pool_id: proxy_pool_id.flatten(),
            rewrite: rewrite.clone(),
        };
        let mut discovered = Vec::new();
        let mut first_error = None;
        let mut seen = Vec::new();
        for candidate_secret in std::iter::once(secret.as_str())
            .chain(secrets.iter().map(String::as_str))
            .filter(|value| !value.trim().is_empty())
        {
            if seen.contains(&candidate_secret) {
                continue;
            }
            seen.push(candidate_secret);
            let snapshot = state.snapshots.get();
            let selection = state
                .proxies
                .select(
                    &state.store,
                    &state.keys,
                    candidate.proxy_pool_id,
                    snapshot.proxy_pool_enabled,
                    snapshot.connect_timeout_seconds,
                    state.http(),
                )
                .await;
            let (discovery, proxy_health) = if candidate.plugin_id.is_some() {
                crate::plugin::provider_models(&state, &candidate, candidate_secret, &selection)
                    .await
            } else {
                crate::discovery::discover_models(
                    &selection.client,
                    &candidate,
                    candidate_secret,
                    &state.traffic,
                )
                .await
            };
            if let Some(healthy) = proxy_health {
                state
                    .proxies
                    .record(
                        &state.store,
                        &selection,
                        healthy,
                        0,
                        "provider discovery failed",
                    )
                    .await;
            }
            match discovery {
                Ok(models) => {
                    for model in models {
                        if !discovered.contains(&model) {
                            discovered.push(model);
                        }
                    }
                }
                Err(message) => {
                    first_error.get_or_insert(message);
                }
            };
        }
        if discovered.is_empty() {
            return error(
                StatusCode::BAD_GATEWAY,
                first_error.unwrap_or_else(|| "provider returned no models".into()),
            );
        }
        models = discovered;
    }
    let first_keys = std::iter::once(secret)
        .chain(secrets.into_iter().filter(|secret| !secret.is_empty()))
        .map(|secret| {
            let models = key_scopes
                .iter()
                .find(|(key, _)| key == &secret)
                .map(|(_, models)| models.clone());
            (secret, models)
        })
        .collect();
    let mut endpoint_saves = vec![crate::store::ProviderEndpointSave {
        id: None,
        endpoint: endpoint.clone(),
        keys: first_keys,
    }];
    endpoint_saves.extend(extra_endpoints.into_iter().map(|entry| {
        crate::store::ProviderEndpointSave {
            id: None,
            endpoint: entry.endpoint,
            keys: entry
                .secrets
                .into_iter()
                .map(|secret| {
                    let models = entry
                        .key_models
                        .iter()
                        .find(|scope| scope.secret == secret)
                        .map(|scope| scope.models.clone());
                    (secret, models)
                })
                .collect(),
        }
    }));
    match state
        .store
        .create_provider_configuration(
            NewProvider {
                name,
                protocol,
                endpoint,
                models,
                plugin_id: plugin_id.clone(),
                mode: mode.clone(),
                rewrite: rewrite.clone(),
            },
            crate::store::ProviderCreateOptions {
                enabled,
                group: &group_id,
                proxy_pool_id: proxy_pool_id.flatten(),
                endpoints: &endpoint_saves,
            },
            &state.keys,
        )
        .await
    {
        Ok((provider_id, key_count)) => {
            if let Some(enabled) = monitor
                && let Err(message) = create_provider_monitor(&state, provider_id, enabled).await
            {
                return error(StatusCode::INTERNAL_SERVER_ERROR, message);
            }
            if let Some(response) =
                refresh_runtime_after_write(&state, &["providers", "routes"]).await
            {
                return response;
            }
            Json(json!({"id":provider_id,"key_count":key_count})).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn routes(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    match state.store.routes().await {
        Ok(routes) => {
            let output = routes
                .into_iter()
                .map(|route| {
                    let headers = if session.role == UserRole::Admin {
                        route.rewrite.headers.clone()
                    } else {
                        crate::rewrite::redacted_headers(&route.rewrite.headers)
                    };
                    json!({"id":route.id,"slug":route.slug,"name":route.name,"description":route.description,"patterns":route.patterns,"is_default":route.is_default,"list_members":route.list_members,"enabled":route.enabled,"candidates":route.candidates,"strategy":route.strategy,"weights":route.weights,"max_attempts":route.max_attempts,"headers":headers,"param_replace":route.rewrite.param_replace,"prompt_replace":route.rewrite.prompt_replace,"param_defaults":route.rewrite.param_defaults})
                })
                .collect::<Vec<_>>();
            Json(output).into_response()
        }
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

/// A created provider has no monitor row yet: the save's toggle is applied
/// with the policy defaults, the same row `set_provider_monitor` writes when
/// every option is omitted. The update path folds this into
/// `save_provider_configuration` instead.
async fn create_provider_monitor(
    state: &AppState,
    provider_id: i64,
    enabled: bool,
) -> Result<(), String> {
    let current = state.store.provider_monitor(provider_id).await?;
    state
        .store
        .update_provider_monitor(
            provider_id,
            enabled,
            current.interval_seconds,
            current.timeout_seconds,
            current.failure_threshold,
            current.recovery_threshold,
        )
        .await
        .map(|_| ())
}
async fn refresh_runtime_after_write(
    state: &AppState,
    domains: &[&'static str],
) -> Option<Response> {
    if let Err(message) = state.snapshots.refresh(&state.store).await {
        eprintln!("management: runtime snapshot refresh failed: {message}");
        // This write committed. The 500 below bypasses publish_mutation's
        // success path, but a replica still needs to fetch the saved change.
        state.store.notify_replicas().await;
        state.events.publish(domains);
        return Some(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration saved; runtime snapshot refresh failed; the gateway is still serving the previous runtime snapshot",
        ));
    }
    None
}

fn route_write_error(cause: crate::store::RouteWriteError) -> Response {
    let status = match cause {
        crate::store::RouteWriteError::DefaultConflict(_) => StatusCode::CONFLICT,
        crate::store::RouteWriteError::Other(_) => StatusCode::BAD_REQUEST,
    };
    error(status, cause.to_string())
}

async fn create_route(State(state): State<AppState>, Json(input): Json<RouteInput>) -> Response {
    let rewrite = crate::rewrite::RewriteConfig {
        headers: input.headers,
        param_replace: input.param_replace,
        prompt_replace: input.prompt_replace,
        param_defaults: input.param_defaults,
    };
    if let Err(message) = crate::rewrite::validate(&rewrite) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let Some((provider_id, model)) = input.candidates.first().cloned() else {
        return error(StatusCode::BAD_REQUEST, "at least one candidate required");
    };
    let strategy = input
        .strategy
        .as_deref()
        .unwrap_or(crate::strategy::DEFAULT_STRATEGY);
    if crate::strategy::Strategy::parse(strategy).is_none() {
        return error(
            StatusCode::BAD_REQUEST,
            format!("unknown route strategy: {strategy}"),
        );
    }
    if let Err(message) =
        validate_route_input_weights(input.candidates.len(), input.weights.as_deref())
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let weights = input.weights.unwrap_or_default();
    // Validate the attempt budget BEFORE any write: a rejected value must not
    // leave a half-created route behind.
    if let Some(value) = input.max_attempts.flatten()
        && !(0..=64).contains(&value)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "route max_attempts must be an integer between 0 and 64 (0 = unlimited)",
        );
    }
    let result = state
        .store
        .insert_route(
            NewRoute {
                slug: input.slug,
                name: input.name,
                description: input.description,
                patterns: input.patterns,
                provider_id,
                model,
                is_default: input.is_default,
                list_members: input.list_members,
                candidates: input.candidates,
                rewrite,
            },
            Some(crate::store::RouteCreateOptions {
                enabled: input.enabled,
                strategy,
                weights: &weights,
                max_attempts: input.max_attempts.flatten(),
            }),
        )
        .await;
    match result {
        Ok((route, updated_keys)) => {
            let domains: &[&'static str] = if updated_keys > 0 {
                &["routes", "keys"]
            } else {
                &["routes"]
            };
            if let Some(response) = refresh_runtime_after_write(&state, domains).await {
                return response;
            }
            if updated_keys > 0 {
                state.events.publish(&["keys"]);
            }
            Json(json!({"id":route.id})).into_response()
        }
        Err(cause) => route_write_error(cause),
    }
}
async fn update_provider(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<ProviderInput>,
) -> Response {
    let mut rewrite = crate::rewrite::RewriteConfig {
        headers: input.headers,
        param_replace: input.param_replace,
        prompt_replace: input.prompt_replace,
        param_defaults: input.param_defaults,
    };
    if input.mode != "single" && input.mode != "unified" {
        return error(StatusCode::BAD_REQUEST, "mode must be single or unified");
    }
    let existing = match state.store.providers().await {
        Ok(providers) => match providers.into_iter().find(|provider| provider.id == id) {
            Some(provider) => provider,
            None => return error(StatusCode::NOT_FOUND, "provider not found"),
        },
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    crate::rewrite::restore_redacted_headers(&mut rewrite.headers, &existing.rewrite.headers);
    if let Err(message) = crate::rewrite::validate(&rewrite) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let plugin_id = input
        .plugin_id
        .clone()
        .unwrap_or(existing.plugin_id.clone());
    // Proxy pool binding is three-state: omitted preserves the stored binding,
    // null clears it, a value binds (validated to exist).
    let proxy_pool_id = match input.proxy_pool_id {
        None => existing.proxy_pool_id,
        Some(value) => value,
    };
    if let Some(pool_id) = proxy_pool_id {
        match state.store.proxy_pool(pool_id).await {
            Ok(Some(_)) => {}
            Ok(None) => return error(StatusCode::BAD_REQUEST, "proxy pool not found"),
            Err(cause) => {
                eprintln!(
                    "management: proxy pool lookup failed: {}",
                    crate::db_settings::sanitize_error(&cause)
                );
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "proxy pool lookup failed",
                );
            }
        }
    }
    let mut endpoint = input.endpoint.trim().to_string();
    let endpoint_saves = if input.mode == "unified" || !input.endpoints.is_empty() {
        if input.mode == "single" && input.endpoints.len() != 1 {
            return error(StatusCode::BAD_REQUEST, "single mode requires one endpoint");
        }
        if input.endpoints.is_empty()
            || input.endpoints.iter().any(|entry| {
                entry.endpoint.trim().is_empty() && (input.mode == "unified" || plugin_id.is_none())
            })
        {
            return error(
                StatusCode::BAD_REQUEST,
                "at least one nonempty endpoint required",
            );
        }
        endpoint = input.endpoints[0].endpoint.trim().to_string();
        if endpoint.is_empty() && input.endpoints[0].endpoint_requires_edit {
            return error(
                StatusCode::BAD_REQUEST,
                "provider endpoint requires editing",
            );
        }
        Some(
            input
                .endpoints
                .iter()
                .map(|entry| crate::store::ProviderEndpointSave {
                    id: entry.id,
                    endpoint: entry.endpoint.trim().to_string(),
                    keys: entry
                        .secrets
                        .iter()
                        .map(|secret| secret.trim())
                        .filter(|secret| !secret.is_empty())
                        .map(|secret| {
                            let models = entry
                                .key_models
                                .iter()
                                .find(|scope| scope.secret == secret)
                                .map(|scope| scope.models.clone());
                            (secret.to_string(), models)
                        })
                        .collect(),
                })
                .collect::<Vec<_>>(),
        )
    } else if plugin_id.is_some() && endpoint.is_empty() {
        endpoint = existing.endpoint.clone();
        None
    } else {
        if endpoint.is_empty() {
            return error(StatusCode::BAD_REQUEST, "at least one endpoint required");
        }
        Some(vec![crate::store::ProviderEndpointSave {
            id: None,
            endpoint: endpoint.clone(),
            keys: Vec::new(),
        }])
    };
    let key_scopes: Vec<_> = input
        .key_models
        .iter()
        .map(|entry| (entry.secret.clone(), entry.models.clone()))
        .collect();
    let key_updates: Vec<_> = input
        .key_updates
        .into_iter()
        .map(|entry| (entry.id, entry.models))
        .collect();
    match state
        .store
        .save_provider_configuration(
            ProviderUpdate {
                id,
                name: &input.name,
                protocol: input.protocol,
                endpoint: &endpoint,
                models: &input.models,
                group: &input.group_id,
                enabled: input.enabled,
                plugin_id: plugin_id.as_deref(),
                mode: &input.mode,
                proxy_pool_id,
                rewrite: &rewrite,
            },
            endpoint_saves.as_deref(),
            &key_scopes,
            &key_updates,
            &input.key_replacements,
            &input.removed_key_ids,
            input.monitor,
            &state.keys,
        )
        .await
    {
        Ok(()) => {
            if let Some(response) =
                refresh_runtime_after_write(&state, &["providers", "routes"]).await
            {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Err(message) if message == crate::store::PROVIDER_KEY_CONFLICT => {
            error(StatusCode::CONFLICT, message)
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn update_route(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<RouteInput>,
) -> Response {
    let mut rewrite = crate::rewrite::RewriteConfig {
        headers: input.headers,
        param_replace: input.param_replace,
        prompt_replace: input.prompt_replace,
        param_defaults: input.param_defaults,
    };
    let existing = match state.store.route_by_id(id).await {
        Ok(Some(route)) => route,
        Ok(None) => return error(StatusCode::NOT_FOUND, "route not found"),
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    crate::rewrite::restore_redacted_headers(&mut rewrite.headers, &existing.rewrite.headers);
    if let Err(message) = crate::rewrite::validate(&rewrite) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if let Err(message) =
        validate_route_input_weights(input.candidates.len(), input.weights.as_deref())
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if let Some(Some(value)) = input.max_attempts
        && !(0..=64).contains(&value)
    {
        return error(
            StatusCode::BAD_REQUEST,
            "route max_attempts must be an integer between 0 and 64 (0 = unlimited)",
        );
    }
    match state
        .store
        .update_route_checked(
            id,
            crate::updates::RouteUpdate {
                slug: &input.slug,
                name: &input.name,
                description: &input.description,
                patterns: &input.patterns,
                is_default: input.is_default,
                list_members: input.list_members,
                enabled: input.enabled,
                candidates: &input.candidates,
                strategy: input.strategy.as_deref(),
                weights: input.weights.as_deref(),
                rewrite: &rewrite,
            },
            input.max_attempts,
        )
        .await
    {
        Ok(()) => {
            if let Some(response) = refresh_runtime_after_write(&state, &["routes"]).await {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Err(cause) => route_write_error(cause),
    }
}
async fn keys(State(state): State<AppState>) -> Response {
    match client_keys_value(&state).await {
        Ok(records) => Json(records).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// The client-key projection shared with the MCP `list_client_keys` tool:
/// metadata, masked token hint and policy ids. Never any key material —
/// `token_hint` is the irreversible display hint, not the plaintext.
pub(crate) async fn client_keys_value(state: &AppState) -> Result<Vec<Value>, String> {
    let keys = state.store.client_keys().await?;
    let mut records = Vec::new();
    for key in keys {
        let policy = state.store.client_policy(key.id).await?;
        records.push(json!({"id":key.id,"name":key.name,"token_hint":key.token_hint,"copyable":key.copyable,"models":key.models,"token_limit":key.token_limit,"max_amount_micros":key.max_amount_micros,"rpm":key.rpm,"tpm":key.tpm,"expires_at":key.expires_at,"enabled":key.enabled,"mcp_enabled":key.mcp_enabled,"mcp_write":key.mcp_write,"model_groups":policy.model_groups,"ip_whitelist":policy.ip_whitelist,"model_quotas":policy.model_quotas,"allowed_groups":policy.allowed_groups,"excluded_providers":policy.excluded_providers}));
    }
    Ok(records)
}
async fn create_key(State(state): State<AppState>, Json(input): Json<KeyInput>) -> Response {
    let policy = input.policy;
    let result = state
        .store
        .create_copyable_client_key_configuration(
            UpsertClientKey {
                name: input.name,
                models: input.models,
                token_limit: input.token_limit,
                max_amount_micros: input.max_amount_micros,
                rpm: input.rpm,
                tpm: input.tpm,
                expires_at: input.expires_at,
                secret: input.secret,
            },
            crate::store::ClientKeySaveOptions {
                mcp_enabled: input.mcp_enabled,
                mcp_write: input.mcp_write,
                enabled: input.enabled,
                policy: policy.as_ref(),
            },
            &state.keys,
        )
        .await;
    match result {
        Ok(id) => Json(json!({"id":id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
/// Optional custom-range bounds (`period=custom`); validated by the store's
/// shared window contract, not here.
fn range_bounds(query: &std::collections::HashMap<String, String>) -> (Option<&str>, Option<&str>) {
    (
        query.get("from").map(String::as_str),
        query.get("to").map(String::as_str),
    )
}
fn parse_page(
    query: &std::collections::HashMap<String, String>,
    default_size: i64,
) -> Result<(i64, i64), &'static str> {
    let page = match query.get("page") {
        Some(raw) => raw
            .trim()
            .parse::<i64>()
            .map_err(|_| "page must be an integer")?,
        None => 1,
    };
    let page_size = match query.get("page_size") {
        Some(raw) => raw
            .trim()
            .parse::<i64>()
            .map_err(|_| "page_size must be an integer")?,
        None => default_size,
    };
    if page < 1 {
        return Err("page must be at least 1");
    }
    if !(1..=100).contains(&page_size) {
        return Err("page_size must be between 1 and 100");
    }
    Ok((page, page_size))
}
fn parse_log_time_range(
    query: &std::collections::HashMap<String, String>,
) -> Result<(Option<String>, Option<String>), &'static str> {
    let parse = |key: &str| -> Result<Option<chrono::DateTime<chrono::Utc>>, &'static str> {
        query
            .get(key)
            .map(|raw| {
                chrono::DateTime::parse_from_rfc3339(raw)
                    .map(|value| value.with_timezone(&chrono::Utc))
                    .map_err(|_| "from and to must be RFC 3339 timestamps")
            })
            .transpose()
    };
    let from = parse("from")?;
    let to = parse("to")?;
    if let (Some(from), Some(to)) = (&from, &to)
        && from > to
    {
        return Err("from must be before or equal to to");
    }
    Ok((
        from.map(|time| time.to_rfc3339()),
        to.map(|time| time.to_rfc3339()),
    ))
}
/// Optional `key_id` scope. `Err(None)` = malformed id (400); `Err(Some(id))`
/// = a well-formed id that no longer exists (404), so a stale console filter
/// never silently reads as zero traffic on the wrong subject.
async fn key_scope(
    state: &AppState,
    query: &std::collections::HashMap<String, String>,
) -> Result<Option<i64>, Option<i64>> {
    let Some(raw) = query.get("key_id") else {
        return Ok(None);
    };
    let Ok(id) = raw.trim().parse::<i64>() else {
        return Err(None);
    };
    match state.store.client_key_exists(id).await {
        Ok(true) => Ok(Some(id)),
        Ok(false) => Err(Some(id)),
        // A storage failure is not a missing key; treat it as malformed-input
        // handling's sibling: surface a 400 rather than a false 404.
        Err(_) => Err(None),
    }
}
fn key_scope_error(bad: Option<i64>) -> Response {
    match bad {
        Some(_) => error(StatusCode::NOT_FOUND, "client key not found"),
        None => error(StatusCode::BAD_REQUEST, "key_id must be an integer"),
    }
}
/// Tool-surface twin of `key_scope`: a missing id is no filter, an unknown id
/// is an error — never a silent zero-traffic read on a stale subject.
pub(crate) async fn require_key_scope(state: &AppState, id: i64) -> Result<(), String> {
    if state.store.client_key_exists(id).await? {
        Ok(())
    } else {
        Err("client key not found".to_string())
    }
}
/// `window` seconds shared by the live lane and the routing records; `None`
/// means the parameter was present but invalid.
fn window_seconds(query: &std::collections::HashMap<String, String>) -> Option<i64> {
    match query.get("window") {
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(window) if (1..=3600).contains(&window) => Some(window),
            _ => None,
        },
        None => Some(60),
    }
}
fn window_seconds_error() -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "window must be an integer between 1 and 3600 seconds",
    )
}
/// Per-key period usage plus the live quota counters the limits are checked
/// against. GET for every authenticated role; publishes no SSE domain.
async fn key_usage(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let period = query.get("period").map(String::as_str).unwrap_or("30 days");
    let (from, to) = range_bounds(&query);
    match state.store.client_key_usage(period, from, to).await {
        Ok(keys) => Json(json!({"keys": keys})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
/// Dimension time series with the same bucket keys as `analytics.series`.
async fn usage_series(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let period = query.get("period").map(String::as_str).unwrap_or("30 days");
    let group_by = query.get("group_by").map(String::as_str).unwrap_or("key");
    let (from, to) = range_bounds(&query);
    let key_id = match key_scope(&state, &query).await {
        Ok(key_id) => key_id,
        Err(bad) => return key_scope_error(bad),
    };
    match usage_series_value(&state, period, group_by, from, to, key_id).await {
        Ok(series) => Json(series).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
pub(crate) async fn usage_series_value(
    state: &AppState,
    period: &str,
    group_by: &str,
    from: Option<&str>,
    to: Option<&str>,
    key_id: Option<i64>,
) -> Result<Value, String> {
    let compute = || state.store.usage_series(period, group_by, from, to, key_id);
    if period == "all" {
        all_time_aggregate(
            &state.all_time_cache,
            format!("usage-series|{group_by}|{}", scope_key(key_id)),
            (from, to),
            Some(group_by),
            compute,
        )
        .await
    } else {
        compute().await
    }
}
/// Live routing lane: per key/model aggregates over the last `window` seconds.
async fn usage_live(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(window) = window_seconds(&query) else {
        return window_seconds_error();
    };
    match state.store.usage_live(window).await {
        Ok(live) => Json(live).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// Per-request routing records (attempt chains) over the last `window`
/// seconds, plus the live upstream-key cooldowns. GET for every authenticated
/// role; publishes no SSE domain.
async fn usage_routing(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let Some(window) = window_seconds(&query) else {
        return window_seconds_error();
    };
    match routing_records_value(&state, window).await {
        Ok(routing) => Json(routing).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// Live routing records plus the upstream-key cooldowns, shared with the MCP
/// `get_live_routing` tool. The window is judged by request END time; expired
/// cooldowns are filtered out.
pub(crate) async fn routing_records_value(state: &AppState, window: i64) -> Result<Value, String> {
    let mut routing = state.store.usage_routing(window).await?;
    let now = chrono::Utc::now();
    let cooldowns = state
        .key_health
        .lock()
        .await
        .cooldowns
        .iter()
        .filter(|(_, until)| **until > now)
        .map(|(key_id, until)| json!({"provider_key_id": key_id, "until": until.to_rfc3339()}))
        .collect::<Vec<_>>();
    routing["cooldowns"] = json!(cooldowns);
    Ok(routing)
}
/// Windowed application-layer traffic (流量监控): totals, hourly/daily series,
/// the live five-second rate and, for business traffic, per-key and per-provider
/// rankings. GET for every authenticated role; publishes no SSE domain.
async fn traffic(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let period = query
        .get("period")
        .map(String::as_str)
        .unwrap_or("24 hours");
    let scope = match query.get("scope").map(String::as_str).unwrap_or("business") {
        "business" => crate::traffic::Scope::Business,
        "system" => crate::traffic::Scope::System,
        _ => return error(StatusCode::BAD_REQUEST, "scope must be business or system"),
    };
    let (from, to) = range_bounds(&query);
    match crate::traffic::traffic_value(&state, period, scope, from, to).await {
        Ok(value) => Json(value).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
/// Live traffic rates + cumulative totals for both scopes; the console polls
/// this for the rate labels without re-reading the window.
async fn traffic_live(State(state): State<AppState>) -> Response {
    Json(crate::traffic::traffic_live_value(&state)).into_response()
}
async fn update_key(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<KeyInput>,
) -> Response {
    let policy = input.policy;
    if let Err(message) = state
        .store
        .update_client_key_configuration(
            id,
            UpsertClientKey {
                name: input.name,
                models: input.models,
                token_limit: input.token_limit,
                max_amount_micros: input.max_amount_micros,
                rpm: input.rpm,
                tpm: input.tpm,
                expires_at: input.expires_at,
                secret: None,
            },
            crate::store::ClientKeySaveOptions {
                mcp_enabled: input.mcp_enabled,
                mcp_write: input.mcp_write,
                enabled: input.enabled,
                policy: policy.as_ref(),
            },
        )
        .await
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    StatusCode::OK.into_response()
}
/// Stages the removal and answers at once; the history rewrite and the final
/// delete continue on a background task (issue #23).
async fn delete_key(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.begin_delete_client_key(id).await {
        Ok(true) => {
            crate::deletion::spawn(state.clone(), crate::store::Deletion::ClientKey(id));
            StatusCode::OK.into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "client key not found"),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn revoke_key(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.revoke_client_key(id).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn requests(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let paginated = [
        "page",
        "page_size",
        "from",
        "to",
        "search",
        "status",
        "key_id",
        "provider",
        "provider_attempted",
    ]
    .iter()
    .any(|key| query.contains_key(*key));
    if paginated {
        let (page, page_size) = match parse_page(&query, 25) {
            Ok(page) => page,
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        };
        let (from, to) = match parse_log_time_range(&query) {
            Ok(range) => range,
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        };
        let key_id = match key_scope(&state, &query).await {
            Ok(key_id) => key_id,
            Err(bad) => return key_scope_error(bad),
        };
        return match state
            .store
            .requests_page(
                page,
                page_size,
                crate::observability::RequestFilters {
                    from: from.as_deref(),
                    to: to.as_deref(),
                    search: query.get("search").map(String::as_str),
                    status: query.get("status").map(String::as_str),
                    key_id,
                    provider: query.get("provider").map(String::as_str),
                    provider_attempted: query
                        .get("provider_attempted")
                        .is_some_and(|value| value == "1" || value == "true"),
                },
            )
            .await
        {
            Ok(requests) => Json(requests).into_response(),
            Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
    }
    match state.store.requests().await {
        Ok(requests) => Json(json!(requests)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// In-flight stream progress (Issue #10): process-memory snapshots only, no
/// database read. The console overlays these on its pending/routing rows while
/// a request is active; terminal accounting always comes from `/requests`.
async fn requests_live(State(state): State<AppState>) -> Response {
    Json(json!({ "requests": state.live.snapshot() })).into_response()
}
async fn request_record(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.request_record(&id).await {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => error(StatusCode::NOT_FOUND, "request not found"),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn attempts(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.attempts(&id).await {
        Ok(attempts) => Json(json!(attempts)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn request_bodies(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.request_bodies(&id).await {
        Ok(Some((request_body, response_body))) => {
            Json(json!({"request_body":request_body,"response_body":response_body})).into_response()
        }
        Ok(None) => error(StatusCode::NOT_FOUND, "no bodies recorded for this request"),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn test_provider(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    input: Option<Json<ProviderTestInput>>,
) -> Response {
    let provider = match state.store.providers().await {
        Ok(providers) => match providers.into_iter().find(|provider| provider.id == id) {
            Some(provider) => provider,
            None => return error(StatusCode::NOT_FOUND, "provider not found"),
        },
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    match test_provider_value(
        &state,
        provider,
        input.map(|Json(input)| input).unwrap_or_default(),
    )
    .await
    {
        Ok(models) => Json(json!({"models":models})).into_response(),
        Err((status, message)) => error(status, message),
    }
}
/// Catalog discovery for one provider, shared by the console test action and
/// the MCP `test_provider` tool: the same key selection, proxy binding and
/// passive proxy-health attribution in both.
pub(crate) async fn test_provider_value(
    state: &AppState,
    provider: crate::Provider,
    input: ProviderTestInput,
) -> Result<Vec<String>, (StatusCode, String)> {
    let (provider, secret) = resolve_test_target(state, provider, input).await?;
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
        crate::discovery::discover_models(&selection.client, &provider, &secret, &state.traffic)
            .await
    };
    if let Some(healthy) = proxy_health {
        state
            .proxies
            .record(
                &state.store,
                &selection,
                healthy,
                0,
                "provider discovery failed",
            )
            .await;
    }
    result.map_err(|message| (StatusCode::BAD_GATEWAY, message))
}
/// Real inference probe for one provider key, independent of catalog
/// discovery: a key can list models while `/chat/completions` is broken.
/// Sends one minimal non-streaming ping through the same legs and rewriting
/// as inference and never writes request-log records.
async fn probe_provider(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    input: Option<Json<ProviderProbeInput>>,
) -> Response {
    let provider = match state.store.providers().await {
        Ok(providers) => match providers.into_iter().find(|provider| provider.id == id) {
            Some(provider) => provider,
            None => return error(StatusCode::NOT_FOUND, "provider not found"),
        },
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let input = input.map(|Json(input)| input).unwrap_or_default();
    match probe_provider_value(&state, provider, input).await {
        Ok((model, outcome)) => {
            Json(json!({"model":model,"result":outcome.to_json()})).into_response()
        }
        Err((status, message)) => error(status, message),
    }
}
/// Real inference probe for one provider key, shared by the console probe
/// action and the MCP `probe_provider` tool. Returns the probed model and the
/// decoded outcome; never writes request-log records.
pub(crate) async fn probe_provider_value(
    state: &AppState,
    provider: crate::Provider,
    input: ProviderProbeInput,
) -> Result<(String, crate::probe::ProbeOutcome), (StatusCode, String)> {
    let model = match input
        .model
        .filter(|model| !model.trim().is_empty())
        .or_else(|| provider.models.first().cloned())
    {
        Some(model) => model,
        None => {
            return Err((
                StatusCode::BAD_REQUEST,
                "provider has no model to probe; add a model first".to_string(),
            ));
        }
    };
    let (provider, secret) = resolve_test_target(state, provider, input.test).await?;
    let legs = crate::server::candidate_protocols(
        &provider,
        &crate::server::InboundProtocol::Provider(crate::protocol::Protocol::OpenAI),
    );
    let outcome = crate::probe::probe_model_for(
        state,
        &provider,
        &secret,
        &model,
        &legs,
        &crate::rewrite::RewriteConfig::default(),
    )
    .await;
    Ok((model, outcome))
}
/// Resolves the provider row and decrypted upstream secret a catalog test or
/// inference probe uses: an explicit secret wins, otherwise a saved key (by
/// stable id, or the first address positionally). The error carries the HTTP
/// status the console answers with; the MCP surface keeps only the message.
async fn resolve_test_target(
    state: &AppState,
    mut provider: crate::Provider,
    input: ProviderTestInput,
) -> Result<(crate::Provider, String), (StatusCode, String)> {
    if let Some(headers) = input.headers {
        let rewrite = crate::rewrite::RewriteConfig {
            headers,
            ..Default::default()
        };
        if let Err(message) = crate::rewrite::validate(&rewrite) {
            return Err((StatusCode::BAD_REQUEST, message));
        }
        provider.rewrite.headers = rewrite.headers;
    }
    if let Some(protocol) = input.protocol {
        provider.protocol = protocol;
    }
    let endpoint_override = input
        .endpoint
        .filter(|endpoint| !endpoint.trim().is_empty());
    let explicit_endpoint = endpoint_override.is_some();
    if input.plugin_id.is_some() {
        provider.plugin_id = input.plugin_id;
    }
    if let Some(endpoint) = endpoint_override {
        provider.endpoint = endpoint;
    }
    if let Some(binding) = input.proxy_pool_id {
        provider.proxy_pool_id = binding;
    }
    // Validate the effective target, including a stored fallback. A draft
    // override can still be tested while the stored address needs repair.
    let validate_target = |provider: &crate::Provider| {
        crate::updates::validate_provider_endpoint(
            &provider.endpoint,
            provider.plugin_id.as_deref(),
        )
        .map_err(|message| (StatusCode::BAD_REQUEST, message))
    };
    if let Some(secret) = input.secret.filter(|secret| !secret.trim().is_empty()) {
        validate_target(&provider)?;
        return Ok((provider, secret));
    }
    let addresses = state
        .store
        .provider_endpoints(provider.id)
        .await
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
    let keys = state
        .store
        .provider_keys(provider.id)
        .await
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
    let key = if let Some(key_id) = input.key_id {
        // An id follows its owning address unless the user explicitly tests a
        // draft endpoint. Positional detection still targets the first address.
        keys.iter().find(|key| key.id == key_id)
    } else {
        let first_endpoint = addresses.first().map(|address| address.id);
        keys.iter()
            .filter(|key| key.endpoint_id.is_none() || key.endpoint_id == first_endpoint)
            .nth(input.key_index.unwrap_or(0))
    }
    .ok_or_else(|| {
        (
            StatusCode::BAD_REQUEST,
            if input.key_id.is_some() || input.key_index.is_some() {
                "provider key not found"
            } else {
                "provider has no enabled key"
            }
            .to_string(),
        )
    })?;
    if !explicit_endpoint {
        let address = match key.endpoint_id {
            Some(id) => Some(
                addresses
                    .iter()
                    .find(|address| address.id == id)
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            "provider key address not found".to_string(),
                        )
                    })?,
            ),
            None => addresses.first(),
        };
        if let Some(address) = address {
            provider.endpoint = address.endpoint.clone();
        }
    }
    validate_target(&provider)?;
    let secret = state
        .store
        .upstream_key_by_id(provider.id, key.id, &state.keys)
        .await
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    Ok((provider, secret))
}
/// Test a configured model against lmfpd's three-challenge reference detector.
/// This is a diagnostic probe, so it never enters inference quotas or request logs.
async fn fingerprint_provider(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<FingerprintInput>,
) -> Response {
    match fingerprint_provider_value(&state, id, input.model.trim()).await {
        Ok(value) => Json(value).into_response(),
        Err((status, message)) => error(status, message),
    }
}
/// One model fingerprint test for a provider, shared by the console's Model
/// Plaza action and the MCP `fingerprint_model` tool. The test becomes
/// history whether it succeeds or fails; the error carries the console's
/// HTTP status.
pub(crate) async fn fingerprint_provider_value(
    state: &AppState,
    id: i64,
    model: &str,
) -> Result<Value, (StatusCode, String)> {
    if model.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "model is required".to_string()));
    }
    let provider = match state.store.providers().await {
        Ok(providers) => match providers.into_iter().find(|provider| provider.id == id) {
            Some(provider) => provider,
            None => return Err((StatusCode::NOT_FOUND, "provider not found".to_string())),
        },
        Err(message) => return Err((StatusCode::INTERNAL_SERVER_ERROR, message)),
    };
    if !provider.models.iter().any(|candidate| candidate == model) {
        return Err((
            StatusCode::BAD_REQUEST,
            "provider does not serve this model".to_string(),
        ));
    }
    let outcome = crate::fingerprint::detect(state, &provider, model).await;
    // Every attempted test becomes history — a failed one included — so an
    // earlier result stays reviewable. A history write failure is logged and
    // never changes the diagnosis.
    let stored = match &outcome {
        Ok(value) => crate::fingerprint::stored_response(value),
        Err(message) => crate::fingerprint::failure_response(model, message),
    };
    if let Err(write) = state
        .store
        .record_fingerprint_run(provider.id, model, &stored)
        .await
    {
        eprintln!("fingerprint history write failed: {write}");
    }
    match outcome {
        Ok(value) => Ok(value),
        Err(message) if message == crate::probe::NO_KEY_SERVES_MODEL => {
            Err((StatusCode::BAD_REQUEST, message))
        }
        Err(message) => Err((StatusCode::BAD_GATEWAY, message)),
    }
}

#[derive(Deserialize)]
struct FingerprintHistoryQuery {
    model: String,
}

/// The stored tests of one provider model, newest first. Input errors are not
/// tests, so they are never part of the history.
async fn fingerprint_history(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Query(query): Query<FingerprintHistoryQuery>,
) -> Response {
    let model = query.model.trim();
    if model.is_empty() {
        return error(StatusCode::BAD_REQUEST, "model is required");
    }
    match state.store.provider(id).await {
        Ok(_) => {}
        Err(message) if message == "provider not found" => {
            return error(StatusCode::NOT_FOUND, message);
        }
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
    match state.store.fingerprint_runs(id, model).await {
        Ok(runs) => Json(json!({ "runs": runs })).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// Starts (or joins) the gateway's single context probe job for one provider
/// model. Validation is synchronous; the filler probes run in the background
/// and the console follows them through the GET below. Like the fingerprint
/// diagnostic this publishes no SSE domain and writes no request records.
async fn start_context_probe(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<ContextProbeInput>,
) -> Response {
    let model = input.model.trim();
    if model.is_empty() {
        return error(StatusCode::BAD_REQUEST, "model is required");
    }
    let provider = match state.store.provider(id).await {
        Ok(provider) => provider,
        Err(message) if message == "provider not found" => {
            return error(StatusCode::NOT_FOUND, message);
        }
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    if !provider.models.iter().any(|candidate| candidate == model) {
        return error(
            StatusCode::BAD_REQUEST,
            "provider does not serve this model",
        );
    }
    if let Some(key_id) = input.key_id {
        let keys = match state.store.provider_keys(id).await {
            Ok(keys) => keys,
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let Some(key) = keys.iter().find(|key| key.id == key_id) else {
            return error(StatusCode::BAD_REQUEST, "provider key not found");
        };
        if key
            .models
            .as_ref()
            .is_some_and(|models| !models.iter().any(|item| item == model))
        {
            return error(StatusCode::BAD_REQUEST, crate::probe::NO_KEY_SERVES_MODEL);
        }
    }
    // The advertised window comes from the same synced metadata the
    // context-fit strategy reads; without it there is nothing to probe against.
    let advertised = state
        .snapshots
        .get()
        .contexts
        .get(&crate::metadata::bare_id(model))
        .copied();
    let Some(advertised) = advertised else {
        return error(
            StatusCode::BAD_REQUEST,
            "no synced context length for this model; sync model metadata first",
        );
    };
    if advertised <= crate::context_probe::ADVERTISED_HEADROOM {
        return error(
            StatusCode::BAD_REQUEST,
            "synced context length is too small to probe",
        );
    }
    let job = crate::context_probe::start(
        &state,
        provider,
        model.to_string(),
        advertised,
        input.key_id,
    );
    (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
}
/// The gateway's newest context probe job, running or finished; `null` when
/// this process has not probed. The snapshot names its provider and model.
async fn context_probe_job(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.provider(id).await {
        Ok(_) => {}
        Err(message) if message == "provider not found" => {
            return error(StatusCode::NOT_FOUND, message);
        }
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
    match state.context_probe_jobs.get() {
        Some(job) => Json(job.snapshot()).into_response(),
        None => Json(Value::Null).into_response(),
    }
}
/// Cancels the running context probe: the in-flight probe finishes, but no
/// further probe is sent and no result is reported.
async fn cancel_context_probe(State(state): State<AppState>, Path(_id): Path<i64>) -> Response {
    match state.context_probe_jobs.running() {
        Some(job) if job.try_cancel() => {
            (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
        }
        _ => error(StatusCode::CONFLICT, "no context probe in progress"),
    }
}
async fn test_route(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let route = match state.store.routes().await {
        Ok(routes) => match routes.into_iter().find(|route| route.id == id) {
            Some(route) => route,
            None => return error(StatusCode::NOT_FOUND, "route not found"),
        },
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let providers = match state.store.providers().await {
        Ok(providers) => providers,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let mut results = Vec::new();
    for (provider_id, model) in &route.candidates {
        let Some(provider) = providers
            .iter()
            .find(|provider| provider.id == *provider_id)
        else {
            results.push(json!({"provider_id":provider_id,"provider":null,"model":model,"enabled":false,"result":{"ok":false,"latency_ms":0,"endpoint":null,"error":"provider not found","reply":null}}));
            continue;
        };
        if !provider.enabled {
            results.push(json!({"provider_id":provider.id,"provider":provider.name,"model":model,"enabled":false,"result":{"ok":false,"latency_ms":0,"endpoint":null,"error":"provider disabled","reply":null}}));
            continue;
        }
        let outcome = match crate::probe::probe_route_candidate(
            &state,
            provider,
            model,
            &route.rewrite,
        )
        .await
        {
            Ok(outcome) => outcome,
            Err(message) => {
                results.push(json!({"provider_id":provider.id,"provider":provider.name,"model":model,"enabled":true,"result":{"ok":false,"latency_ms":0,"endpoint":null,"error":message,"reply":null}}));
                continue;
            }
        };
        results.push(json!({"provider_id":provider.id,"provider":provider.name,"model":model,"enabled":true,"result":outcome.to_json()}));
    }
    Json(json!({"route":route.slug,"candidates":results})).into_response()
}
async fn add_key(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<serde_json::Value>,
) -> Response {
    let Some(secret) = input.get("secret").and_then(serde_json::Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "secret required");
    };
    let models = match input.get("models") {
        None | Some(serde_json::Value::Null) => None,
        Some(value) => match serde_json::from_value::<Vec<String>>(value.clone()) {
            Ok(models) => Some(models),
            Err(_) => return error(StatusCode::BAD_REQUEST, "models must be a string array"),
        },
    };
    let endpoint_id = input.get("endpoint_id").and_then(serde_json::Value::as_i64);
    match state
        .store
        .add_provider_key(id, secret, models.as_deref(), endpoint_id, &state.keys)
        .await
    {
        Ok(id) => Json(json!({"id":id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn list_provider_keys(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.provider_keys(id).await {
        Ok(keys) => Json(json!(
            keys.into_iter()
                .map(|key| json!({"id":key.id,"models":key.models,"endpoint_id":key.endpoint_id}))
                .collect::<Vec<_>>()
        ))
        .into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn update_provider_key_models(
    State(state): State<AppState>,
    Path((id, key_id)): Path<(i64, i64)>,
    Json(input): Json<ProviderKeyModelsUpdate>,
) -> Response {
    match state
        .store
        .set_provider_key_models(id, key_id, input.models.as_deref())
        .await
    {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_provider_key(
    State(state): State<AppState>,
    Path((id, key_id)): Path<(i64, i64)>,
) -> Response {
    match state.store.delete_provider_key(id, key_id).await {
        Ok(true) => {
            if let Some(response) =
                refresh_runtime_after_write(&state, &["providers", "routes"]).await
            {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "provider key not found"),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// Stages the removal and answers at once; the attempt rewrite and the final
/// delete continue on a background task (issue #23).
async fn delete_provider(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.begin_delete_provider(id).await {
        Ok(true) => {
            crate::deletion::spawn(state.clone(), crate::store::Deletion::Provider(id));
            if let Some(response) = refresh_runtime_after_write(&state, PROVIDER_DELETED).await {
                return response;
            }
            Json(json!({"deleted": true})).into_response()
        }
        Ok(false) => error(StatusCode::NOT_FOUND, "provider not found"),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn set_price(State(state): State<AppState>, Json(input): Json<PriceInput>) -> Response {
    match state
        .store
        .set_model_price(
            input.provider_id,
            &input.model,
            input.input_price_micros,
            input.output_price_micros,
            input.cache_read_price_micros,
            input.cache_write_price_micros,
        )
        .await
    {
        Ok(()) => {
            if let Some(response) =
                refresh_runtime_after_write(&state, &["providers", "routes"]).await
            {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn public_origin(request: axum::extract::Request, next: Next) -> Response {
    if let Some(origin) = request
        .headers()
        .get("origin")
        .and_then(|value| value.to_str().ok())
    {
        let host = request
            .headers()
            .get("host")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let allowed = ["http://localhost:5173", "http://127.0.0.1:5173"].contains(&origin)
            || origin
                .strip_prefix("http://")
                .or_else(|| origin.strip_prefix("https://"))
                == Some(host);
        if !allowed {
            return error(StatusCode::FORBIDDEN, "management origin rejected");
        }
    }
    next.run(request).await
}
async fn set_policy(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(policy): Json<crate::policy::ClientPolicy>,
) -> Response {
    use crate::policy::PolicyWriteError;
    match state.store.set_client_policy_checked(id, &policy).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(cause) => {
            let status = match &cause {
                PolicyWriteError::MissingKey => StatusCode::NOT_FOUND,
                PolicyWriteError::Invalid(_) => StatusCode::BAD_REQUEST,
                PolicyWriteError::Storage(source) => {
                    eprintln!(
                        "management: client key policy storage failed: {}",
                        crate::db_settings::sanitize_error(&source.to_string())
                    );
                    StatusCode::INTERNAL_SERVER_ERROR
                }
                PolicyWriteError::Encoding(_) => StatusCode::INTERNAL_SERVER_ERROR,
            };
            error(status, cause.to_string())
        }
    }
}
async fn model_groups(State(state): State<AppState>) -> Response {
    match state.store.model_groups().await {
        Ok(groups) => Json(json!({"groups":groups})).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
#[derive(Deserialize)]
struct ModelGroupBody {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    members: Vec<String>,
}
async fn create_model_group(
    State(state): State<AppState>,
    Json(body): Json<ModelGroupBody>,
) -> Response {
    match state
        .store
        .create_model_group(&body.name, &body.description, &body.members)
        .await
    {
        Ok(group) => Json(group).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn update_model_group(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<ModelGroupBody>,
) -> Response {
    match state
        .store
        .update_model_group(id, &body.name, &body.description, &body.members)
        .await
    {
        Ok(group) => Json(group).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_model_group(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.delete_model_group(id).await {
        Ok(()) => Json(json!({"deleted":true})).into_response(),
        Err(message) if message.contains("referenced") => error(StatusCode::CONFLICT, message),
        Err(message) => error(StatusCode::NOT_FOUND, message),
    }
}
async fn update_settings(
    State(state): State<AppState>,
    Json(input): Json<std::collections::HashMap<String, serde_json::Value>>,
) -> Response {
    // A replica mirrors every setting that is not site-local; a request may
    // still carry them (an older console), so only the local keys are written.
    let input = if state.store.site_role().await == crate::replication::SiteRole::Replica {
        input
            .into_iter()
            .filter(|(key, _)| crate::replication::LOCAL_SETTINGS.contains(&key.as_str()))
            .collect::<std::collections::HashMap<_, _>>()
    } else {
        input
    };
    // The console posts all three normalize keys in ONE request: validate the
    // whole merged candidate set BEFORE the first write, so a rejected set can
    // never leave half-applied rules (per-key validation alone depends on the
    // HashMap's random iteration order).
    if input
        .keys()
        .any(|key| crate::normalize::is_normalize_key(key))
    {
        let merged = match state.store.settings().await {
            Ok(mut stored) => {
                for (key, value) in &input {
                    if crate::normalize::is_normalize_key(key) {
                        stored.insert(key.clone(), value.clone());
                    }
                }
                stored
            }
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let validated = crate::normalize::rules_from_settings(&merged)
            .and_then(|rules| crate::normalize::validate(&rules));
        if let Err(message) = validated {
            return error(StatusCode::BAD_REQUEST, message);
        }
    }
    if let Err(message) = state.store.set_settings_batch(&input).await {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let retention_changed =
        input.contains_key("body_retention_days") || input.contains_key("stats_retention_days");
    if let Some(response) = refresh_runtime_after_write(&state, &["settings"]).await {
        return response;
    }
    // Apply a new retention window immediately instead of waiting for the
    // next hourly sweep; the sweep publishes the requests/analytics hint.
    if retention_changed {
        apply_retention_now(&state);
    }
    StatusCode::OK.into_response()
}

/// Starts one retention sweep in the background: the caller has just saved a
/// new `body_retention_days`, and waiting for the hourly sweep would keep the
/// old window's rows for up to an hour.
pub(crate) fn apply_retention_now(state: &AppState) {
    let store = state.store.clone();
    let events = state.events.clone();
    tokio::spawn(async move {
        if let Err(message) = store.enforce_retention(&events).await {
            eprintln!("retention sweep failed: {message}");
        }
    });
}

/// Tries the privacy policy against one piece of text. The optional
/// `settings` object overlays unsaved privacy_* drafts, so the console can
/// preview a change before storing it. Nothing is persisted or published.
async fn privacy_dry_run(
    State(state): State<AppState>,
    Json(input): Json<PrivacyDryRunInput>,
) -> Response {
    if input.text.len() > 1024 * 1024 {
        return error(StatusCode::BAD_REQUEST, "text exceeds 1 MiB");
    }
    let mut settings = match state.store.settings().await {
        Ok(settings) => settings,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    for (key, value) in input.settings {
        if !crate::privacy::SETTING_KEYS.contains(&key.as_str()) {
            continue;
        }
        if let Err(message) = crate::privacy::validate_setting(&key, &value) {
            return error(StatusCode::BAD_REQUEST, message);
        }
        settings.insert(key, value);
    }
    let Some(policy) = crate::privacy::policy(&settings) else {
        return Json(json!({"enabled": false, "findings": []})).into_response();
    };
    let key = crate::privacy::placeholder_key(&state.keys.backup_master_key());
    let findings: Vec<Value> = crate::privacy::dry_run(&policy, &key, &input.text)
        .into_iter()
        // Offsets are UTF-16 code units, the index a browser's string
        // slicing uses, so the console can highlight the span as is.
        .map(|(kind, start, end, placeholder)| {
            let utf16 = |index: usize| input.text[..index].encode_utf16().count();
            json!({"kind": kind.as_str(), "start": utf16(start), "end": utf16(end), "placeholder": placeholder})
        })
        .collect();
    Json(json!({
        "enabled": true,
        "action": policy.action,
        "restore": policy.restore,
        "findings": findings,
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct PrivacyDryRunInput {
    text: String,
    #[serde(default)]
    settings: std::collections::HashMap<String, Value>,
}

async fn settings(State(state): State<AppState>) -> Response {
    match state.store.settings().await {
        Ok(settings) => Json(json!(settings)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// Console and MCP share the same validated `period=all` cache entries.
async fn all_time_aggregate<F, Fut>(
    cache: &crate::analytics_cache::AllTimeCache,
    key: String,
    (from, to): (Option<&str>, Option<&str>),
    group_by: Option<&str>,
    compute: F,
) -> Result<serde_json::Value, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<serde_json::Value, String>>,
{
    // Cache hits skip the store, so enforce the same window and grouping
    // rules before reading or claiming an entry.
    crate::settings::period_window("all", from, to)?;
    if let Some(group_by) = group_by {
        crate::settings::usage_group(group_by)?;
    }
    cache.get_or_compute(&key, compute).await
}
/// The `key_id` scope as a cache-key fragment; `-` is the unscoped read.
fn scope_key(key_id: Option<i64>) -> String {
    key_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "-".to_string())
}
async fn analytics(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let period = query.get("period").map(String::as_str).unwrap_or("30 days");
    let (from, to) = range_bounds(&query);
    let sections = match query.get("fields") {
        None => crate::settings::AnalyticsSections::ALL,
        Some(raw) => match crate::settings::AnalyticsSections::parse(raw) {
            Ok(sections) => sections,
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        },
    };
    let key_id = match key_scope(&state, &query).await {
        Ok(key_id) => key_id,
        Err(bad) => return key_scope_error(bad),
    };
    match analytics_value(&state, period, from, to, key_id, sections).await {
        Ok(analytics) => Json(analytics).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
pub(crate) async fn analytics_value(
    state: &AppState,
    period: &str,
    from: Option<&str>,
    to: Option<&str>,
    key_id: Option<i64>,
    sections: crate::settings::AnalyticsSections,
) -> Result<Value, String> {
    let compute = || {
        state
            .store
            .analytics_for_sections(period, from, to, key_id, &sections)
    };
    if period == "all" {
        all_time_aggregate(
            &state.all_time_cache,
            format!("analytics|{}|{}", scope_key(key_id), sections.key()),
            (from, to),
            None,
            compute,
        )
        .await
    } else {
        compute().await
    }
}
/// The Overview's year activity grid: daily buckets over the 53 Monday-first
/// weeks it shows.
async fn analytics_activity(State(state): State<AppState>) -> Response {
    match state.store.activity_calendar(chrono::Utc::now()).await {
        Ok(calendar) => Json(calendar).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn usage(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let period = query.get("period").map(String::as_str).unwrap_or("30 days");
    let group_by = query.get("group_by").map(String::as_str).unwrap_or("key");
    let (from, to) = range_bounds(&query);
    let key_id = match key_scope(&state, &query).await {
        Ok(key_id) => key_id,
        Err(bad) => return key_scope_error(bad),
    };
    match usage_value(&state, period, group_by, from, to, key_id).await {
        Ok(usage) => Json(usage).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
pub(crate) async fn usage_value(
    state: &AppState,
    period: &str,
    group_by: &str,
    from: Option<&str>,
    to: Option<&str>,
    key_id: Option<i64>,
) -> Result<Value, String> {
    let compute = || state.store.usage_for(period, group_by, from, to, key_id);
    if period == "all" {
        all_time_aggregate(
            &state.all_time_cache,
            format!("usage|{group_by}|{}", scope_key(key_id)),
            (from, to),
            Some(group_by),
            compute,
        )
        .await
    } else {
        compute().await
    }
}
async fn audit(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let paginated = [
        "page",
        "page_size",
        "from",
        "to",
        "search",
        "tool",
        "only_failed",
    ]
    .iter()
    .any(|key| query.contains_key(*key));
    if paginated {
        if query.contains_key("limit") {
            return error(
                StatusCode::BAD_REQUEST,
                "use page_size instead of limit for paginated audit queries",
            );
        }
        let (page, page_size) = match parse_page(&query, 50) {
            Ok(page) => page,
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        };
        let (from, to) = match parse_log_time_range(&query) {
            Ok(range) => range,
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        };
        let only_failed = match query.get("only_failed").map(String::as_str) {
            None | Some("false") => false,
            Some("true") => true,
            Some(_) => return error(StatusCode::BAD_REQUEST, "only_failed must be true or false"),
        };
        return match state
            .store
            .mcp_audit_page(
                page,
                page_size,
                crate::observability::AuditFilters {
                    from: from.as_deref(),
                    to: to.as_deref(),
                    search: query.get("search").map(String::as_str),
                    tool: query.get("tool").map(String::as_str),
                    only_failed,
                },
            )
            .await
        {
            Ok(records) => Json(records).into_response(),
            Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
    }
    let limit = match query.get("limit") {
        Some(raw) => match raw.trim().parse::<i64>() {
            // SQLite treats LIMIT -1 as "no limit"; a negative value must
            // never turn the audit page into a full-table dump.
            Ok(limit) if (1..=1000).contains(&limit) => limit,
            Ok(_) => {
                return error(StatusCode::BAD_REQUEST, "limit must be between 1 and 1000");
            }
            Err(_) => return error(StatusCode::BAD_REQUEST, "limit must be an integer"),
        },
        None => 100,
    };
    match state.store.mcp_audit(limit).await {
        Ok(records) => Json(records).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// `GET /audit/tools` — the tool names of the retained audit history for the
/// console's filter, read apart from the paged rows (issue #56).
async fn audit_tools(State(state): State<AppState>) -> Response {
    match state.store.mcp_audit_tools().await {
        Ok(tools) => Json(json!({ "tools": tools })).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn groups(State(state): State<AppState>) -> Response {
    match state.store.channel_groups().await {
        Ok(groups) => Json(groups).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn set_group(
    State(state): State<AppState>,
    Json(input): Json<serde_json::Value>,
) -> Response {
    let Some(id) = input.get("id").and_then(serde_json::Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "group id required");
    };
    let id = id.trim();
    if id.is_empty() {
        return error(StatusCode::BAD_REQUEST, "group id required");
    }
    if crate::policy::is_builtin_channel_group(id) {
        return error(
            StatusCode::BAD_REQUEST,
            "built-in channel group cannot be modified",
        );
    }
    let Some(name) = input.get("name").and_then(serde_json::Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "group name required");
    };
    let description = input
        .get("description")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    match state.store.set_group(id, name, description).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
#[derive(Deserialize)]
struct ChannelGroupBody {
    name: String,
    #[serde(default)]
    description: Option<String>,
}
async fn update_group(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<ChannelGroupBody>,
) -> Response {
    match state
        .store
        .update_channel_group(&id, &body.name, body.description.as_deref())
        .await
    {
        Ok(group) => Json(group).into_response(),
        Err(message) if message.contains("not found") => error(StatusCode::NOT_FOUND, message),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_group(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.store.delete_channel_group(&id).await {
        Ok(()) => Json(json!({"deleted":true})).into_response(),
        Err(message) if message.contains("referenced") => error(StatusCode::CONFLICT, message),
        Err(message) if message.contains("not found") => error(StatusCode::NOT_FOUND, message),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
struct Enabled(bool);

impl FromRequest<AppState> for Enabled {
    type Rejection = Response;

    async fn from_request(
        request: axum::extract::Request,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Json(input) = Json::<Value>::from_request(request, state)
            .await
            .map_err(IntoResponse::into_response)?;
        input
            .get("enabled")
            .and_then(Value::as_bool)
            .map(Self)
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "enabled must be a boolean"))
    }
}

async fn provider_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Enabled(enabled): Enabled,
) -> Response {
    match state.store.set_provider_enabled(id, enabled).await {
        Ok(()) => {
            if let Some(response) =
                refresh_runtime_after_write(&state, &["providers", "routes"]).await
            {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Err(message) if message.contains("not found") => error(StatusCode::NOT_FOUND, message),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn route_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Enabled(enabled): Enabled,
) -> Response {
    match state.store.set_route_enabled(id, enabled).await {
        Ok(()) => {
            if let Some(response) = refresh_runtime_after_write(&state, &["routes"]).await {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Err(message) if message.contains("not found") => error(StatusCode::NOT_FOUND, message),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_route(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.delete_route(id).await {
        Ok(()) => {
            if let Some(response) = refresh_runtime_after_write(&state, &["routes"]).await {
                return response;
            }
            StatusCode::OK.into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_all_routes(State(state): State<AppState>) -> Response {
    match state.store.delete_all_routes().await {
        Ok(deleted) => {
            if let Some(response) = refresh_runtime_after_write(&state, &["routes"]).await {
                return response;
            }
            Json(json!({ "deleted": deleted })).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn client_key_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Enabled(enabled): Enabled,
) -> Response {
    match state.store.set_client_key_enabled(id, enabled).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) if message.contains("not found") => error(StatusCode::NOT_FOUND, message),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn clear_requests(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    // The rows go in batches off this request; a second call while the clear
    // runs returns the running job. `keep_stats=1` clears the details only
    // and keeps the hourly usage statistics (issue #34).
    let keep_stats = query
        .get("keep_stats")
        .is_some_and(|value| value == "1" || value == "true");
    let job = crate::request_clear::start_clear(&state, keep_stats);
    (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
}

/// `GET /api/v1/requests/clear`: the newest clear job of this process,
/// `null` before any. Administrator-only like the DELETE it follows.
async fn request_clear_job(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    let job = state
        .request_clear_jobs
        .get()
        .map(|job| serde_json::to_value(job.snapshot()).unwrap_or(Value::Null))
        .unwrap_or(Value::Null);
    Json(job).into_response()
}
async fn list_plugins(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    let admin = session.role == UserRole::Admin;
    match plugin_list_projection(&state, admin, admin).await {
        Ok(records) => Json(records).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
/// The plugin-list projection shared with the MCP `list_plugins` tool.
/// Non-administrator callers receive plugin metadata and configuration
/// presence only. Administrator responses can include the stored config for
/// the console's configuration editor.
pub(crate) async fn plugin_list_value(
    state: &AppState,
    include_sensitive_config: bool,
) -> Result<Vec<Value>, String> {
    plugin_list_projection(state, include_sensitive_config, false).await
}

// Match host_http's exact origin comparison. Never return paths or queries
// from declarations that cannot match a request.
fn add_http_origins(value: &mut Value, declared: &[String]) {
    let origins: Vec<_> = declared
        .iter()
        .filter_map(|raw| {
            let url = url::Url::parse(raw).ok()?;
            let origin = raw.trim_end_matches('/');
            (matches!(url.scheme(), "http" | "https")
                && url.origin().ascii_serialization() == origin)
                .then_some(origin)
        })
        .collect();
    value["http_origins_invalid"] = json!(origins.len() != declared.len());
    value["http_origins"] = json!(origins);
}

async fn plugin_list_projection(
    state: &AppState,
    include_sensitive_config: bool,
    include_http_origins: bool,
) -> Result<Vec<Value>, String> {
    Ok(state
        .store
        .plugin_records()
        .await?
        .into_iter()
        .map(|record| {
            let config_present = record
                .config
                .as_object()
                .is_some_and(|config| !config.is_empty());
            let config_schema = if include_sensitive_config {
                record.manifest.config_schema.clone()
            } else {
                redact_plugin_schema_defaults(&record.manifest.config_schema)
            };
            let mut value = json!({
                "id": record.id,
                "name": record.name,
                "version": record.version,
                "enabled": record.enabled,
                "status": record.status,
                "description": record.manifest.description,
                "events": record.manifest.events,
                "permissions": record.manifest.permissions,
                "priority": record.manifest.priority,
                "has_ui": record.manifest.ui.is_some(),
                "ui_title": record.manifest.ui.as_ref().map(|ui| ui.title.clone()).unwrap_or_default(),
                "config_schema": config_schema,
                "config": if include_sensitive_config { record.config } else { json!({}) },
                "config_present": config_present,
                "sha256": record.sha256,
                "installed_at": record.installed_at,
                "updated_at": record.updated_at,
            });
            if include_http_origins {
                add_http_origins(&mut value, &record.manifest.http_origins);
            }
            value
        })
        .collect())
}

fn redact_plugin_schema_defaults(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "default")
                .map(|(key, value)| (key.clone(), redact_plugin_schema_defaults(value)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.iter().map(redact_plugin_schema_defaults).collect())
        }
        _ => value.clone(),
    }
}
async fn read_plugin_package(
    mut multipart: axum::extract::Multipart,
) -> Result<crate::plugin::Package, Box<Response>> {
    let mut package = None;
    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(err) => return Err(Box::new(crate::server::multipart_error(err))),
        };
        if field.name() == Some("package") {
            match field.bytes().await {
                Ok(bytes) => package = Some(bytes),
                Err(err) => return Err(Box::new(crate::server::multipart_error(err))),
            }
        }
    }
    crate::plugin::parse_package(
        &package
            .ok_or_else(|| Box::new(error(StatusCode::BAD_REQUEST, "package field required")))?,
    )
    .map_err(|message| Box::new(error(StatusCode::BAD_REQUEST, message)))
}

// Parsing validates the archive and manifest without compiling or invoking the module.
async fn preview_plugin(multipart: axum::extract::Multipart) -> Response {
    let Ok(parsed) = read_plugin_package(multipart).await else {
        return error(StatusCode::BAD_REQUEST, "invalid plugin package");
    };
    let mut value = json!({
        "id": parsed.manifest.id,
        "name": parsed.manifest.name,
        "version": parsed.manifest.version,
        "sha256": parsed.sha256,
        "permissions": parsed.manifest.permissions,
    });
    add_http_origins(&mut value, &parsed.manifest.http_origins);
    Json(value).into_response()
}

// Legacy clients may omit the entire review. With a reviewed candidate,
// omitting both installed fields means the console saw a fresh install.
#[derive(Deserialize)]
struct PluginReview {
    reviewed_version: Option<String>,
    reviewed_sha256: Option<String>,
    reviewed_installed_sha256: Option<String>,
    reviewed_installed_enabled: Option<bool>,
}

impl PluginReview {
    fn matches(&self, version: &str, sha256: &str) -> bool {
        match (&self.reviewed_version, &self.reviewed_sha256) {
            (None, None) => {
                self.reviewed_installed_sha256.is_none()
                    && self.reviewed_installed_enabled.is_none()
            }
            (Some(v), Some(hash)) => v == version && hash == sha256,
            _ => false,
        }
    }
}

fn stale_plugin_review() -> Response {
    coded_error(
        StatusCode::CONFLICT,
        "plugin_review_changed",
        "plugin package or installed state changed since review",
    )
}

fn plugin_refusal(reason: crate::plugin_install::InstallRefusal) -> Response {
    use crate::plugin_install::InstallRefusal;
    match reason {
        InstallRefusal::ReviewChanged => stale_plugin_review(),
        InstallRefusal::Busy => coded_error(
            StatusCode::CONFLICT,
            "plugin_install_busy",
            "another operation on this plugin is already running",
        ),
        InstallRefusal::Rejected(message) => error(StatusCode::BAD_REQUEST, message),
        InstallRefusal::Unavailable(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

async fn install_plugin(
    State(state): State<AppState>,
    Query(review): Query<PluginReview>,
    multipart: axum::extract::Multipart,
) -> Response {
    let parsed = match read_plugin_package(multipart).await {
        Ok(parsed) => parsed,
        Err(response) => return *response,
    };
    if !review.matches(&parsed.manifest.version, &parsed.sha256) {
        return stale_plugin_review();
    }
    use crate::plugin_install::InstalledReview;
    let installed = match (
        review.reviewed_installed_sha256,
        review.reviewed_installed_enabled,
    ) {
        (None, None) if review.reviewed_sha256.is_none() => InstalledReview::Unreviewed,
        (None, None) => InstalledReview::Absent,
        (Some(sha256), Some(enabled)) => InstalledReview::Present { sha256, enabled },
        _ => return stale_plugin_review(),
    };
    // Compiling the module, a `plugin.migrate` hook and the runtime reload
    // take as long as the WASM does; they run as a job (no cancellation, see
    // `plugin_install.rs`) the console follows through `plugin_install_status`.
    let job = match crate::plugin_install::start_install(&state, parsed, installed).await {
        Ok(job) => job,
        Err(reason) => return plugin_refusal(reason),
    };
    (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
}

#[derive(Deserialize)]
struct PluginInstallStatusQuery {
    /// Follows the installation of this plugin alone, so a console keeps
    /// track of its own install while another plugin installs.
    plugin_id: Option<String>,
}

/// `GET /plugins/install` — the installation started last in this process
/// (`null` before any), or the one of `?plugin_id=` when given; readable by
/// every role like the plugin listing.
async fn plugin_install_status(
    State(state): State<AppState>,
    Query(query): Query<PluginInstallStatusQuery>,
) -> Response {
    let job = match query.plugin_id.as_deref() {
        Some(plugin_id) => state.plugin_install_jobs.get_for(plugin_id),
        None => state.plugin_install_jobs.get(),
    };
    Json(job.map(|job| job.snapshot())).into_response()
}

async fn set_plugin_enabled(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(review): Query<PluginReview>,
    Enabled(enabled): Enabled,
) -> Response {
    let _claim = match state.plugin_install_jobs.claim(&id) {
        Ok(claim) => claim,
        Err(reason) => return plugin_refusal(reason),
    };
    let plugin_changes = state.plugins.change_guard().await;
    let record = match state.store.plugin(&id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error(StatusCode::NOT_FOUND, "plugin not found"),
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    if record.status == "uninstalling" {
        return error(StatusCode::CONFLICT, "plugin is uninstalling");
    }
    let status = if enabled { "enabled" } else { "disabled" };
    if enabled && !review.matches(&record.version, &record.sha256) {
        return stale_plugin_review();
    }
    if enabled && review.reviewed_sha256.is_some() {
        match state
            .store
            .enable_reviewed_plugin(&id, &record.sha256)
            .await
        {
            Ok(true) => {}
            Ok(false) => return stale_plugin_review(),
            Err(message) => return error(StatusCode::BAD_REQUEST, message),
        }
    } else if let Err(message) = state.store.set_plugin_enabled(&id, enabled, status).await {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let retired = match state
        .plugins
        .reload_under_guard(&state.store, &plugin_changes)
        .await
    {
        Ok(retired) => retired,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    drop(plugin_changes);
    crate::plugin::SharedRuntime::close_retired_sessions(retired).await;
    let event = if enabled {
        "plugin.enabled"
    } else {
        "plugin.disabled"
    };
    if record.enabled != enabled && record.manifest.has_event(event) {
        let selection = crate::plugin::host_http_client(&state).await;
        let runtime = {
            let runtime = state.plugins.read().await;
            runtime.invocation_snapshot(&id)
        };
        let Some(runtime) = runtime else {
            return error(StatusCode::CONFLICT, "plugin runtime is unavailable");
        };
        if let Err(message) = crate::plugin::invoke_with_selection(
            &state,
            &runtime,
            &selection,
            &record,
            event,
            json!({}),
            None,
        )
        .await
        {
            eprintln!("plugin {id} {event} failed: {message}");
        }
    }
    StatusCode::OK.into_response()
}
async fn set_plugin_config(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(config): Json<serde_json::Value>,
) -> Response {
    if !config.is_object() {
        return error(StatusCode::BAD_REQUEST, "config must be an object");
    }
    let _claim = match state.plugin_install_jobs.claim(&id) {
        Ok(claim) => claim,
        Err(reason) => return plugin_refusal(reason),
    };
    let _plugin_changes = state.plugins.change_guard().await;
    match state.store.set_plugin_config(&id, &config).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) if message == "plugin not found" => error(StatusCode::NOT_FOUND, message),
        Err(message) if message == "plugin is uninstalling" => error(StatusCode::CONFLICT, message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "plugin configuration was not saved",
        ),
    }
}
async fn delete_plugin(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let _claim = match state.plugin_install_jobs.claim(&id) {
        Ok(claim) => claim,
        Err(reason) => return plugin_refusal(reason),
    };
    let plugin_changes = state.plugins.change_guard().await;
    if let Err(message) = state
        .store
        .set_plugin_enabled(&id, false, "uninstalling")
        .await
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let retired = match state
        .plugins
        .reload_under_guard(&state.store, &plugin_changes)
        .await
    {
        Ok(retired) => retired,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    if let Err(message) = state.store.delete_plugin(&id).await {
        drop(plugin_changes);
        crate::plugin::SharedRuntime::close_retired_sessions(retired).await;
        return error(StatusCode::BAD_REQUEST, message);
    }
    drop(plugin_changes);
    crate::plugin::SharedRuntime::close_retired_sessions(retired).await;
    StatusCode::OK.into_response()
}
async fn plugin_ui_bundle(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(record) = state.store.plugin(&id).await.ok().flatten() else {
        return error(StatusCode::NOT_FOUND, "plugin not found");
    };
    if record.manifest.ui.is_none() {
        return error(StatusCode::NOT_FOUND, "plugin has no ui");
    }
    let session = crate::crypto::random_token("sepia_plugin_");
    let document = match crate::plugin::ui_document(&record, &session) {
        Ok(document) => document,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            ),
        ],
        Json(json!({"session": session, "document": document})),
    )
        .into_response()
}
async fn plugin_rpc(
    State(state): State<AppState>,
    Path((id, path)): Path<(String, String)>,
    headers: HeaderMap,
    Json(input): Json<serde_json::Value>,
) -> Response {
    if path.is_empty()
        || path.starts_with('/')
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment.chars().all(|character| character == '.'))
        || path.contains(['\\', '%'])
        || path.chars().any(char::is_control)
    {
        return error(StatusCode::BAD_REQUEST, "invalid plugin RPC path");
    }
    let Some(record) = state.store.plugin(&id).await.ok().flatten() else {
        return error(StatusCode::NOT_FOUND, "plugin not found");
    };
    if !record.enabled {
        return error(StatusCode::CONFLICT, "plugin is disabled");
    }
    if !record.manifest.has_event("http.rpc") {
        return error(StatusCode::FORBIDDEN, "plugin does not expose rpc");
    }
    // An admin-authenticated RPC may borrow the invoking session so a plugin
    // with the `admin` permission can drive the management API (e.g. imports).
    let admin = if record.manifest.has_permission("admin") {
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        let host = headers
            .get(header::HOST)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let forwarded_proto = headers
            .get("x-forwarded-proto")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        let scheme = if forwarded_proto == "https" || host.ends_with(":443") {
            "https"
        } else {
            "http"
        };
        if host.is_empty() || cookie.is_empty() {
            None
        } else {
            Some(crate::plugin::AdminContext {
                base_url: format!("{scheme}://{host}"),
                cookie,
            })
        }
    } else {
        None
    };
    let (runtime, session) = {
        let runtime = state.plugins.read().await;
        let Some(invocation) = runtime.invocation_snapshot(&id) else {
            return error(StatusCode::CONFLICT, "plugin runtime is unavailable");
        };
        let session = runtime.sessions.get(&id).cloned();
        (invocation, session)
    };
    let _serial = match &session {
        Some(hub) => Some(hub.rpc.lock().await),
        None => None,
    };
    let mut payload = json!({"path": path, "body": input});
    if session.is_some() {
        let scheme = if state.secure_cookie
            || headers
                .get(header::ORIGIN)
                .is_some_and(|o| o.as_bytes().starts_with(b"https://"))
            || state.trusted_proxy
                && headers
                    .get("x-forwarded-proto")
                    .is_some_and(|p| p == "https")
        {
            "https"
        } else {
            "http"
        };
        if let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) {
            payload["origin"] = json!(format!("{scheme}://{host}"));
        }
    }
    let selection = crate::plugin::host_http_client(&state).await;
    match crate::plugin::invoke_with_selection(
        &state, &runtime, &selection, &record, "http.rpc", payload, admin,
    )
    .await
    {
        Ok(value) => ([(header::CACHE_CONTROL, "no-store")], Json(value)).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}
/// Management mutation path prefixes → workspace domains the console re-reads.
/// Mirrors the `run(...)` domain sets used by the frontend call sites; paths
/// outside this table (`/auth`, `/users`, `/update`) do not change workspace
/// data, so they publish nothing. The AI service pool has no console domain.
/// Only replicas need its configuration version.
const MUTATION_DOMAINS: &[(&str, &[&str])] = &[
    ("/providers", &["providers", "routes"]),
    ("/routes", &["routes"]),
    ("/models/pricing", &["providers", "routes"]),
    ("/models/metadata", &["providers", "routes"]),
    ("/keys", &["keys"]),
    ("/groups", &["groups"]),
    ("/model-groups", &["modelGroups"]),
    ("/settings", &["settings"]),
    ("/plugins", &["plugins"]),
    ("/proxy-pools", &["providers", "routes"]),
    ("/ai/pool", &[]),
];

const PROVIDER_DELETED: &[&str] = &["providers", "routes", "keys"];
fn mutation_domains(path: &str, method: &axum::http::Method) -> Option<&'static [&'static str]> {
    if method == axum::http::Method::DELETE
        && path
            .strip_prefix("/providers/")
            .is_some_and(|id| !id.contains('/'))
    {
        return Some(PROVIDER_DELETED);
    }
    if path == "/requests" && method == axum::http::Method::DELETE {
        return Some(crate::events::REQUESTS_CHANGED);
    }
    if path.starts_with("/keys/") && path.ends_with("/copy") {
        return None;
    }
    // Catalog jobs announce the committed change themselves, once, when they
    // have applied a catalog: starting, reading, joining or cancelling one
    // changes nothing an open console re-reads. The separate
    // /providers/{id}/model-sync setting still uses this middleware. A preview
    // only parses the archive; an install job announces its own commit.
    if path == "/models/metadata/sync"
        || path == "/plugins/install/preview"
        || (path == "/plugins/install" && method == axum::http::Method::POST)
        || (path.starts_with("/providers/") && path.ends_with("/models/sync"))
    {
        return None;
    }
    // The pool edit task publishes its own version even if the request is
    // cancelled. Creates and deletes still use the middleware.
    if path.starts_with("/ai/pool/")
        && (method == axum::http::Method::PUT || path.ends_with("/enabled"))
    {
        return None;
    }
    // A single group ID can also be the name of a probe or refresh action.
    let group_write = (method == axum::http::Method::PUT || method == axum::http::Method::DELETE)
        && path
            .strip_prefix("/groups/")
            .is_some_and(|id| !id.is_empty() && !id.contains('/'));
    if !group_write
        && (path.ends_with("/test")
            || path.ends_with("/probe")
            || path.ends_with("/context-probe")
            || path.ends_with("/refresh")
            || path.ends_with("/fingerprint"))
    {
        return None;
    }
    MUTATION_DOMAINS.iter().find_map(|(prefix, domains)| {
        (path == *prefix
            || path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/')))
        .then_some(*domains)
    })
}

/// Announces the workspace domains a successful management mutation invalidated.
async fn publish_mutation(
    State(state): State<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    let method = request.method().clone();
    let raw = request.uri().path().to_string();
    let response = next.run(request).await;
    // As in `auth`, the router may or may not have stripped the nest prefix.
    let path = raw.strip_prefix("/api/v1").unwrap_or(&raw);
    if method != axum::http::Method::GET
        && response.status().is_success()
        && let Some(domains) = mutation_domains(path, &method)
    {
        state.store.notify_replicas().await;
        // An entry with no console domain (the AI service pool) changes
        // nothing an open console re-reads; an empty list would mean
        // "refresh everything".
        if !domains.is_empty() {
            state.events.publish(domains);
        }
    }
    response
}

/// Server-Sent Events stream of workspace change hints (`{domains:[...]}`).
/// An empty `domains` list means "refresh everything"; it is also sent when a
/// subscriber lags behind the broadcast channel. Keep-alive comments hold the
/// connection through idle proxies.
async fn events(
    State(state): State<AppState>,
) -> Sse<impl futures_util::Stream<Item = Result<Event, Infallible>>> {
    let mut receiver = state.events.subscribe();
    let stream = async_stream::stream! {
        let mut keep_alive = tokio::time::interval(std::time::Duration::from_secs(15));
        keep_alive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the interval's immediate first tick so a quiet stream waits a
        // full 15 seconds before its first keep-alive.
        keep_alive.tick().await;
        loop {
            tokio::select! {
                received = receiver.recv() => match received {
                    Ok(domains) => {
                        yield Ok::<_, Infallible>(
                            Event::default().data(json!({"domains": domains}).to_string()),
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        yield Ok::<_, Infallible>(
                            Event::default().data(json!({"domains": []}).to_string()),
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                },
                _ = keep_alive.tick() => {
                    yield Ok::<_, Infallible>(Event::default().comment("keep-alive"));
                }
            }
        }
    };
    Sse::new(stream)
}

pub fn router(state: AppState) -> Router<AppState> {
    let protected = Router::new()
        .route("/providers", get(providers).post(create_provider))
        .route(
            "/database",
            get(crate::database_admin::database_status)
                .post(crate::database_admin::database_switch),
        )
        .route("/database/test", post(crate::database_admin::database_test))
        .route(
            "/backups",
            get(backup_status).put(backup_config).post(backup_create),
        )
        .route("/backups/recovery", post(backup_recovery_setup))
        .route("/backups/remotes", post(backup_remote_create))
        .route(
            "/backups/remotes/sftp-host-key",
            post(backup_remote_host_key),
        )
        .route(
            "/backups/remotes/{id}",
            put(backup_remote_update).delete(backup_remote_delete),
        )
        .route("/backups/remotes/{id}/enabled", post(backup_remote_enabled))
        .route("/backups/{id}/verify", post(backup_verify))
        .route("/backups/{id}/restore-check", post(backup_restore_check))
        .route(
            "/backups/{id}/check",
            axum::routing::delete(backup_check_cancel),
        )
        .route("/backups/{id}/restore", post(backup_restore))
        .route("/backups/{id}/download", get(backup_download))
        .route("/backups/{id}", axum::routing::delete(backup_delete))
        .route(
            "/database/prepare",
            post(crate::database_admin::database_prepare),
        )
        .route("/events", get(events))
        .route("/providers/test", post(preview_provider_models))
        .route(
            "/providers/{id}",
            axum::routing::put(update_provider).delete(delete_provider),
        )
        .route("/routes/{id}", axum::routing::put(update_route))
        .route("/providers/{id}/test", post(test_provider))
        .route("/providers/{id}/probe", post(probe_provider))
        .route("/providers/{id}/fingerprint", post(fingerprint_provider))
        .route(
            "/providers/{id}/fingerprint/history",
            get(fingerprint_history),
        )
        .route(
            "/providers/{id}/context-probe",
            post(start_context_probe)
                .get(context_probe_job)
                .delete(cancel_context_probe),
        )
        .route(
            "/providers/{id}/model-sync",
            axum::routing::put(set_provider_model_sync),
        )
        .route(
            "/providers/{id}/monitor",
            axum::routing::put(set_provider_monitor),
        )
        .route("/providers/monitor/history", get(provider_monitor_history))
        .route(
            "/providers/{id}/models/sync",
            post(sync_provider_models)
                .get(provider_model_sync_job)
                .delete(cancel_provider_model_sync),
        )
        .route("/routes/{id}/test", post(test_route))
        .route(
            "/providers/{id}/keys",
            get(list_provider_keys).post(add_key),
        )
        .route(
            "/providers/{id}/keys/{key_id}",
            axum::routing::delete(delete_provider_key),
        )
        .route(
            "/providers/{id}/keys/{key_id}/models",
            axum::routing::put(update_provider_key_models),
        )
        .route("/providers/{id}/enabled", post(provider_enabled))
        .route("/routes/{id}/enabled", post(route_enabled))
        .route("/routes/{id}", axum::routing::delete(delete_route))
        .route("/models/pricing", post(set_price))
        .route("/models/catalog", get(model_catalog))
        .route("/models/metadata/sources", get(model_sources))
        .route(
            "/models/metadata/sync",
            post(sync_model_metadata)
                .get(metadata_sync_job)
                .delete(cancel_metadata_sync),
        )
        .route(
            "/routes",
            get(routes).post(create_route).delete(delete_all_routes),
        )
        .route("/keys", get(keys).post(create_key))
        .route("/keys/{id}/copy", post(crate::totp::copy))
        .route("/auth/totp", get(crate::totp::status))
        .route("/auth/totp/start", post(crate::totp::start))
        .route("/auth/totp/confirm", post(crate::totp::confirm))
        .route(
            "/keys/{id}",
            axum::routing::put(update_key).delete(delete_key),
        )
        .route("/keys/usage", get(key_usage))
        .route("/keys/{id}/revoke", post(revoke_key))
        .route("/keys/{id}/policy", post(set_policy))
        .route("/keys/{id}/enabled", post(client_key_enabled))
        .route("/groups", get(groups).post(set_group))
        .route(
            "/groups/{id}",
            axum::routing::put(update_group).delete(delete_group),
        )
        .route("/model-groups", get(model_groups).post(create_model_group))
        .route(
            "/model-groups/{id}",
            axum::routing::put(update_model_group).delete(delete_model_group),
        )
        .route("/settings", get(settings).post(update_settings))
        .route("/privacy/dry-run", post(privacy_dry_run))
        .route("/site", get(site_status).put(site_promote))
        .route("/site/pair", post(site_pair))
        .route("/site/sync", get(site_sync_job).post(site_sync))
        .route("/site/pairings", post(site_pairing_create))
        .route(
            "/site/pairings/{id}",
            axum::routing::delete(site_pairing_delete),
        )
        .route("/analytics", get(analytics))
        .route("/analytics/activity", get(analytics_activity))
        .route("/usage", get(usage))
        .route("/usage/series", get(usage_series))
        .route("/usage/live", get(usage_live))
        .route("/usage/routing", get(usage_routing))
        .route("/traffic", get(traffic))
        .route("/traffic/live", get(traffic_live))
        .route("/audit", get(audit))
        .route("/audit/tools", get(audit_tools))
        .route("/requests", get(requests).delete(clear_requests))
        .route("/requests/live", get(requests_live))
        .route("/requests/clear", get(request_clear_job))
        .route("/requests/{id}", get(request_record))
        .route("/requests/{id}/attempts", get(attempts))
        .route("/requests/{id}/bodies", get(request_bodies))
        .route("/plugins", get(list_plugins))
        .route("/plugins/install/preview", post(preview_plugin))
        .route(
            "/plugins/install",
            post(install_plugin).get(plugin_install_status),
        )
        .route("/plugins/{id}/enabled", post(set_plugin_enabled))
        .route(
            "/plugins/{id}/config",
            axum::routing::put(set_plugin_config),
        )
        .route("/plugins/{id}", axum::routing::delete(delete_plugin))
        .route("/plugins/{id}/ui-bundle", get(plugin_ui_bundle))
        .route("/plugins/{id}/rpc/{*path}", post(plugin_rpc))
        .route("/proxy-pools", get(proxy_pools).post(create_proxy_pool))
        .route(
            "/proxy-pools/{id}",
            axum::routing::put(update_proxy_pool).delete(delete_proxy_pool),
        )
        .route("/proxy-pools/{id}/enabled", post(set_proxy_pool_enabled))
        .route(
            "/proxy-pools/{id}/entries",
            get(proxy_entries).post(add_proxy_entry),
        )
        .route(
            "/proxy-pools/{id}/entries/import",
            post(import_proxy_entries),
        )
        .route(
            "/proxy-pools/{id}/entries/{entry_id}",
            axum::routing::put(update_proxy_entry).delete(delete_proxy_entry),
        )
        .route("/proxy-pools/{id}/health", get(proxy_pool_health))
        .route("/proxy-pools/tunnel", get(proxy_tunnel_status))
        .route(
            "/proxy-pools/{id}/subscriptions",
            get(proxy_subscriptions).post(create_proxy_subscription),
        )
        .route(
            "/proxy-pools/{id}/subscriptions/{subscription_id}",
            axum::routing::put(update_proxy_subscription).delete(delete_proxy_subscription),
        )
        .route(
            "/proxy-pools/{id}/subscriptions/{subscription_id}/refresh",
            post(refresh_proxy_subscription)
                .get(proxy_subscription_refresh_job)
                .delete(cancel_proxy_subscription_refresh),
        )
        .route("/update/check", get(crate::self_update::check_update))
        .route("/update/status", get(crate::self_update::update_status))
        .route("/update/hint", get(crate::self_update::update_hint))
        .route(
            "/update/mirrors/probe",
            post(crate::self_update::update_mirrors_probe),
        )
        .route("/update", post(crate::self_update::apply_update))
        .route("/users", get(users).post(create_user))
        .route("/users/{id}/role", post(set_user_role))
        .route("/users/{id}/password", post(reset_user_password))
        .route("/users/{id}", axum::routing::delete(delete_user))
        .merge(crate::webauthn::protected_routes())
        .merge(crate::ai::routes())
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            publish_mutation,
        ))
        .route_layer(middleware::from_fn_with_state(state.clone(), auth));
    Router::new()
        .route("/auth/status", get(status))
        .route("/auth/bootstrap", post(bootstrap))
        .route(
            "/replica/manifest",
            get(crate::replication::replica_manifest_handler),
        )
        .route(
            "/replica/snapshot",
            get(crate::replication::replica_snapshot_handler),
        )
        .route(
            "/replica/requests",
            post(crate::replication::replica_requests_handler),
        )
        .route("/auth/login", post(login))
        .route(
            "/database-transition/{id}",
            get(crate::database_admin::database_transition_status),
        )
        .route("/backups/import/begin", post(backup_import_begin))
        .route("/backups/import/chunk", post(backup_import_chunk))
        .route("/backups/import/finish", post(backup_import_finish))
        .route("/backups/import/{import_id}", get(backup_import_status))
        .route(
            "/backups/import/abort",
            axum::routing::delete(backup_import_abort),
        )
        .route("/backups/restore/{id}", get(backup_restore_status))
        .route("/auth/logout", post(logout))
        .route("/auth/session", get(session))
        .route("/auth/key", get(crate::key_login::key_panel))
        .route("/auth/key/requests", get(crate::key_login::key_requests))
        .route("/auth/key/series", get(crate::key_login::key_series))
        .route("/version", get(crate::self_update::version))
        .route(
            "/auth/passkey/login/options",
            post(crate::webauthn::login_options),
        )
        .route(
            "/auth/passkey/login/finish",
            post(crate::webauthn::login_finish),
        )
        .layer(middleware::from_fn(public_origin))
        .merge(protected)
}

async fn proxy_pools(State(state): State<AppState>) -> Response {
    match state.store.proxy_pools().await {
        Ok(pools) => Json(json!(pools)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn create_proxy_pool(
    State(state): State<AppState>,
    Json(input): Json<crate::proxy::PoolInput>,
) -> Response {
    match state
        .store
        .create_proxy_pool(&input.name, input.fail_threshold, input.cooldown_seconds)
        .await
    {
        Ok(pool) => Json(json!(pool)).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn update_proxy_pool(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<crate::proxy::PoolInput>,
) -> Response {
    match state
        .store
        .update_proxy_pool(
            id,
            &input.name,
            input.fail_threshold,
            input.cooldown_seconds,
        )
        .await
    {
        Ok(()) => Json(json!({"id":id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_proxy_pool(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    // The pool takes its subscriptions with it; their refresh jobs go too.
    let subscriptions = state
        .store
        .proxy_subscriptions(id)
        .await
        .unwrap_or_default();
    match state.store.delete_proxy_pool(id).await {
        Ok(()) => {
            for subscription in subscriptions {
                state.proxy_refresh_jobs.remove(subscription.id);
            }
            Json(json!({"id":id})).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn set_proxy_pool_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Enabled(enabled): Enabled,
) -> Response {
    match state.store.set_proxy_pool_enabled(id, enabled).await {
        Ok(()) => Json(json!({"id":id,"enabled":enabled})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn proxy_entries(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.proxy_entries(id).await {
        Ok(entries) => Json(json!(entries)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn add_proxy_entry(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<crate::proxy::EntryInput>,
) -> Response {
    match state
        .store
        .add_proxy_entry(
            id,
            &input.scheme,
            &input.host,
            input.port,
            &input.username,
            input.secret.as_deref(),
            &state.keys,
        )
        .await
    {
        Ok(mut entry) => {
            // EntryInput.enabled must be honored on CREATE too (the store
            // insert keeps the legacy always-enabled default for its callers).
            if !input.enabled {
                if let Err(message) = state
                    .store
                    .set_proxy_entry_enabled(id, entry.id, false)
                    .await
                {
                    return error(StatusCode::BAD_REQUEST, message);
                }
                entry.enabled = false;
            }
            Json(json!(entry)).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
/// Paste-import share links into a pool as static entries. Reuses the feed
/// parser; the response reports imported/skipped counts like a refresh.
async fn import_proxy_entries(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<crate::proxy::ImportInput>,
) -> Response {
    match state
        .store
        .import_proxy_nodes(id, &input.body, &state.keys)
        .await
    {
        Ok((imported, skipped)) => {
            Json(json!({"imported": imported, "skipped": skipped})).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn update_proxy_entry(
    State(state): State<AppState>,
    Path((id, entry_id)): Path<(i64, i64)>,
    Json(input): Json<crate::proxy::EntryInput>,
) -> Response {
    match state
        .store
        .update_proxy_entry(
            id,
            entry_id,
            &input.scheme,
            &input.host,
            input.port,
            &input.username,
            input.secret.as_deref(),
            input.enabled,
            &state.keys,
        )
        .await
    {
        Ok(()) => Json(json!({"id":entry_id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_proxy_entry(
    State(state): State<AppState>,
    Path((id, entry_id)): Path<(i64, i64)>,
) -> Response {
    match state.store.delete_proxy_entry(id, entry_id).await {
        Ok(()) => Json(json!({"id":entry_id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn proxy_pool_health(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.proxy_health(id).await {
        Ok(health) => Json(json!(health)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn proxy_tunnel_status(State(state): State<AppState>) -> Response {
    Json(json!(state.tunnels.status())).into_response()
}
async fn proxy_subscriptions(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.proxy_subscriptions(id).await {
        Ok(subscriptions) => Json(json!(subscriptions)).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn create_proxy_subscription(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<crate::proxy::SubscriptionInput>,
) -> Response {
    let Some(url) = input.url.as_deref().filter(|url| !url.trim().is_empty()) else {
        return error(StatusCode::BAD_REQUEST, "subscription url required");
    };
    match state
        .store
        .create_proxy_subscription(id, url, &input.format, input.refresh_seconds, input.enabled)
        .await
    {
        Ok(subscription) => Json(json!(subscription)).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn update_proxy_subscription(
    State(state): State<AppState>,
    Path((id, subscription_id)): Path<(i64, i64)>,
    Json(input): Json<crate::proxy::SubscriptionInput>,
) -> Response {
    match state
        .store
        .update_proxy_subscription(
            id,
            subscription_id,
            input.url.as_deref(),
            &input.format,
            input.refresh_seconds,
            input.enabled,
        )
        .await
    {
        Ok(()) => Json(json!({"id":subscription_id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn delete_proxy_subscription(
    State(state): State<AppState>,
    Path((id, subscription_id)): Path<(i64, i64)>,
) -> Response {
    match state
        .store
        .delete_proxy_subscription(id, subscription_id)
        .await
    {
        Ok(()) => {
            // The subscription is gone, so its refresh job must not stay
            // readable behind it.
            state.proxy_refresh_jobs.remove(subscription_id);
            Json(json!({"id":subscription_id})).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
/// Manual refresh as a job: fetch + merge in the background and answer at
/// once with its progress, which the console follows through the GET below.
/// A refresh already running for the subscription is returned instead of a
/// second one. The job publishes the pool domains once it merged nodes, as
/// the periodic sweep does.
async fn refresh_proxy_subscription(
    State(state): State<AppState>,
    Path((id, subscription_id)): Path<(i64, i64)>,
) -> Response {
    // Ownership first: a subscription id from another pool must never trigger
    // a fetch or a merge into this pool's entries.
    if let Err(message) = state.store.proxy_subscription(id, subscription_id).await {
        return error(StatusCode::NOT_FOUND, message);
    }
    let client = match crate::proxy_feed::feed_client() {
        Ok(client) => client,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let job = crate::proxy_refresh::start_refresh(&state, id, subscription_id, client);
    (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
}
/// The subscription's newest refresh job of this process, running or
/// finished; `null` when this process has not refreshed it.
async fn proxy_subscription_refresh_job(
    State(state): State<AppState>,
    Path((_, subscription_id)): Path<(i64, i64)>,
) -> Response {
    match state.proxy_refresh_jobs.get(subscription_id) {
        Some(job) => Json(job.snapshot()).into_response(),
        None => Json(Value::Null).into_response(),
    }
}
/// Cancels the subscription's running refresh job: a download still pending
/// ends at once and no nodes are merged.
async fn cancel_proxy_subscription_refresh(
    State(state): State<AppState>,
    Path((_, subscription_id)): Path<(i64, i64)>,
) -> Response {
    match state.proxy_refresh_jobs.get(subscription_id) {
        Some(job) if job.try_cancel() => {
            (StatusCode::ACCEPTED, Json(job.snapshot())).into_response()
        }
        Some(job) if job.is_running() => error(
            StatusCode::CONFLICT,
            "proxy subscription refresh is already merging",
        ),
        _ => error(
            StatusCode::CONFLICT,
            "no proxy subscription refresh in progress",
        ),
    }
}

#[cfg(test)]
mod proxy_refresh_tests {
    use super::*;
    use crate::job_test::{bounded, source};
    use crate::proxy_refresh::{CANCELLED, start_refresh};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_before_or_during_subscription_merge() {
        const NODE: &str = "http://192.0.2.1:8080";
        let dir = tempfile::tempdir().unwrap();
        let state = crate::job_test::state(dir.path()).await;
        let store = &state.store;
        let pool = store.create_proxy_pool("manual", 3, 60).await.unwrap().id;
        let (url, mut downloads) = source().await;
        let id = store
            .create_proxy_subscription(pool, &url, "raw", 600, true)
            .await
            .unwrap()
            .id;
        let cancel = || cancel_proxy_subscription_refresh(State(state.clone()), Path((pool, id)));
        let mut events = state.events.subscribe();

        for (body, early, expected) in [
            (NODE, true, "cancelled"),
            ("", true, "cancelled"),
            ("", false, "failed"),
            (NODE, false, "done"),
        ] {
            let job = start_refresh(&state, pool, id, state.http());
            let (ready, release) = if early {
                job.before_merge.arm()
            } else {
                job.merging.arm()
            };
            bounded(downloads.recv()).await.unwrap().send(body).unwrap();
            bounded(ready).await.unwrap();
            if early {
                assert_eq!(job.snapshot().phase, "parsing");
                assert_eq!(cancel().await.status(), StatusCode::ACCEPTED);
                assert_eq!(cancel().await.status(), StatusCode::ACCEPTED);
            } else {
                assert_eq!(job.snapshot().phase, "merging");
                assert_eq!(cancel().await.status(), StatusCode::CONFLICT);
                assert!(!job.is_cancelled());
            }
            release.send(()).unwrap();
            let snapshot = bounded(async {
                loop {
                    let snapshot = job.snapshot();
                    if !matches!(snapshot.phase, "parsing" | "merging") {
                        break snapshot;
                    }
                    assert!(snapshot.result.is_none() && snapshot.error.is_none());
                    tokio::task::yield_now().await;
                }
            })
            .await;
            assert_eq!(snapshot.phase, expected);
            assert_eq!(cancel().await.status(), StatusCode::CONFLICT);
            let saved = store.proxy_subscription(pool, id).await.unwrap();
            let entries = store.proxy_entries(pool).await.unwrap();
            if early {
                assert_eq!(snapshot.error.as_deref(), Some(CANCELLED));
                assert!(saved.last_refreshed_at.is_none() && saved.last_error.is_empty());
            } else if expected == "failed" {
                assert!(!saved.last_error.is_empty());
                assert_eq!(snapshot.error.as_deref(), Some(saved.last_error.as_str()));
            } else {
                assert_eq!(snapshot.result.as_ref().unwrap().last_imported, 1);
                assert!(snapshot.error.is_none());
                assert_eq!(
                    bounded(events.recv()).await.unwrap(),
                    ["providers", "routes"]
                );
            }
            assert_eq!(snapshot.result.is_some(), expected == "done");
            assert_eq!(entries.len(), usize::from(expected == "done"));
            assert!(events.try_recv().is_err());
        }
    }
}

#[cfg(test)]
mod metadata_sync_tests {
    use super::*;
    use crate::job_test::{bounded, source};
    use crate::metadata_sync::{MetadataSyncJob, MetadataSyncSnapshot, start_sync};

    const CATALOG: &str = r#"{"data":[{"id":"sample-model"}]}"#;

    async fn cancel(state: &AppState) -> StatusCode {
        cancel_metadata_sync(State(state.clone())).await.status()
    }

    async fn terminal(job: &MetadataSyncJob) -> MetadataSyncSnapshot {
        bounded(async {
            loop {
                let snapshot = job.snapshot();
                match snapshot.phase {
                    "fetching" | "writing" => {
                        assert!(snapshot.result.is_none() && snapshot.error.is_none());
                        tokio::task::yield_now().await;
                    }
                    "done" => {
                        assert!(snapshot.result.is_some() && snapshot.error.is_none());
                        return snapshot;
                    }
                    _ => {
                        assert!(snapshot.result.is_none() && snapshot.error.is_some());
                        return snapshot;
                    }
                }
            }
        })
        .await
    }

    #[tokio::test]
    async fn cancel_before_write() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = crate::job_test::state(dir.path()).await;
        let (url, mut requests) = source().await;
        state.metadata_source = url;
        let mut events = state.events.subscribe();
        let job = start_sync(&state);
        let (ready, release) = job.before_write.arm();
        bounded(requests.recv())
            .await
            .unwrap()
            .send(CATALOG)
            .unwrap();
        bounded(ready).await.unwrap();
        assert_eq!(cancel(&state).await, StatusCode::ACCEPTED);
        assert_eq!(cancel(&state).await, StatusCode::ACCEPTED);
        release.send(()).unwrap();
        assert_eq!(terminal(&job).await.phase, "cancelled");
        assert_eq!(cancel(&state).await, StatusCode::CONFLICT);
        assert!(state.store.model_metadata().await.unwrap().is_empty());
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn commit_beats_late_cancel() {
        for (fail_write, fail_refresh) in [(false, false), (true, false), (false, true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut state = crate::job_test::state(dir.path()).await;
            let (url, mut requests) = source().await;
            state.metadata_source = url;
            let mut events = state.events.subscribe();
            let job = start_sync(&state);
            let (writing, write) = job.writing.arm();
            let (committed, refresh) = job.committed.arm();
            bounded(requests.recv())
                .await
                .unwrap()
                .send(CATALOG)
                .unwrap();
            bounded(writing).await.unwrap();
            assert_eq!(job.snapshot().phase, "writing");
            assert_eq!(cancel(&state).await, StatusCode::CONFLICT);
            assert!(!job.is_cancelled());
            if fail_write {
                state.store.pool.raw().close().await;
            }
            write.send(()).unwrap();
            if !fail_write {
                bounded(committed).await.unwrap();
                assert_eq!(state.store.model_metadata().await.unwrap().len(), 1);
                assert_eq!(cancel(&state).await, StatusCode::CONFLICT);
                assert!(!job.is_cancelled());
                assert!(events.try_recv().is_err());
                if fail_refresh {
                    state.store.pool.raw().close().await;
                }
                refresh.send(()).unwrap();
            }
            let snapshot = terminal(&job).await;
            if fail_write || fail_refresh {
                assert_eq!(snapshot.phase, "failed");
                if fail_refresh {
                    assert!(snapshot.error.unwrap().contains("configuration saved"));
                }
            } else {
                assert_eq!(snapshot.phase, "done");
                assert_eq!(snapshot.result.unwrap()["count"], 1);
            }
            assert_eq!(cancel(&state).await, StatusCode::CONFLICT);
            if !fail_write {
                assert_eq!(
                    bounded(events.recv()).await.unwrap(),
                    ["providers", "routes"]
                );
            }
            assert!(events.try_recv().is_err());
        }
    }
}

#[cfg(test)]
mod all_time_tests {
    use super::*;
    use crate::analytics_cache::AllTimeCache;
    use futures_util::FutureExt;
    use std::time::Duration;

    fn cancel_refresh(cache: &AllTimeCache) {
        let refresh =
            all_time_aggregate(cache, "k".into(), (None, None), None, std::future::pending);
        // Poll through the claim, then drop the pending computation.
        assert!(refresh.now_or_never().is_none());
    }

    async fn assert_retry_is_cached(cache: &AllTimeCache) {
        let read = |requests| {
            all_time_aggregate(cache, "k".into(), (None, None), None, move || async move {
                Ok(json!({"requests": requests}))
            })
        };
        assert_eq!(read(1).await.unwrap(), json!({"requests": 1}));
        assert_eq!(cache.fresh("k"), Some(json!({"requests": 1})));
        assert_eq!(read(2).await.unwrap(), json!({"requests": 1}));
    }

    #[tokio::test]
    async fn cancelled_cold_refresh_allows_retry() {
        let cache = AllTimeCache::default();
        cancel_refresh(&cache);
        assert_retry_is_cached(&cache).await;
    }

    #[tokio::test]
    async fn cancelled_stale_refresh_keeps_value_and_allows_retry() {
        let ttl = Duration::from_millis(100);
        let cache = AllTimeCache::shared(ttl);
        cache.store("k", json!({"requests": 0}));
        tokio::time::sleep(ttl).await;
        cancel_refresh(&cache);
        assert_eq!(cache.stale("k"), Some(json!({"requests": 0})));
        assert_retry_is_cached(&cache).await;
    }

    #[tokio::test]
    async fn panicking_refresh_allows_retry() {
        let cache = AllTimeCache::default();
        // Catch the panic at the task boundary: a watch wait borrows its
        // receiver mutably and is not UnwindSafe.
        let owner = cache.clone();
        let refresh = tokio::spawn(async move {
            all_time_aggregate(&owner, "k".into(), (None, None), None, || async {
                panic!("computation failed")
            })
            .await
        });
        assert!(refresh.await.unwrap_err().is_panic());
        assert_retry_is_cached(&cache).await;
    }

    #[tokio::test]
    async fn cold_readers_share_one_computation() {
        let cache = AllTimeCache::default();
        let calls = std::cell::Cell::new(0);
        let read = || {
            all_time_aggregate(&cache, "k".into(), (None, None), None, || async {
                calls.set(calls.get() + 1);
                tokio::task::yield_now().await;
                Ok(json!({"requests": 1}))
            })
        };
        let (first, second) = tokio::join!(read(), read());
        assert_eq!(first.unwrap(), json!({"requests": 1}));
        assert_eq!(second.unwrap(), json!({"requests": 1}));
        assert_eq!(calls.get(), 1);
    }

    #[tokio::test]
    async fn waiting_readers_retry_after_cancellation_or_error_without_blocking_other_keys() {
        for cancel in [true, false] {
            let cache = AllTimeCache::default();
            let (finish, wait) = tokio::sync::oneshot::channel::<()>();
            let mut first = Box::pin(all_time_aggregate(
                &cache,
                "k".into(),
                (None, None),
                None,
                || async {
                    wait.await.unwrap();
                    Err("query failed".into())
                },
            ));
            assert!(first.as_mut().now_or_never().is_none());
            let read = |key: &str| {
                all_time_aggregate(&cache, key.into(), (None, None), None, || async {
                    Ok(json!({"requests": 2}))
                })
            };
            let mut second = std::pin::pin!(read("k"));
            assert!(second.as_mut().now_or_never().is_none());
            assert_eq!(
                read("other").now_or_never().unwrap().unwrap()["requests"],
                2
            );
            if cancel {
                drop(first);
            } else {
                finish.send(()).unwrap();
                assert_eq!(first.await.unwrap_err(), "query failed");
            }
            assert_eq!(second.await.unwrap()["requests"], 2);
            assert_eq!(cache.fresh("k").unwrap()["requests"], 2);
        }
    }

    #[tokio::test]
    async fn stale_readers_do_not_wait_and_a_failed_refresh_keeps_the_old_value() {
        let ttl = Duration::from_millis(100);
        let cache = AllTimeCache::shared(ttl);
        cache.store("k", json!({"requests": 0}));
        tokio::time::sleep(ttl).await;
        let (finish, wait) = tokio::sync::oneshot::channel::<()>();
        let mut first = std::pin::pin!(all_time_aggregate(
            &cache,
            "k".into(),
            (None, None),
            None,
            || async {
                wait.await.unwrap();
                Err("query failed".into())
            }
        ));
        assert!(first.as_mut().now_or_never().is_none());
        let second = all_time_aggregate(&cache, "k".into(), (None, None), None, || async {
            panic!("a stale reader must not recompute")
        });
        assert_eq!(second.now_or_never().unwrap().unwrap()["requests"], 0);
        finish.send(()).unwrap();
        assert_eq!(first.await.unwrap_err(), "query failed");
        assert_eq!(cache.stale("k").unwrap()["requests"], 0);
        assert_retry_is_cached(&cache).await;
    }

    #[tokio::test]
    async fn disabled_cache_never_serves_stale_during_a_concurrent_read() {
        let cache = AllTimeCache::disabled();
        cache.store("k", json!({"requests": 1}));
        let mut first = std::pin::pin!(all_time_aggregate(
            &cache,
            "k".into(),
            (None, None),
            None,
            std::future::pending
        ));
        assert!(first.as_mut().now_or_never().is_none());
        let second = all_time_aggregate(&cache, "k".into(), (None, None), None, || async {
            Ok(json!({"requests": 2}))
        });
        assert_eq!(second.now_or_never().unwrap().unwrap()["requests"], 2);
    }

    #[tokio::test]
    async fn concurrent_all_time_usage_returns_objects_on_a_cold_cache() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("usage.db"))
            .await
            .unwrap();
        let mut state = AppState::for_testing(store.clone()).await;
        state.all_time_cache = Default::default();
        let key = store
            .create_client_key(UpsertClientKey {
                name: "usage".into(),
                models: vec!["*".into()],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap();
        let id = store
            .begin_request(key.id, crate::ProviderProtocol::OpenAI, "demo")
            .await
            .unwrap();
        store
            .finish_request(&id, "success", 1, 1, 10)
            .await
            .unwrap();

        // Hold every connection until both handlers have polled once. The
        // first cannot finish its query before the second checks the cache.
        let pool = store.pool.raw();
        let mut held = Vec::new();
        for _ in 0..pool.options().get_max_connections() {
            held.push(pool.acquire().await.unwrap());
        }
        let read = || {
            let query = [
                ("period".into(), "all".into()),
                ("group_by".into(), "key".into()),
            ];
            usage(State(state.clone()), Query(query.into()))
        };
        let (first, second, ()) = tokio::join!(biased; read(), read(), async { drop(held) });
        for response in [first, second, read().await] {
            assert_eq!(response.status(), StatusCode::OK);
            let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            let value: Value = serde_json::from_slice(&body).unwrap();
            assert!(value.is_object(), "{value}");
            assert_eq!(value["totals"]["requests"], 1);
        }
    }
}

#[cfg(test)]
mod backup_download_tests {
    use super::backup_download_stream;
    use futures_util::{StreamExt, TryStreamExt};
    use std::{
        io,
        pin::Pin,
        task::{Context, Poll},
    };
    use tokio::io::{AsyncRead, AsyncReadExt, ReadBuf};

    struct ReadFailure;

    impl AsyncRead for ReadFailure {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::other("read failed")))
        }
    }

    #[tokio::test]
    async fn download_reports_a_read_error_once_after_the_first_chunk() {
        let reader = b"first".as_slice().chain(ReadFailure);
        let stream = backup_download_stream(reader);
        tokio::pin!(stream);
        assert_eq!(stream.next().await.unwrap().unwrap(), &b"first"[..]);
        assert!(matches!(stream.next().await, Some(Err(_))));
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn empty_download_ends_without_a_chunk() {
        let stream = backup_download_stream(b"".as_slice());
        tokio::pin!(stream);
        assert!(stream.next().await.is_none());
    }

    #[tokio::test]
    async fn download_delivers_all_bytes_across_chunks() {
        let data = vec![42; 64 * 1024 + 1];
        let chunks = backup_download_stream(data.as_slice())
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        assert_eq!(chunks.concat(), data);
    }
}

#[cfg(test)]
mod login_limit_tests {
    use super::*;

    #[tokio::test]
    async fn login_waits_for_a_verification_slot_instead_of_rejecting() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("login-busy.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store).await;
        let mut permits = Vec::new();
        for _ in 0..4 {
            permits.push(
                state
                    .password_login_limiter
                    .verifications
                    .clone()
                    .acquire_owned()
                    .await
                    .unwrap(),
            );
        }
        let state_for_login = state.clone();
        let login = tokio::spawn(async move {
            super::login(
                State(state_for_login),
                axum::extract::ConnectInfo("192.0.2.10:1234".parse().unwrap()),
                HeaderMap::new(),
                Json(Credentials {
                    username: "admin".into(),
                    password: "incorrect-pass".into(),
                }),
            )
            .await
        });
        tokio::task::yield_now().await;
        assert!(
            !login.is_finished(),
            "saturated verification workers should queue"
        );
        drop(permits);
        let response = tokio::time::timeout(std::time::Duration::from_secs(2), login)
            .await
            .expect("queued login should resume when a worker is available")
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn successful_logins_do_not_consume_the_failure_rate_limit() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("login-success.db"))
            .await
            .unwrap();
        store
            .create_user("admin", "correct-pass", crate::store::UserRole::Admin)
            .await
            .unwrap();
        let state = AppState::for_testing(store).await;
        let login_once = |state: AppState| async move {
            super::login(
                State(state),
                axum::extract::ConnectInfo("192.0.2.10:1234".parse().unwrap()),
                HeaderMap::new(),
                Json(Credentials {
                    username: "admin".into(),
                    password: "correct-pass".into(),
                }),
            )
            .await
        };
        let (first, second, third) = tokio::join!(
            login_once(state.clone()),
            login_once(state.clone()),
            login_once(state.clone()),
        );
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(second.status(), StatusCode::OK);
        assert_eq!(third.status(), StatusCode::OK);
        for _ in 0..11 {
            let response = super::login(
                State(state.clone()),
                axum::extract::ConnectInfo("192.0.2.10:1234".parse().unwrap()),
                HeaderMap::new(),
                Json(Credentials {
                    username: "admin".into(),
                    password: "correct-pass".into(),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn failed_logins_still_exhaust_the_per_account_limit() {
        let directory = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&directory.path().join("login-failed.db"))
            .await
            .unwrap();
        store
            .create_user("admin", "correct-pass", crate::store::UserRole::Admin)
            .await
            .unwrap();
        let state = AppState::for_testing(store).await;
        for _ in 0..10 {
            let response = super::login(
                State(state.clone()),
                axum::extract::ConnectInfo("192.0.2.10:1234".parse().unwrap()),
                HeaderMap::new(),
                Json(Credentials {
                    username: "admin".into(),
                    password: "wrong-pass".into(),
                }),
            )
            .await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
        let limited = super::login(
            State(state),
            axum::extract::ConnectInfo("192.0.2.10:1234".parse().unwrap()),
            HeaderMap::new(),
            Json(Credentials {
                username: "admin".into(),
                password: "wrong-pass".into(),
            }),
        )
        .await;
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    }
}

#[cfg(test)]
mod configuration_tests {
    use super::*;

    async fn fixture() -> (tempfile::TempDir, AppState) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::Store::connect(&dir.path().join("config.db"))
            .await
            .unwrap();
        (dir, AppState::for_testing(store).await)
    }

    async fn provider(state: &AppState) -> i64 {
        state
            .store
            .create_provider(
                NewProvider {
                    name: "original".into(),
                    protocol: crate::ProviderProtocol::OpenAI,
                    endpoint: "https://original.test".into(),
                    models: vec!["original".into()],
                    plugin_id: None,
                    mode: "single".into(),
                    rewrite: Default::default(),
                },
                "first",
                &[],
                &state.keys,
            )
            .await
            .unwrap()
            .id
    }

    fn edit() -> Value {
        json!({"name":"edited", "protocol":"openai", "endpoint":"https://edited.test",
               "models":["edited"], "secret":""})
    }

    async fn save(state: &AppState, id: i64, body: Value) -> Response {
        update_provider(
            State(state.clone()),
            Path(id),
            Json(serde_json::from_value(body).unwrap()),
        )
        .await
    }

    // A separate writer commits between the first two reader checkouts. With a
    // single read transaction the second checkout belongs to the next request.
    async fn edit_after_first_read(state: &mut AppState) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let writer = state.store.pool.clone();
        let raw = state.store.pool.raw();
        let checkouts = AtomicUsize::new(0);
        let pool = raw
            .options()
            .clone()
            .max_connections(1)
            .before_acquire(move |_, _| {
                let edit = checkouts.fetch_add(1, Ordering::Relaxed) == 1;
                let writer = writer.clone();
                Box::pin(async move {
                    if edit {
                        let mut tx = writer.begin().await?;
                        for sql in [
                            "UPDATE providers SET name = 'edited', endpoint = 'https://edited.test'",
                            "UPDATE provider_models SET model = 'edited'",
                            "UPDATE provider_endpoints SET endpoint = 'https://edited.test'",
                            "UPDATE provider_keys SET disabled = 1",
                            "INSERT INTO provider_monitor (provider_id, enabled) SELECT id, 1 FROM providers",
                            "INSERT INTO provider_model_sync (provider_id, enabled) SELECT id, 1 FROM providers",
                            "INSERT OR REPLACE INTO workspace_settings (key, value) VALUES ('log_bodies', 'true')",
                        ] {
                            sqlx::query(sql).execute(&mut tx).await?;
                        }
                        tx.commit().await?;
                    }
                    Ok(true)
                })
            })
            .connect_with((*raw.connect_options()).clone())
            .await
            .unwrap();
        state.store.pool = crate::database::DatabasePool::new(pool, state.store.pool.kind());
    }

    #[tokio::test]
    async fn provider_list_never_mixes_commits() {
        let (_dir, mut state) = fixture().await;
        provider(&state).await;
        edit_after_first_read(&mut state).await;
        for (name, count) in [("original", 1), ("edited", 0)] {
            let session = AdminSession {
                username: "test".into(),
                role: UserRole::Admin,
            };
            let response = providers(State(state.clone()), Extension(session)).await;
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 8192)
                .await
                .unwrap();
            let list: Value = serde_json::from_slice(&bytes).unwrap();
            let row = &list[0];
            assert_eq!(row["name"], name);
            assert_eq!(row["models"], json!([name]));
            assert_eq!(row["endpoint"], row["endpoints"][0]["endpoint"]);
            assert_eq!(row["key_count"], count);
            assert_eq!(row["keys"].as_array().unwrap().len(), count);
            assert_eq!(row["monitor"]["enabled"], name == "edited");
            assert_eq!(row["auto_sync_models"], name == "edited");
        }
    }

    #[tokio::test]
    async fn runtime_snapshot_never_mixes_commits() {
        let (_dir, mut state) = fixture().await;
        let id = provider(&state).await;
        edit_after_first_read(&mut state).await;
        for name in ["original", "edited"] {
            state.snapshots.refresh(&state.store).await.unwrap();
            let snapshot = state.snapshots.get();
            let row = &snapshot.providers[0];
            assert_eq!(row.name, name);
            assert_eq!(row.models, [name]);
            assert_eq!(snapshot.log_bodies, name == "edited");
            assert_eq!(
                snapshot.provider_monitors.contains_key(&id),
                name == "edited"
            );
        }
    }

    #[tokio::test]
    async fn failed_proxy_lookup_is_not_an_unknown_pool() {
        let (_dir, state) = fixture().await;
        let store = &state.store;
        let id = provider(&state).await;
        let mut body = edit();
        body["proxy_pool_id"] = json!(999999);
        let missing = save(&state, id, body.clone()).await;
        assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
        let pool = store.create_proxy_pool("test", 2, 10).await.unwrap();
        body["proxy_pool_id"] = json!(pool.id);
        body["name"] = json!("bound");
        assert_eq!(save(&state, id, body).await.status(), StatusCode::OK);
        // Break only the lookup's entry count, not the binding or provider reads.
        sqlx::query("ALTER TABLE proxy_entries RENAME TO unavailable")
            .execute(&store.pool)
            .await
            .unwrap();
        let mut explicit = edit();
        explicit["proxy_pool_id"] = json!(pool.id);
        for input in [edit(), explicit] {
            let response = save(&state, id, input).await;
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let bytes = axum::body::to_bytes(response.into_body(), 1024)
                .await
                .unwrap();
            let message = String::from_utf8_lossy(&bytes);
            assert!(!message.contains("proxy_entries"));
            assert!(!message.contains("not found"));
        }
        let unchanged = store.provider(id).await.unwrap();
        assert_eq!(unchanged.name, "bound");
        assert_eq!(unchanged.proxy_pool_id, Some(pool.id));
        let mut clear = edit();
        clear["proxy_pool_id"] = Value::Null;
        assert_eq!(save(&state, id, clear).await.status(), StatusCode::OK);
        assert_eq!(store.provider(id).await.unwrap().proxy_pool_id, None);
    }

    #[tokio::test]
    async fn policy_requires_a_key_that_is_not_being_deleted() {
        let (_dir, state) = fixture().await;
        let store = &state.store;
        let write = |id| set_policy(State(state.clone()), Path(id), Json(Default::default()));
        assert_eq!(write(999999).await.status(), StatusCode::NOT_FOUND);
        let id = store
            .create_client_key(UpsertClientKey {
                name: "policy".into(),
                models: vec![],
                token_limit: 0,
                max_amount_micros: 0,
                rpm: 0,
                tpm: 0,
                expires_at: None,
                secret: None,
            })
            .await
            .unwrap()
            .id;
        store.revoke_client_key(id).await.unwrap();
        assert_eq!(write(id).await.status(), StatusCode::OK);
        let invalid = crate::policy::ClientPolicy {
            model_groups: vec![999999],
            ..Default::default()
        };
        let response = set_policy(State(state.clone()), Path(id), Json(invalid)).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        sqlx::query("CREATE TRIGGER reject_policy BEFORE UPDATE ON client_key_policies BEGIN SELECT RAISE(FAIL, 'private detail'); END")
            .execute(&store.pool)
            .await
            .unwrap();
        let response = write(id).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("private detail"));
        assert!(store.begin_delete_client_key(id).await.unwrap());
        assert_eq!(write(id).await.status(), StatusCode::NOT_FOUND);
        assert!(store.finish_delete_client_key(id).await.unwrap());
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM client_key_policies")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn policy_read_failure_is_not_a_missing_key_or_invalid_policy() {
        let (_dir, state) = fixture().await;
        sqlx::query("ALTER TABLE client_keys RENAME TO unavailable")
            .execute(&state.store.pool)
            .await
            .unwrap();
        let response = set_policy(State(state), Path(1), Json(Default::default())).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&body).contains("client_keys"));
    }

    #[tokio::test]
    async fn lost_key_replacement_conflicts_and_rolls_back_the_whole_save() {
        let (_dir, state) = fixture().await;
        let store = &state.store;
        let id = provider(&state).await;
        let first = store.provider_keys(id).await.unwrap()[0].id;
        let second = store
            .add_provider_key(id, "second", None, None, &state.keys)
            .await
            .unwrap();
        // Simulate losing the second row after the bulk read, not before validation.
        sqlx::query(&format!(
            "CREATE TRIGGER lose_key AFTER UPDATE OF nonce ON provider_keys WHEN OLD.id = {first}
             BEGIN DELETE FROM provider_keys WHERE id = {second}; END"
        ))
        .execute(&store.pool)
        .await
        .unwrap();
        let mut body = edit();
        body["key_replacements"] = json!([
            {"key_id":first, "secret":"new-first"}, {"key_id":second, "secret":"new-second"}
        ]);
        let response = save(&state, id, body.clone()).await;
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let before = store.provider(id).await.unwrap();
        assert_eq!(before.name, "original");
        assert_eq!(before.endpoint, "https://original.test");
        assert_eq!(
            store.provider_endpoints(id).await.unwrap()[0].endpoint,
            before.endpoint
        );
        assert_eq!(before.models, ["original"]);
        assert_eq!(before.key_count, 2);
        let original = store
            .upstream_key_by_id(id, first, &state.keys)
            .await
            .unwrap();
        assert_eq!(original, "first");
        sqlx::query("DROP TRIGGER lose_key")
            .execute(&store.pool)
            .await
            .unwrap();
        assert_eq!(save(&state, id, body).await.status(), StatusCode::OK);
        let replaced = store
            .upstream_key_by_id(id, second, &state.keys)
            .await
            .unwrap();
        assert_eq!(replaced, "new-second");
    }
}

#[cfg(test)]
mod mutation_domain_tests {
    use super::mutation_domains;
    use axum::http::Method;

    #[test]
    fn group_ids_can_match_action_names() {
        let groups = Some(["groups"].as_slice());
        assert_eq!(mutation_domains("/groups", &Method::POST), groups);
        for method in [Method::PUT, Method::DELETE] {
            for id in [
                "test",
                "probe",
                "refresh",
                "fingerprint",
                "delete",
                "update",
                "create",
                "custom",
            ] {
                assert_eq!(mutation_domains(&format!("/groups/{id}"), &method), groups);
            }
            assert_eq!(mutation_domains("/groups/x/test", &method), None);
        }
        assert_eq!(mutation_domains("/groups/test", &Method::POST), None);
    }

    #[test]
    fn probe_and_refresh_actions_stay_silent() {
        for path in [
            "/providers/test",
            "/providers/7/test",
            "/providers/7/probe",
            "/providers/7/context-probe",
            "/providers/7/fingerprint",
            "/routes/7/test",
            "/keys/7/copy",
            "/models/metadata/sync",
            "/proxy-pools/7/subscriptions/8/refresh",
        ] {
            assert_eq!(mutation_domains(path, &Method::POST), None, "{path}");
        }
        for path in [
            "/models/metadata/sync",
            "/providers/7/context-probe",
            "/proxy-pools/7/subscriptions/8/refresh",
        ] {
            assert_eq!(mutation_domains(path, &Method::DELETE), None, "{path}");
        }
    }
}
