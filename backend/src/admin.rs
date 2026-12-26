use crate::store::{AdminSession, UserRole};
use crate::updates::ProviderUpdate;
use crate::{NewProvider, NewRoute, UpsertClientKey, server::AppState};
use axum::{
    Json, Router,
    body::Body,
    extract::{Extension, Path, Query, State},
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
    /// Ordered addresses with optional stable identities, also used for single mode.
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
        Ok(initialized) => Json(json!({"initialized":initialized})).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn bootstrap(State(state): State<AppState>, Json(input): Json<Bootstrap>) -> Response {
    match state
        .store
        .bootstrap(
            &input.username,
            &input.password,
            &input.token,
            &state.bootstrap_token,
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
                "can_edit":session.role.can_edit()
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
struct BackupRemoteInput {
    endpoint: String,
    bucket: String,
    region: String,
    access_key: String,
    secret_key: String,
    prefix: String,
}
fn admin_only(session: &AdminSession) -> Option<Response> {
    (session.role != UserRole::Admin)
        .then(|| error(StatusCode::FORBIDDEN, "administrator role required"))
}
async fn backup_status(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    Json(json!({"configured":crate::backup::recovery_configured(&state.data_directory),"config":crate::backup::config(&state.data_directory),"schedule":crate::backup::schedule_status(&state.data_directory),"remote":crate::backup::remote_status(&state.data_directory),"backups":crate::backup::list(&state.data_directory)})).into_response()
}
async fn backup_remote(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
    Json(input): Json<BackupRemoteInput>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    let remote = crate::backup::RemoteInput {
        endpoint: input.endpoint,
        bucket: input.bucket,
        region: input.region,
        access_key: input.access_key,
        secret_key: input.secret_key,
        prefix: input.prefix,
    };
    match crate::backup::save_remote(&state.data_directory, &state.keys, &remote) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
    }
}
async fn backup_remote_delete(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    if let Some(response) = admin_only(&session) {
        return response;
    }
    match crate::backup::clear_remote(&state.data_directory) {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => error(StatusCode::INTERNAL_SERVER_ERROR, e),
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
        crate::backup::blocking(move || {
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
    match crate::backup::create_backup(&state, input.include_bodies).await {
        Ok(record) => Json(record).into_response(),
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
    match crate::backup::verify_archive(&state.data_directory, &id, &input.recovery_password).await
    {
        Ok(record) => Json(record).into_response(),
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
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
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

/// Validates a backup for this gateway and starts restoring it.
///
/// Everything that can fail cheaply is checked before the gateway is
/// disturbed: the phrase, the snapshot's integrity and schema, and whether
/// this installation can adopt the backup's master key.
async fn start_restore(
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
            "a backup, restore or database transition is already in progress".to_string(),
        )
    })?;
    let snapshot = backups.join(format!(".{backup_id}.restore.db"));
    let _ = std::fs::remove_file(&snapshot);
    let metadata = crate::backup::decrypt_on_worker(&archive, &snapshot, recovery_password)
        .await
        .map_err(|message| (StatusCode::BAD_REQUEST, message))?;
    // A rejected restore leaves no decrypted snapshot behind.
    let rejected = |status: StatusCode, message: String| {
        let _ = std::fs::remove_file(&snapshot);
        (status, message)
    };
    if let Some(message) =
        crate::restore::restore_blockers(&state, &snapshot, metadata.master_key()).await
    {
        return Err(rejected(StatusCode::CONFLICT, message));
    }
    let record = crate::restore::begin_restore(&state.data_directory, backup_id)
        .map_err(|message| rejected(StatusCode::INTERNAL_SERVER_ERROR, message))?;
    let restore_id = record.id.clone();
    tokio::spawn(async move {
        let _ = crate::restore::run_restore(
            state,
            crate::database_admin::LiveRuntime,
            record,
            snapshot,
            metadata.master_key(),
            metadata.settings,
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
    if std::fs::create_dir_all(&dir).is_err() {
        return error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "backup directory unavailable",
        );
    }
    // An upload nothing has been written to for a day was abandoned; a live
    // one keeps its file, so two uploads no longer discard each other.
    const ABANDONED_UPLOAD: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let stale = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(".upload-") && name.ends_with(".part"))
        })
        .filter(|path| {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|idle| idle > ABANDONED_UPLOAD)
        })
        .collect::<Vec<_>>();
    for path in stale {
        let _ = std::fs::remove_file(path);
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
    if !part.is_file() {
        return error(StatusCode::NOT_FOUND, "backup upload not found");
    }
    let record =
        match crate::backup::import_archive(&state.data_directory, &part, &input.recovery_password)
            .await
        {
            Ok(record) => record,
            Err(message) => {
                let _ = std::fs::remove_file(&part);
                return error(StatusCode::BAD_REQUEST, message);
            }
        };
    if caller == ImportCaller::Recovery {
        return match start_restore(state.clone(), &record.id, &input.recovery_password).await {
            Ok(restore_id) => (
                StatusCode::ACCEPTED,
                Json(json!({"backup": record, "restore_id": restore_id, "phase": "draining"})),
            )
                .into_response(),
            Err((status, message)) => error(status, message),
        };
    }
    Json(json!({"backup": record})).into_response()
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
            Json(json!({"restore_id": restore_id, "phase": "draining"})),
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
    let stream = async_stream::stream! {
        use tokio::io::AsyncReadExt;
        let mut file = file;
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match file.read(&mut buffer).await {
                Ok(0) => break,
                Ok(n) => yield Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(&buffer[..n])),
                Err(_) => break,
            }
        }
    };
    (
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"sepia-backup.sepia\"",
            ),
        ],
        Body::from_stream(stream),
    )
        .into_response()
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
    match crate::backup::restore_preflight(&state, &id, &input.recovery_password).await {
        Ok(value) => Json(value).into_response(),
        Err(e) => error(StatusCode::BAD_REQUEST, e),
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
    let providers = match state.store.providers().await {
        Ok(providers) => providers,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let mut output = Vec::new();
    for provider in providers {
        let keys = match state.store.provider_keys(provider.id).await {
            Ok(keys) => keys,
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let mode = match state.store.provider_mode(provider.id).await {
            Ok(mode) => mode,
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let endpoints = match state.store.provider_endpoints(provider.id).await {
            Ok(endpoints) => endpoints,
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let sync = match state.store.provider_model_sync_state(provider.id).await {
            Ok(sync) => sync,
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let monitor = match state.store.provider_monitor(provider.id).await {
            Ok(monitor) => monitor,
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let headers = if session.role == UserRole::Admin {
            provider.rewrite.headers.clone()
        } else {
            crate::rewrite::redacted_headers(&provider.rewrite.headers)
        };
        output.push(json!({"id":provider.id,"name":provider.name,"protocol":provider.protocol,"endpoint":provider.endpoint,"models":provider.models,"key_count":provider.key_count,"group_id":provider.group_id,"enabled":provider.enabled,"plugin_id":provider.plugin_id,"proxy_pool_id":provider.proxy_pool_id,"auto_sync_models":sync.0,"model_sync_last_attempt_at":sync.1,"model_sync_last_error":sync.2,"model_sync_status":crate::model_sync::SyncStatus::parse(&sync.2),"mode":mode,"monitor":monitor,"headers":headers,"param_replace":provider.rewrite.param_replace,"prompt_replace":provider.rewrite.prompt_replace,"param_defaults":provider.rewrite.param_defaults,"keys":keys.iter().map(|key| json!({"id":key.id,"models":key.models,"endpoint_id":key.endpoint_id})).collect::<Vec<_>>(),"endpoints":endpoints.iter().map(|endpoint| json!({"id":endpoint.id,"endpoint":endpoint.endpoint,"keys":keys.iter().filter(|key| key.endpoint_id == Some(endpoint.id)).map(|key| json!({"id":key.id,"models":key.models})).collect::<Vec<_>>()})).collect::<Vec<_>>()}));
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

async fn sync_provider_models(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match crate::model_sync::sync_provider(&state, id).await {
        Ok(result) => Json(
            json!({"added_models":result.added_models,"removed_models":result.removed_models,"added_candidates":result.added_candidates,"removed_candidates":result.removed_candidates,"models":result.models,"key_errors":result.key_errors,"status":result.status}),
        )
        .into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}

async fn sync_model_metadata(State(state): State<AppState>) -> Response {
    match sync_model_metadata_value(&state).await {
        Ok(result) => Json(result).into_response(),
        Err((status, message)) => error(status, message),
    }
}
/// Multi-source model metadata sync shared by the console button and the MCP
/// `sync_model_metadata` tool. Returns the same summary; the error carries the
/// console's HTTP status.
pub(crate) async fn sync_model_metadata_value(
    state: &AppState,
) -> Result<serde_json::Value, (StatusCode, String)> {
    let source = state.metadata_source.clone();
    let client = state.http();
    // Fetch all configured sources concurrently. Every source is best-effort
    // on its own: the sync only fails when no source yields any model.
    // Metadata bodies are several MB; bound each fetch so a stalled source
    // cannot hold the request open indefinitely.
    let fetch = |url: String| {
        let client = client.clone();
        async move {
            let response = client
                .get(&url)
                .timeout(std::time::Duration::from_secs(60))
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| e.to_string())?;
            response
                .json::<serde_json::Value>()
                .await
                .map_err(|e| e.to_string())
        }
    };
    let primary = fetch(source.clone());
    let litellm = async {
        if state.litellm_source.is_empty() {
            None
        } else {
            Some(fetch(state.litellm_source.clone()).await)
        }
    };
    let openrouter = async {
        if state.openrouter_source.is_empty() {
            None
        } else {
            Some(fetch(state.openrouter_source.clone()).await)
        }
    };
    let (primary, litellm, openrouter) = tokio::join!(primary, litellm, openrouter);
    let mut warnings: Vec<String> = Vec::new();
    // Short labels for the stored/displayed source line; the full URLs stay
    // in `sources` for diagnostics. Custom overrides fall back to their host.
    let label = |url: &str, default: &str, name: &str| {
        if url == default {
            name.to_string()
        } else {
            reqwest::Url::parse(url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| url.to_string())
        }
    };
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
    if entries.is_empty() {
        return Err((
            StatusCode::BAD_GATEWAY,
            "no metadata source returned models".to_string(),
        ));
    }
    let source_label = labels.join(" + ");
    let prices_filled = match state
        .store
        .replace_catalog(&source_label, &entries, &snapshots)
        .await
    {
        Ok(filled) => filled,
        Err(message) => return Err((StatusCode::INTERNAL_SERVER_ERROR, message)),
    };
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
    let mut models: Vec<(String, serde_json::Value)> = Vec::new();
    for provider in &providers {
        let keys = state.store.provider_keys(provider.id).await?;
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
    let (endpoint, secret, secrets, key_models, extra_endpoints) = if unified
        || !endpoints.is_empty()
    {
        let mut entries = endpoints;
        for entry in &mut entries {
            entry.secrets = entry
                .secrets
                .iter()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .collect();
        }
        let entries: Vec<_> = entries
            .into_iter()
            .filter(|entry| !entry.endpoint.trim().is_empty() || (!unified && plugin_id.is_some()))
            .collect();
        if entries.is_empty() {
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
                crate::discovery::discover_models(&selection.client, &candidate, candidate_secret)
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

async fn refresh_runtime_after_write(
    state: &AppState,
    domains: &[&'static str],
) -> Option<Response> {
    if let Err(message) = state.snapshots.refresh(&state.store).await {
        eprintln!("management: runtime snapshot refresh failed: {message}");
        state.events.publish(domains);
        return Some(error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "configuration saved; runtime snapshot refresh failed; the gateway is still serving the previous runtime snapshot",
        ));
    }
    None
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
        .create_route_with_options(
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
            crate::store::RouteCreateOptions {
                enabled: input.enabled,
                strategy,
                weights: &weights,
                max_attempts: input.max_attempts.flatten(),
            },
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
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
    if let Some(pool_id) = proxy_pool_id
        && state
            .store
            .proxy_pool(pool_id)
            .await
            .unwrap_or(None)
            .is_none()
    {
        return error(StatusCode::BAD_REQUEST, "proxy pool not found");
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
        .update_route_with_max_attempts(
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
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
    match state
        .store
        .usage_series(period, group_by, from, to, key_id)
        .await
    {
        Ok(series) => Json(series).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
async fn delete_key(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.delete_client_key(id).await {
        Ok(true) => StatusCode::OK.into_response(),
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
        "provider",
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
                    provider: query.get("provider").map(String::as_str),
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
    if let Some(endpoint) = endpoint_override {
        provider.endpoint = endpoint;
    }
    if input.plugin_id.is_some() {
        provider.plugin_id = input.plugin_id;
    }
    if let Some(binding) = input.proxy_pool_id {
        provider.proxy_pool_id = binding;
    }
    if let Some(secret) = input.secret.filter(|secret| !secret.trim().is_empty()) {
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
async fn delete_provider(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    match state.store.delete_provider(id).await {
        Ok(true) => {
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
    match state.store.set_client_policy(id, &policy).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
    let retention_changed = input.contains_key("body_retention_days");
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
async fn analytics(
    State(state): State<AppState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let period = query.get("period").map(String::as_str).unwrap_or("30 days");
    let (from, to) = range_bounds(&query);
    let key_id = match key_scope(&state, &query).await {
        Ok(key_id) => key_id,
        Err(bad) => return key_scope_error(bad),
    };
    match state.store.analytics_for(period, from, to, key_id).await {
        Ok(analytics) => Json(analytics).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
    match state
        .store
        .usage_for(period, group_by, from, to, key_id)
        .await
    {
        Ok(usage) => Json(usage).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
async fn provider_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<serde_json::Value>,
) -> Response {
    let enabled = input
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    match state.store.set_provider_enabled(id, enabled).await {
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
async fn route_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<serde_json::Value>,
) -> Response {
    let enabled = input
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    match state.store.set_route_enabled(id, enabled).await {
        Ok(()) => {
            if let Some(response) = refresh_runtime_after_write(&state, &["routes"]).await {
                return response;
            }
            StatusCode::OK.into_response()
        }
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
    Json(input): Json<serde_json::Value>,
) -> Response {
    let enabled = input
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    match state.store.set_client_key_enabled(id, enabled).await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn clear_requests(State(state): State<AppState>) -> Response {
    match state.store.clear_requests().await {
        Ok(()) => StatusCode::OK.into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}
async fn list_plugins(
    State(state): State<AppState>,
    Extension(session): Extension<AdminSession>,
) -> Response {
    match plugin_list_value(&state, session.role == UserRole::Admin).await {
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
            json!({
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
            })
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
async fn install_plugin(
    State(state): State<AppState>,
    mut multipart: axum::extract::Multipart,
) -> Response {
    let mut package: Option<Vec<u8>> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("package") {
            match field.bytes().await {
                Ok(bytes) => package = Some(bytes.to_vec()),
                Err(message) => return error(StatusCode::BAD_REQUEST, message.to_string()),
            }
        }
    }
    let Some(package) = package else {
        return error(StatusCode::BAD_REQUEST, "package field required");
    };
    let parsed = match crate::plugin::parse_package(&package) {
        Ok(parsed) => parsed,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    if let Err(message) = state.plugins.read().await.validate_module(&parsed.wasm) {
        return error(StatusCode::BAD_REQUEST, message);
    }
    let existing = match state.store.plugin(&parsed.manifest.id).await {
        Ok(existing) => existing,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let now = chrono::Utc::now().to_rfc3339();
    let mut ui_bundle = serde_json::Map::new();
    for (path, bytes) in &parsed.ui {
        use base64::Engine;
        ui_bundle.insert(
            path.clone(),
            json!(base64::engine::general_purpose::STANDARD.encode(bytes)),
        );
    }
    let previous_version = existing.as_ref().map(|record| record.version.clone());
    let (record, replace) = match existing {
        Some(existing) => {
            let old = semver::Version::parse(&existing.version).ok();
            let new = semver::Version::parse(&parsed.manifest.version).ok();
            if let (Some(old), Some(new)) = (old, new)
                && new < old
            {
                return error(StatusCode::BAD_REQUEST, "downgrade not allowed");
            }
            let mut record = existing.clone();
            record.name = parsed.manifest.name.clone();
            record.version = parsed.manifest.version.clone();
            record.manifest = parsed.manifest.clone();
            record.wasm = parsed.wasm.clone();
            record.ui_bundle = Value::Object(ui_bundle);
            record.sha256 = parsed.sha256.clone();
            record.updated_at = now.clone();
            record.status = if record.enabled {
                "enabled"
            } else {
                "disabled"
            }
            .into();
            (record, true)
        }
        None => (
            crate::store::PluginRecord {
                id: parsed.manifest.id.clone(),
                name: parsed.manifest.name.clone(),
                version: parsed.manifest.version.clone(),
                enabled: false,
                status: "disabled".into(),
                manifest: parsed.manifest.clone(),
                config: json!({}),
                wasm: parsed.wasm.clone(),
                ui_bundle: Value::Object(ui_bundle),
                sha256: parsed.sha256.clone(),
                installed_at: now.clone(),
                updated_at: now.clone(),
            },
            false,
        ),
    };
    if replace && record.enabled {
        let runtime = state.plugins.read().await;
        let selection = crate::plugin::host_http_client(&state).await;
        if let Err(message) = runtime
            .invoke_module(
                &state.store,
                &state.keys,
                &selection.client,
                &record,
                &record.wasm,
                "plugin.migrate",
                json!({"from_version": previous_version.unwrap_or_default()}),
                None,
            )
            .await
        {
            return error(
                StatusCode::BAD_REQUEST,
                format!("plugin migration failed: {message}"),
            );
        }
    }
    if let Err(message) = state.store.insert_plugin(&record, replace).await {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if let Err(message) = state.plugins.write().await.reload(&state.store).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    Json(json!({"id": record.id, "version": record.version})).into_response()
}
async fn set_plugin_enabled(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<serde_json::Value>,
) -> Response {
    let enabled = input
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let Some(record) = state.store.plugin(&id).await.ok().flatten() else {
        return error(StatusCode::NOT_FOUND, "plugin not found");
    };
    if record.status == "uninstalling" {
        return error(StatusCode::CONFLICT, "plugin is uninstalling");
    }
    let status = if enabled { "enabled" } else { "disabled" };
    if let Err(message) = state.store.set_plugin_enabled(&id, enabled, status).await {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if let Err(message) = state.plugins.write().await.reload(&state.store).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    let event = if enabled {
        "plugin.enabled"
    } else {
        "plugin.disabled"
    };
    if record.enabled != enabled && record.manifest.has_event(event) {
        let runtime = state.plugins.read().await;
        let selection = crate::plugin::host_http_client(&state).await;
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
    if let Err(message) = state.store.set_plugin_config(&id, &config).await {
        return error(StatusCode::BAD_REQUEST, message);
    }
    StatusCode::OK.into_response()
}
async fn delete_plugin(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    if let Err(message) = state
        .store
        .set_plugin_enabled(&id, false, "uninstalling")
        .await
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    if let Err(message) = state.plugins.write().await.reload(&state.store).await {
        return error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    if let Err(message) = state.store.delete_plugin(&id).await {
        return error(StatusCode::BAD_REQUEST, message);
    }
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
    let runtime = state.plugins.read().await;
    let session = runtime.sessions.get(&id);
    let _serial = match session {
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
/// outside this table (`/auth`, `/users`, `/update`, `/ai/pool`) do not change
/// workspace data, so they publish nothing.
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
    // `/providers/test`, `/providers/{id}/test`, `/providers/{id}/probe`,
    // `/routes/{id}/test` and subscription refreshes only probe upstreams.
    if path.ends_with("/test")
        || path.ends_with("/probe")
        || path.ends_with("/refresh")
        || path.ends_with("/fingerprint")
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
        state.events.publish(domains);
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
        .route(
            "/backups/remote",
            put(backup_remote).delete(backup_remote_delete),
        )
        .route("/backups/{id}/verify", post(backup_verify))
        .route("/backups/{id}/restore-check", post(backup_restore_check))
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
            "/providers/{id}/model-sync",
            axum::routing::put(set_provider_model_sync),
        )
        .route(
            "/providers/{id}/monitor",
            axum::routing::put(set_provider_monitor),
        )
        .route("/providers/monitor/history", get(provider_monitor_history))
        .route("/providers/{id}/models/sync", post(sync_provider_models))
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
        .route("/models/metadata/sync", post(sync_model_metadata))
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
        .route("/analytics", get(analytics))
        .route("/usage", get(usage))
        .route("/usage/series", get(usage_series))
        .route("/usage/live", get(usage_live))
        .route("/usage/routing", get(usage_routing))
        .route("/audit", get(audit))
        .route("/requests", get(requests).delete(clear_requests))
        .route("/requests/live", get(requests_live))
        .route("/requests/{id}", get(request_record))
        .route("/requests/{id}/attempts", get(attempts))
        .route("/requests/{id}/bodies", get(request_bodies))
        .route("/plugins", get(list_plugins))
        .route("/plugins/install", post(install_plugin))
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
            post(refresh_proxy_subscription),
        )
        .route("/update/check", get(crate::self_update::check_update))
        .route("/update/status", get(crate::self_update::update_status))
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
        .route("/auth/login", post(login))
        .route(
            "/database-transition/{id}",
            get(crate::database_admin::database_transition_status),
        )
        .route("/backups/import/begin", post(backup_import_begin))
        .route("/backups/import/chunk", post(backup_import_chunk))
        .route("/backups/import/finish", post(backup_import_finish))
        .route(
            "/backups/import/abort",
            axum::routing::delete(backup_import_abort),
        )
        .route("/backups/restore/{id}", get(backup_restore_status))
        .route("/auth/logout", post(logout))
        .route("/auth/session", get(session))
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
    match state.store.delete_proxy_pool(id).await {
        Ok(()) => Json(json!({"id":id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
async fn set_proxy_pool_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(input): Json<serde_json::Value>,
) -> Response {
    let enabled = input
        .get("enabled")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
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
        Ok(()) => Json(json!({"id":subscription_id})).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}
/// Manual refresh: fetch + merge now. Publishes the pool domains so other
/// consoles reload entries; the periodic sweep does the same.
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
    match state
        .store
        .refresh_proxy_subscription(subscription_id, &client, &state.keys)
        .await
    {
        Ok(subscription) => {
            state.events.publish(&["providers", "routes"]);
            Json(json!(subscription)).into_response()
        }
        Err(message) => error(StatusCode::BAD_REQUEST, message),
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
