//! AI service pool: optional OpenAI-compatible services used for AI-assisted
//! management tasks (route generation today). The pool is disabled by default
//! (`ai_pool_enabled` workspace setting); when enabled, generation batches are
//! dispatched dynamically across services, each bounded by its own concurrency.

use crate::{KeyStore, Provider, ProviderProtocol, Store, server::AppState};
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::Row;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use tokio::sync::{futures::Notified, mpsc};
use tokio::time::Instant;

#[derive(Default)]
pub struct PoolConcurrency {
    // Bind workers to the same service lifetime as their configuration read.
    // Pool edits take the write lock, never held while waiting for a permit.
    configuration: Arc<tokio::sync::RwLock<()>>,
    services: std::sync::Mutex<std::collections::HashMap<i64, Arc<ServiceConcurrency>>>,
}

struct ServiceConcurrency {
    configuration: Arc<tokio::sync::RwLock<()>>,
    counts: std::sync::Mutex<(usize, usize)>, // (active, limit)
    changed: tokio::sync::Notify,
}

struct PoolConcurrencyPermit(Arc<ServiceConcurrency>);

impl Drop for PoolConcurrencyPermit {
    fn drop(&mut self) {
        self.0.counts.lock().unwrap().0 -= 1;
        self.0.changed.notify_waiters();
    }
}

impl PoolConcurrency {
    // Only bind from a fresh snapshot under the configuration lock. Workers
    // keep the returned Arc and never reapply their batch's original limit.
    fn bind_service(&self, service_id: i64, limit: usize) -> Arc<ServiceConcurrency> {
        let service = self
            .services
            .lock()
            .unwrap()
            .entry(service_id)
            .or_insert_with(|| {
                Arc::new(ServiceConcurrency {
                    configuration: self.configuration.clone(),
                    counts: std::sync::Mutex::new((0, limit)),
                    changed: tokio::sync::Notify::new(),
                })
            })
            .clone();

        // Publish the new limit on the counter already held by older workers.
        let previous = std::mem::replace(&mut service.counts.lock().unwrap().1, limit);
        if previous != limit {
            service.changed.notify_waiters();
        }
        service
    }

    fn remove(&self, service_id: i64) {
        self.services.lock().unwrap().remove(&service_id);
    }
}

impl ServiceConcurrency {
    // A committed edit may still be publishing its limit. The caller holds
    // the pool's configuration read guard across the entire dispatch scan.
    fn try_acquire_locked(
        self: &Arc<Self>,
        _configuration: &tokio::sync::RwLockReadGuard<'_, ()>,
    ) -> Option<PoolConcurrencyPermit> {
        let mut counts = self.counts.lock().unwrap();
        if counts.0 >= counts.1 {
            return None;
        }
        counts.0 += 1;
        Some(PoolConcurrencyPermit(self.clone()))
    }

    #[cfg(test)]
    async fn acquire(self: &Arc<Self>) -> PoolConcurrencyPermit {
        loop {
            // notify_waiters also wakes futures created but not yet polled.
            let notified = self.changed.notified();
            {
                let snapshot = self.configuration.read().await;
                if let Some(permit) = self.try_acquire_locked(&snapshot) {
                    return permit;
                }
            }
            notified.await;
        }
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({"error":{"message":message.into()}}))).into_response()
}

#[derive(Debug, Clone, Serialize)]
pub struct AiPoolService {
    pub id: i64,
    pub name: String,
    pub endpoint: String,
    pub model: String,
    pub models: Vec<String>,
    pub timeout_seconds: i64,
    pub concurrency: i64,
    pub enabled: bool,
    /// When set, endpoint and key are derived live from this gateway provider
    /// instead of the stored custom-service credentials.
    pub provider_id: Option<i64>,
    pub created_at: String,
    pub updated_at: String,
}

impl AiPoolService {
    fn from_row(row: sqlx::any::AnyRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            name: row.try_get("name")?,
            endpoint: row.try_get("endpoint")?,
            model: row.try_get("model")?,
            models: serde_json::from_str(row.try_get("models")?)
                .map_err(|e| sqlx::Error::Decode(e.into()))?,
            timeout_seconds: row.try_get("timeout_seconds")?,
            concurrency: row.try_get("concurrency")?,
            enabled: row.try_get("enabled")?,
            provider_id: row.try_get("provider_id")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Debug, Clone)]
pub struct AiPoolServiceInput {
    pub name: String,
    pub endpoint: String,
    /// Empty on update keeps the stored key. Ignored for provider-backed services.
    pub secret: String,
    pub model: String,
    pub models: Vec<String>,
    pub timeout_seconds: i64,
    pub concurrency: i64,
    pub enabled: bool,
    pub provider_id: Option<i64>,
}

fn validate(input: &AiPoolServiceInput) -> Result<(), String> {
    if input.name.trim().is_empty() {
        return Err("service name required".into());
    }
    if input.provider_id.is_none() {
        let parsed = url::Url::parse(input.endpoint.trim()).map_err(|e| e.to_string())?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("service endpoint must be HTTP(S)".into());
        }
    }
    if input.model.trim().is_empty() {
        return Err("service model required; detect models first".into());
    }
    if !(1..=600).contains(&input.timeout_seconds) {
        return Err("timeout must be between 1 and 600 seconds".into());
    }
    if !(1..=16).contains(&input.concurrency) {
        return Err("concurrency must be between 1 and 16".into());
    }
    Ok(())
}

/// First address of a provider and its first enabled key, read together so a
/// borrowed service can never pair one address with another address's key.
struct BorrowedProviderEndpointKey {
    endpoint: String,
    nonce: Option<String>,
    ciphertext: Option<String>,
}

enum BorrowedProviderCredentials {
    Ready { endpoint: String, secret: String },
    NoEndpoint,
    NoKeyOnFirstAddress,
    Undecryptable,
}

impl Store {
    /// Resolve a provider's first address and the first enabled key bound to
    /// that address in one read. Historical keys whose endpoint binding is
    /// NULL belong to the first address, matching route probes and discovery.
    async fn borrowed_provider_endpoint_key(
        &self,
        provider_id: i64,
    ) -> Result<Option<BorrowedProviderEndpointKey>, String> {
        let row = sqlx::query(
            "SELECT e.endpoint AS endpoint, k.nonce AS nonce, k.ciphertext AS ciphertext \
             FROM provider_endpoints e \
             LEFT JOIN provider_keys k ON k.provider_id = e.provider_id \
               AND k.disabled = ? AND (k.endpoint_id = e.id OR k.endpoint_id IS NULL) \
             WHERE e.provider_id = ? AND e.id = ( \
               SELECT head.id FROM provider_endpoints head \
               WHERE head.provider_id = ? ORDER BY head.position, head.id LIMIT 1 \
             ) ORDER BY k.id LIMIT 1",
        )
        .bind(false)
        .bind(provider_id)
        .bind(provider_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|row| BorrowedProviderEndpointKey {
            endpoint: row.get("endpoint"),
            nonce: row.get("nonce"),
            ciphertext: row.get("ciphertext"),
        }))
    }

    async fn borrowed_provider_credentials(
        &self,
        provider_id: i64,
        key_store: &KeyStore,
    ) -> Result<BorrowedProviderCredentials, String> {
        let Some(target) = self.borrowed_provider_endpoint_key(provider_id).await? else {
            return Ok(BorrowedProviderCredentials::NoEndpoint);
        };
        let endpoint = target.endpoint.trim().trim_end_matches('/').to_string();
        if endpoint.is_empty() {
            return Ok(BorrowedProviderCredentials::NoEndpoint);
        }
        let (Some(nonce), Some(ciphertext)) = (target.nonce, target.ciphertext) else {
            return Ok(BorrowedProviderCredentials::NoKeyOnFirstAddress);
        };
        let Ok(secret) = key_store.decrypt(&nonce, &ciphertext) else {
            return Ok(BorrowedProviderCredentials::Undecryptable);
        };
        Ok(BorrowedProviderCredentials::Ready {
            endpoint,
            secret: secret.to_string(),
        })
    }

    pub async fn ai_pool_services(&self) -> Result<Vec<AiPoolService>, String> {
        let rows = sqlx::query("SELECT id, name, endpoint, model, models, timeout_seconds, concurrency, enabled, provider_id, created_at, updated_at FROM ai_pool_services ORDER BY position, id")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(AiPoolService::from_row)
            .collect::<Result<_, _>>()
            .map_err(|e| e.to_string())
    }

    pub async fn create_ai_pool_service(
        &self,
        input: AiPoolServiceInput,
        key_store: &KeyStore,
    ) -> Result<AiPoolService, String> {
        validate(&input)?;
        // Provider-backed services borrow the provider's endpoint and key live;
        // store an empty encrypted secret and resolve credentials on demand.
        let (endpoint, nonce, ciphertext) = match input.provider_id {
            Some(provider_id) => {
                let target = self
                    .borrowed_provider_endpoint_key(provider_id)
                    .await?
                    .ok_or("provider not found")?;
                if target.nonce.is_none() || target.ciphertext.is_none() {
                    return Err("provider has no enabled key on its first address".into());
                }
                let (nonce, ciphertext) = key_store.encrypt("")?;
                (target.endpoint, nonce, ciphertext)
            }
            None => {
                if input.secret.trim().is_empty() {
                    return Err("service API key required".into());
                }
                let (nonce, ciphertext) = key_store.encrypt(input.secret.trim())?;
                (
                    input.endpoint.trim().trim_end_matches('/').to_string(),
                    nonce,
                    ciphertext,
                )
            }
        };
        let position = sqlx::query("SELECT COALESCE(MAX(position), -1) + 1 FROM ai_pool_services")
            .fetch_one(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .get::<i64, _>(0);
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query("INSERT INTO ai_pool_services (name, endpoint, nonce, ciphertext, model, models, timeout_seconds, concurrency, enabled, provider_id, position) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
                .bind(input.name.trim())
                .bind(endpoint)
                .bind(nonce)
                .bind(ciphertext)
                .bind(input.model.trim())
                .bind(serde_json::to_string(&input.models).map_err(|e| e.to_string())?)
                .bind(input.timeout_seconds)
                .bind(input.concurrency)
                .bind(input.enabled)
                .bind(input.provider_id)
                .bind(position),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.ai_pool_services()
            .await?
            .into_iter()
            .find(|service| service.id == id)
            .ok_or("service not saved".into())
    }

    pub async fn update_ai_pool_service(
        &self,
        id: i64,
        input: AiPoolServiceInput,
        enabled: Option<bool>,
        key_store: &KeyStore,
    ) -> Result<AiPoolService, String> {
        validate(&input)?;
        let existing =
            sqlx::query("SELECT nonce, ciphertext, provider_id FROM ai_pool_services WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("service not found".to_string())?;
        let (endpoint, nonce, ciphertext) = match input.provider_id {
            Some(provider_id) => {
                let target = self
                    .borrowed_provider_endpoint_key(provider_id)
                    .await?
                    .ok_or("provider not found")?;
                if target.nonce.is_none() || target.ciphertext.is_none() {
                    return Err("provider has no enabled key on its first address".into());
                }
                let (nonce, ciphertext) = key_store.encrypt("")?;
                (target.endpoint, nonce, ciphertext)
            }
            None => {
                let (nonce, ciphertext) = if input.secret.trim().is_empty() {
                    if existing.get::<Option<i64>, _>("provider_id").is_some() {
                        return Err("service API key required when switching to custom".into());
                    }
                    (
                        existing.get::<String, _>("nonce"),
                        existing.get::<String, _>("ciphertext"),
                    )
                } else {
                    key_store.encrypt(input.secret.trim())?
                };
                (
                    input.endpoint.trim().trim_end_matches('/').to_string(),
                    nonce,
                    ciphertext,
                )
            }
        };
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("UPDATE ai_pool_services SET name = ?, endpoint = ?, nonce = ?, ciphertext = ?, model = ?, models = ?, timeout_seconds = ?, concurrency = ?, enabled = COALESCE(?, enabled), provider_id = ?, updated_at = datetime('now') WHERE id = ?")
            .bind(input.name.trim())
            .bind(endpoint)
            .bind(nonce)
            .bind(ciphertext)
            .bind(input.model.trim())
            .bind(serde_json::to_string(&input.models).map_err(|e| e.to_string())?)
            .bind(input.timeout_seconds)
            .bind(input.concurrency)
            .bind(enabled)
            .bind(input.provider_id)
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        Self::finish_pool_update(tx, id)
            .await
            .map_err(|e| e.to_string())
    }

    async fn set_ai_pool_service_enabled(
        &self,
        id: i64,
        enabled: bool,
    ) -> Result<AiPoolService, sqlx::Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE ai_pool_services SET enabled = ?, updated_at = datetime('now') WHERE id = ?",
        )
        .bind(enabled)
        .bind(id)
        .execute(&mut tx)
        .await?;
        // Use the readback for existence: an unchanged row can count as zero updates.
        Self::finish_pool_update(tx, id).await
    }

    async fn finish_pool_update(
        mut tx: crate::database::DatabaseTransaction<'_>,
        id: i64,
    ) -> Result<AiPoolService, sqlx::Error> {
        let readback = sqlx::query("SELECT id, name, endpoint, model, models, timeout_seconds, concurrency, enabled, provider_id, created_at, updated_at FROM ai_pool_services WHERE id = ?")
            .bind(id)
            .fetch_one(&mut tx)
            .await
            .and_then(AiPoolService::from_row);
        let service = match readback {
            Ok(service) => service,
            Err(error) => {
                tx.rollback().await?;
                return Err(error);
            }
        };
        tx.commit().await?;
        Ok(service)
    }

    pub async fn delete_ai_pool_service(&self, id: i64) -> Result<(), String> {
        let result = sqlx::query("DELETE FROM ai_pool_services WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("service not found".into());
        }
        Ok(())
    }

    pub async fn ai_pool_secret(&self, id: i64, key_store: &KeyStore) -> Result<String, String> {
        let row =
            sqlx::query("SELECT nonce, ciphertext, provider_id FROM ai_pool_services WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("service not found".to_string())?;
        if let Some(provider_id) = row.get::<Option<i64>, _>("provider_id") {
            return match self
                .borrowed_provider_credentials(provider_id, key_store)
                .await?
            {
                BorrowedProviderCredentials::Ready { secret, .. } => Ok(secret),
                BorrowedProviderCredentials::NoEndpoint => Err("provider has no endpoint".into()),
                BorrowedProviderCredentials::NoKeyOnFirstAddress => {
                    Err("provider has no enabled key on its first address".into())
                }
                BorrowedProviderCredentials::Undecryptable => {
                    Err("provider key on its first address could not be decrypted".into())
                }
            };
        }
        Ok(key_store
            .decrypt(row.get("nonce"), row.get("ciphertext"))?
            .to_string())
    }

    /// Live endpoint for a service: provider-backed services follow the
    /// provider's current first address, custom services use the stored one.
    pub async fn ai_pool_endpoint(&self, service: &AiPoolService) -> Result<String, String> {
        match service.provider_id {
            Some(provider_id) => {
                let Some(target) = self.borrowed_provider_endpoint_key(provider_id).await? else {
                    return Err("provider not found".into());
                };
                let endpoint = target.endpoint.trim().trim_end_matches('/').to_string();
                if endpoint.is_empty() {
                    return Err("provider has no endpoint".into());
                }
                Ok(endpoint)
            }
            None => Ok(service.endpoint.clone()),
        }
    }
    /// Resolve a service's live endpoint and credentials before generation.
    ///
    /// Provider-backed services whose borrowed provider was deleted, disabled
    /// or has no enabled key are unavailable rather than fatal: callers report
    /// them as skipped and keep using healthy services. Database errors are
    /// still returned as `Err` so they are never mistaken for a skipped
    /// service.
    async fn resolve_ai_pool_service(
        &self,
        service: &AiPoolService,
        providers: &[Provider],
        key_store: &KeyStore,
    ) -> Result<PoolServiceResolution, String> {
        if let Some(provider_id) = service.provider_id {
            let Some(provider) = providers.iter().find(|provider| provider.id == provider_id)
            else {
                return Ok(PoolServiceResolution::Skipped(format!(
                    "borrowed provider #{provider_id} was deleted"
                )));
            };
            if !provider.enabled {
                return Ok(PoolServiceResolution::Skipped(format!(
                    "borrowed provider \"{}\" is disabled",
                    provider.name
                )));
            }
            // The planner model is owned by the AI service, not by the
            // borrowed provider. Pair the provider's first address with the
            // first enabled key bound to that address without applying
            // provider-model scope filtering.
            return Ok(
                match self
                    .borrowed_provider_credentials(provider_id, key_store)
                    .await?
                {
                    BorrowedProviderCredentials::Ready { endpoint, secret } => {
                        PoolServiceResolution::Ready { endpoint, secret }
                    }
                    BorrowedProviderCredentials::NoEndpoint => PoolServiceResolution::Skipped(
                        format!("borrowed provider \"{}\" has no endpoint", provider.name),
                    ),
                    BorrowedProviderCredentials::NoKeyOnFirstAddress => {
                        PoolServiceResolution::Skipped(format!(
                            "borrowed provider \"{}\" has no enabled key on its first address",
                            provider.name
                        ))
                    }
                    BorrowedProviderCredentials::Undecryptable => {
                        PoolServiceResolution::Skipped(format!(
                            "borrowed provider \"{}\" key on its first address could not be decrypted",
                            provider.name
                        ))
                    }
                },
            );
        }
        let row = sqlx::query("SELECT nonce, ciphertext FROM ai_pool_services WHERE id = ?")
            .bind(service.id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        let Some(row) = row else {
            return Ok(PoolServiceResolution::Skipped(
                "service was deleted before generation started".into(),
            ));
        };
        let secret = match key_store.decrypt(row.get("nonce"), row.get("ciphertext")) {
            Ok(secret) => secret.to_string(),
            Err(_) => {
                return Ok(PoolServiceResolution::Skipped(
                    "stored API key could not be decrypted".into(),
                ));
            }
        };
        Ok(PoolServiceResolution::Ready {
            endpoint: service.endpoint.clone(),
            secret,
        })
    }

    pub async fn ai_pool_enabled(&self) -> Result<bool, String> {
        Ok(self
            .settings()
            .await?
            .get("ai_pool_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }
}

#[derive(Deserialize)]
pub struct PoolServiceBody {
    name: String,
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    provider_id: Option<i64>,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    model: String,
    #[serde(default)]
    models: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_seconds: i64,
    #[serde(default = "default_concurrency")]
    concurrency: i64,
    /// Omitted on update keeps the stored switch, so an edit form cannot
    /// undo a toggle made elsewhere while it was open.
    #[serde(default)]
    enabled: Option<bool>,
}
fn default_timeout() -> i64 {
    60
}
fn default_concurrency() -> i64 {
    2
}
impl PoolServiceBody {
    fn into_input(self) -> AiPoolServiceInput {
        AiPoolServiceInput {
            name: self.name,
            endpoint: self.endpoint,
            secret: self.secret,
            model: self.model,
            models: self.models,
            timeout_seconds: self.timeout_seconds,
            concurrency: self.concurrency,
            enabled: self.enabled.unwrap_or(true),
            provider_id: self.provider_id,
        }
    }
}

async fn list_pool(State(state): State<AppState>) -> Response {
    match state.store.ai_pool_services().await {
        Ok(services) => Json(json!({"services":services})).into_response(),
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
}

async fn create_pool_service(
    State(state): State<AppState>,
    Json(body): Json<PoolServiceBody>,
) -> Response {
    let _edit = state.ai_concurrency.configuration.write().await;
    match state
        .store
        .create_ai_pool_service(body.into_input(), &state.keys)
        .await
    {
        Ok(service) => Json(service).into_response(),
        Err(message) => error(StatusCode::BAD_REQUEST, message),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PoolEnabledBody {
    enabled: bool,
}

enum PoolEdit {
    Replace(AiPoolServiceInput, Option<bool>),
    Enabled(bool),
}

async fn set_pool_service_enabled(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<PoolEnabledBody>,
) -> Response {
    apply_pool_edit(state, id, PoolEdit::Enabled(body.enabled)).await
}

async fn update_pool_service(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<PoolServiceBody>,
) -> Response {
    let enabled = body.enabled;
    apply_pool_edit(state, id, PoolEdit::Replace(body.into_input(), enabled)).await
}

async fn apply_pool_edit(state: AppState, id: i64, change: PoolEdit) -> Response {
    // Once admitted, the edit owns the lock independently of the HTTP
    // request. Dropping the JoinHandle cannot interrupt commit or publication.
    let edit = state
        .ai_concurrency
        .configuration
        .clone()
        .write_owned()
        .await;
    let update = tokio::spawn(async move {
        let _edit = edit;
        let service = match change {
            PoolEdit::Replace(input, enabled) => state
                .store
                .update_ai_pool_service(id, input, enabled, &state.keys)
                .await
                .map_err(|message| (StatusCode::BAD_REQUEST, message)),
            PoolEdit::Enabled(enabled) => state
                .store
                .set_ai_pool_service_enabled(id, enabled)
                .await
                .map_err(|cause| match cause {
                    sqlx::Error::RowNotFound => (StatusCode::NOT_FOUND, "service not found".into()),
                    _ => (StatusCode::INTERNAL_SERVER_ERROR, cause.to_string()),
                }),
        }?;
        state
            .ai_concurrency
            .bind_service(service.id, service.concurrency as usize);
        // The request can be gone by now, so publish here even on cancellation.
        if let Err(error) = state.store.bump_config_version().await {
            eprintln!("config version bump failed: {error}");
        }
        Ok::<_, (StatusCode, String)>(service)
    });
    match update.await {
        Ok(Ok(service)) => Json(service).into_response(),
        Ok(Err((StatusCode::NOT_FOUND, message))) => {
            crate::admin::coded_error(StatusCode::NOT_FOUND, "ai_pool_service_not_found", message)
        }
        Ok(Err((status, message))) => error(status, message),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "pool update task failed"),
    }
}

async fn delete_pool_service(State(state): State<AppState>, Path(id): Path<i64>) -> Response {
    let _edit = state.ai_concurrency.configuration.write().await;
    match state.store.delete_ai_pool_service(id).await {
        Ok(()) => {
            state.ai_concurrency.remove(id);
            Json(json!({"deleted":true})).into_response()
        }
        Err(message) => error(StatusCode::NOT_FOUND, message),
    }
}

#[derive(Deserialize)]
pub struct PoolTestBody {
    #[serde(default)]
    endpoint: String,
    #[serde(default)]
    secret: String,
    #[serde(default)]
    provider_id: Option<i64>,
}

/// Catalog discovery for an unsaved service draft. A provider-backed draft
/// borrows the gateway provider's first address and its bound key; custom
/// drafts need both endpoint and API key (OpenAI-compatible only).
async fn test_pool_draft(
    State(state): State<AppState>,
    Json(body): Json<PoolTestBody>,
) -> Response {
    if let Some(provider_id) = body.provider_id {
        let provider = match state.store.providers().await {
            Ok(providers) => providers
                .into_iter()
                .find(|provider| provider.id == provider_id),
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        let Some(provider) = provider else {
            return error(StatusCode::NOT_FOUND, "provider not found");
        };
        let (endpoint, secret) = match state
            .store
            .borrowed_provider_credentials(provider_id, &state.keys)
            .await
        {
            Ok(BorrowedProviderCredentials::Ready { endpoint, secret }) => (endpoint, secret),
            Ok(BorrowedProviderCredentials::NoEndpoint) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!("borrowed provider \"{}\" has no endpoint", provider.name),
                );
            }
            Ok(BorrowedProviderCredentials::NoKeyOnFirstAddress) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "borrowed provider \"{}\" has no enabled key on its first address",
                        provider.name
                    ),
                );
            }
            Ok(BorrowedProviderCredentials::Undecryptable) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    format!(
                        "borrowed provider \"{}\" key on its first address could not be decrypted",
                        provider.name
                    ),
                );
            }
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        };
        return discover_pool_models(&state, &endpoint, &secret).await;
    }
    if body.endpoint.trim().is_empty() || body.secret.trim().is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "endpoint and API key required for detection",
        );
    }
    discover_pool_models(&state, &body.endpoint, &body.secret).await
}

/// Catalog discovery for a saved service; a blank secret falls back to the stored key.
async fn test_pool_service(
    State(state): State<AppState>,
    Path(id): Path<i64>,
    Json(body): Json<PoolTestBody>,
) -> Response {
    let services = match state.store.ai_pool_services().await {
        Ok(services) => services,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let Some(service) = services.into_iter().find(|service| service.id == id) else {
        return error(StatusCode::NOT_FOUND, "service not found");
    };
    if body.provider_id.is_some() {
        // Explicit draft source wins over saved endpoint and credentials.
        return test_pool_draft(State(state), Json(body)).await;
    }
    let mut borrowed = None;
    if service.provider_id.is_some()
        && (body.endpoint.trim().is_empty() || body.secret.trim().is_empty())
    {
        let provider_id = service.provider_id.unwrap_or_default();
        match state
            .store
            .borrowed_provider_credentials(provider_id, &state.keys)
            .await
        {
            Ok(BorrowedProviderCredentials::Ready { endpoint, secret }) => {
                borrowed = Some((endpoint, secret));
            }
            Ok(BorrowedProviderCredentials::NoEndpoint) => {
                return error(StatusCode::BAD_REQUEST, "borrowed provider has no endpoint");
            }
            Ok(BorrowedProviderCredentials::NoKeyOnFirstAddress) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "borrowed provider has no enabled key on its first address",
                );
            }
            Ok(BorrowedProviderCredentials::Undecryptable) => {
                return error(
                    StatusCode::BAD_REQUEST,
                    "borrowed provider key on its first address could not be decrypted",
                );
            }
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        }
    }
    let endpoint = if body.endpoint.trim().is_empty() {
        if let Some((endpoint, _)) = &borrowed {
            endpoint.clone()
        } else {
            match state.store.ai_pool_endpoint(&service).await {
                Ok(endpoint) => endpoint,
                Err(message) => return error(StatusCode::BAD_REQUEST, message),
            }
        }
    } else {
        body.endpoint.trim().to_string()
    };
    let secret = if body.secret.trim().is_empty() {
        if let Some((_, secret)) = &borrowed {
            secret.clone()
        } else {
            match state.store.ai_pool_secret(id, &state.keys).await {
                Ok(secret) => secret,
                Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
            }
        }
    } else {
        body.secret.trim().to_string()
    };
    discover_pool_models(&state, &endpoint, &secret).await
}

async fn discover_pool_models(state: &AppState, endpoint: &str, secret: &str) -> Response {
    let probe = Provider {
        id: 0,
        name: "ai-pool".into(),
        protocol: ProviderProtocol::OpenAI,
        endpoint: endpoint.trim().trim_end_matches('/').to_string(),
        models: vec![],
        key_count: 1,
        group_id: "official".into(),
        enabled: true,
        plugin_id: None,
        proxy_pool_id: None,
        rewrite: Default::default(),
    };
    match crate::discovery::discover_models(&state.http(), &probe, secret, &state.traffic)
        .await
        .0
    {
        Ok(models) => Json(json!({"models":models})).into_response(),
        Err(message) => error(StatusCode::BAD_GATEWAY, message),
    }
}

/// Resolution outcome for one configured pool service during generation.
enum PoolServiceResolution {
    Ready { endpoint: String, secret: String },
    Skipped(String),
}

/// One configured service omitted from generation because it is unusable.
#[derive(Serialize)]
struct SkippedAiPoolService {
    id: i64,
    name: String,
    reason: String,
}

#[derive(Deserialize)]
pub struct GenerateBody {
    instruction: String,
    #[serde(default)]
    batch_size: Option<i64>,
    /// Optional (provider_id, model) → family hints supplied by the frontend,
    /// which owns the configurable normalization rules. Hints that do not
    /// match a real catalog entry are ignored; see [`family_key`].
    #[serde(default)]
    families: Vec<FamilyHint>,
}

/// One optional family hint: the frontend's normalizer already collapsed
/// (provider_id, model) into a family key.
#[derive(Deserialize)]
pub struct FamilyHint {
    provider_id: i64,
    model: String,
    family: String,
}

/// Trim/lowercase a family key and cap it at 128 characters; empty hints are
/// rejected so callers fall back to the server-side derivation.
fn family_key(value: &str) -> Option<String> {
    let key: String = value.trim().to_lowercase().chars().take(128).collect();
    if key.is_empty() { None } else { Some(key) }
}

const GENERATE_SYSTEM: &str = "You are a routing planner for an AI gateway. You receive a catalog of provider models and a user instruction. Group models into smart routes: one route per logical model or model family, with ordered failover candidates (best provider first). Respond with ONLY a JSON object, no prose and no code fences: {\"routes\":[{\"slug\":\"lowercase-kebab-case\",\"name\":\"Human Readable Name\",\"description\":\"one sentence\",\"patterns\":[\"model-name-glob\"],\"candidates\":[{\"provider_id\":1,\"model\":\"exact model id\"}]}]}. Rules: use only provider_id/model pairs present in the catalog; never invent providers or models; name is a human-readable display name with the model family's natural capitalization and spaces, never the hyphenated slug (slug \"qwen4-max\" gets name \"Qwen4 Max\"); patterns are model names clients may request (default to the slug); keep candidates ordered by preference; every catalog line carries a family=<key> field, and lines sharing the same family value are the SAME logical model across providers: they MUST become one route whose candidates include every provider/model pair of that family, ordered by preference.";

/// One catalog entry offered to the planner.
struct CatalogEntry {
    provider_id: i64,
    provider: String,
    model: String,
    /// Logical model family used for batching and server-side merging.
    family: String,
}

fn slugify(value: &str) -> String {
    let mut slug = String::new();
    for ch in value.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || ch == '.' {
            slug.push(ch);
        } else if !slug.ends_with('-') && !slug.is_empty() {
            slug.push('-');
        }
    }
    // A dot stays, so a model name such as `glm-5.3` keeps the id its callers
    // ask for (issue #33).
    let slug = slug
        .trim_matches(|ch| ch == '-' || ch == '.')
        .chars()
        .take(64)
        .collect::<String>();
    let slug = slug.trim_matches(|ch| ch == '-' || ch == '.').to_string();
    if slug.is_empty() || !slug.chars().next().unwrap().is_ascii_alphanumeric() {
        return "ai-route".into();
    }
    slug
}

/// Extract the planner's route proposals from a chat reply (tolerates fences/prose).
fn parse_proposals(text: &str) -> Result<Vec<Value>, String> {
    let trimmed = text.trim();
    let start = trimmed.find('{').ok_or("reply contains no JSON object")?;
    let end = trimmed.rfind('}').ok_or("reply contains no JSON object")?;
    if end <= start {
        return Err("reply contains no JSON object".into());
    }
    let value: Value =
        serde_json::from_str(&trimmed[start..=end]).map_err(|e| format!("invalid JSON: {e}"))?;
    let routes = value
        .get("routes")
        .and_then(Value::as_array)
        .ok_or("reply JSON missing routes array")?;
    Ok(routes.clone())
}

fn ai_service_error_message(body: &Value) -> String {
    body.get("error")
        .and_then(|value| {
            value.as_str().map(str::to_owned).or_else(|| {
                value
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        })
        .or_else(|| {
            body.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            body.get("detail")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

async fn pool_chat(
    client: &reqwest::Client,
    endpoint: &str,
    secret: &str,
    model: &str,
    timeout_seconds: i64,
    user_content: &str,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<String, String> {
    let url = format!(
        "{}/v1/chat/completions",
        crate::relay::api_base(endpoint, crate::protocol::Protocol::OpenAI)
    );
    let payload = serde_json::to_vec(&json!({
        "model": model,
        "stream": false,
        "max_tokens": 4096,
        "messages": [
            {"role":"system","content":GENERATE_SYSTEM},
            {"role":"user","content":user_content}
        ]
    }))
    .map_err(|_| "AI service connection failed or timed out".to_string())?;
    traffic.record_system(crate::traffic::Direction::ToUpstream, payload.len() as u64);
    let response = client
        .post(url)
        .bearer_auth(secret)
        .timeout(std::time::Duration::from_secs(timeout_seconds as u64))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(payload)
        .send()
        .await
        .map_err(|_| "AI service connection failed or timed out".to_string())?;
    let status = response.status();
    let body_bytes = response
        .bytes()
        .await
        .map_err(|_| format!("AI service returned HTTP {status} with an unreadable body"))?;
    traffic.record_system(
        crate::traffic::Direction::FromUpstream,
        body_bytes.len() as u64,
    );
    let body: Value = serde_json::from_slice(&body_bytes)
        .map_err(|_| format!("AI service returned HTTP {status} with an unreadable body"))?;
    if !status.is_success() {
        let message = ai_service_error_message(&body);
        return Err(if message.is_empty() {
            format!("AI service returned HTTP {status}")
        } else {
            format!("AI service returned HTTP {status}: {message}")
        });
    }
    let content = body
        .pointer("/choices/0/message/content")
        .ok_or("AI service reply missing message content")?;
    match content {
        Value::String(text) => Ok(text.clone()),
        Value::Array(blocks) => Ok(blocks
            .iter()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("")),
        _ => Err("AI service reply content is not text".into()),
    }
}

/// Readable display name for a lowercase kebab-case route slug.
///
/// Splits the slug on '-', joins the words with single spaces and capitalizes
/// the first character of every word. A purely ASCII-alphabetic word is
/// lowercased after that first character ("qwen" → "Qwen"), while a word
/// containing digits keeps its remaining characters unchanged ("qwen4" →
/// "Qwen4", "4o" → "4o" because its first character is a digit). The result is
/// capped at 120 characters: "qwen4-max" → "Qwen4 Max".
fn display_name_from_slug(slug: &str) -> String {
    let mut name = String::new();
    for word in slug.split('-').filter(|word| !word.is_empty()) {
        if !name.is_empty() {
            name.push(' ');
        }
        let mut chars = word.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        name.push(first.to_ascii_uppercase());
        if word.chars().all(|ch| ch.is_ascii_alphabetic()) {
            name.push_str(&chars.as_str().to_ascii_lowercase());
        } else {
            name.push_str(chars.as_str());
        }
    }
    name.chars().take(120).collect()
}

/// True when the planner echoed a slug back instead of naming the route.
fn name_repeats_slug(name: &str, raw_slug: &str, slug: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == slug || name == raw_slug.trim().to_ascii_lowercase()
}

/// Validate planner output against the real catalog and existing routes.
///
/// Proposals are first validated independently (candidates restricted to real
/// catalog pairs, slug/name/patterns sanitized), then merged by
/// family: batches are packed so a family is never split, but the planner may
/// still split one family across replies, and two batches may propose the same
/// slug. Proposals sharing the family of their first validated candidate are
/// one route: the first arrival wins the slug/name/description, candidates and
/// patterns are unioned (first-seen order, ≤8 patterns). A proposal whose
/// candidates span several families therefore merges under its primary family
/// only; determinism comes from the sorted catalog packing plus arrival order.
fn sanitize_proposals(
    proposals: Vec<Value>,
    providers: &[Provider],
    families: &std::collections::HashMap<(i64, String), String>,
    existing_slugs: &mut std::collections::HashSet<String>,
) -> Vec<Value> {
    struct Validated {
        slug: String,
        name: String,
        description: String,
        patterns: Vec<String>,
        candidates: Vec<Value>,
        family: String,
    }
    let mut validated = Vec::<Validated>::new();
    for proposal in proposals {
        let Some(object) = proposal.as_object() else {
            continue;
        };
        let raw_slug = object.get("slug").and_then(Value::as_str).unwrap_or("");
        let slug = slugify(raw_slug);
        let mut candidates = Vec::new();
        let mut family = None;
        let mut seen = std::collections::HashSet::new();
        for candidate in object
            .get("candidates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(provider_id) = candidate.get("provider_id").and_then(Value::as_i64) else {
                continue;
            };
            let Some(model) = candidate.get("model").and_then(Value::as_str) else {
                continue;
            };
            // Only exact pairs offered to the planner have a family. An
            // enabled provider may own a model outside all enabled key scopes.
            let pair = (provider_id, model.to_owned());
            let Some(candidate_family) = families.get(&pair) else {
                continue;
            };
            let Some(provider) = providers
                .iter()
                .find(|provider| provider.id == provider_id && provider.enabled)
            else {
                continue;
            };
            if seen.insert(pair) {
                family.get_or_insert(candidate_family);
                candidates.push(
                    json!({"provider_id":provider_id,"provider":provider.name,"model":model}),
                );
            }
        }
        let Some(family) = family.cloned() else {
            continue;
        };
        let raw_name = object
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty());
        // Missing names and names that merely repeat the slug are replaced by
        // a readable derivation so clients never see "qwen4-max"-style text.
        let name = match raw_name {
            Some(name) if !name_repeats_slug(name, raw_slug, &slug) => name.to_string(),
            _ => display_name_from_slug(&slug),
        };
        let name: String = name.chars().take(120).collect();
        let description = object
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .chars()
            .take(500)
            .collect::<String>();
        let mut seen_patterns = std::collections::HashSet::new();
        let mut patterns = object
            .get("patterns")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty() && seen_patterns.insert(*pattern))
            .take(8)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if patterns.is_empty() {
            patterns.push(slug.clone());
        }
        validated.push(Validated {
            slug,
            name,
            description,
            patterns,
            candidates,
            family,
        });
    }
    let mut merged: Vec<Validated> = Vec::new();
    for proposal in validated {
        let Some(route) = merged
            .iter_mut()
            .find(|route| route.family == proposal.family)
        else {
            merged.push(proposal);
            continue;
        };
        for candidate in proposal.candidates {
            let key = (
                candidate["provider_id"].as_i64().unwrap_or_default(),
                candidate["model"].as_str().unwrap_or_default().to_string(),
            );
            let present = route.candidates.iter().any(|existing| {
                (
                    existing["provider_id"].as_i64().unwrap_or_default(),
                    existing["model"].as_str().unwrap_or_default().to_string(),
                ) == key
            });
            if !present {
                route.candidates.push(candidate);
            }
        }
        for pattern in proposal.patterns {
            if route.patterns.len() < 8 && !route.patterns.contains(&pattern) {
                route.patterns.push(pattern);
            }
        }
    }
    // Stored routes keep the legacy contract: a proposal that reproduces an
    // existing slug is dropped. Two proposals in this batch may still collide
    // (different families, same slug), and dropping the second one would lose
    // routable candidates, so it keeps its own route under a numeric suffix.
    let stored: std::collections::HashSet<String> = existing_slugs.clone();
    let mut used: std::collections::HashSet<String> = existing_slugs.clone();
    let mut routes = Vec::new();
    for route in merged {
        if stored.contains(&route.slug) {
            continue;
        }
        let (slug, name) = if used.contains(&route.slug) {
            disambiguate_slug(&route.slug, &route.name, &used)
        } else {
            (route.slug, route.name)
        };
        used.insert(slug.clone());
        existing_slugs.insert(slug.clone());
        routes.push(json!({"slug":slug,"name":name,"description":route.description,"patterns":route.patterns,"candidates":route.candidates}));
    }
    routes
}

/// Smallest numeric suffix that frees `slug` while respecting the 64-character
/// slug contract (the base is shortened when the suffix needs the room) and the
/// 120-character display-name cap; the name gains the same number so the two
/// routes stay distinguishable.
fn disambiguate_slug(
    slug: &str,
    name: &str,
    used: &std::collections::HashSet<String>,
) -> (String, String) {
    let mut suffix = 2u32;
    loop {
        let suffix_text = format!("-{suffix}");
        let slug_room = 64usize.saturating_sub(suffix_text.chars().count()).max(1);
        let base = slug
            .chars()
            .take(slug_room)
            .collect::<String>()
            .trim_end_matches('-')
            .to_string();
        let base = if base.is_empty() {
            "ai-route".to_string()
        } else {
            base
        };
        let candidate = format!("{base}{suffix_text}");
        if !used.contains(&candidate) {
            let name_suffix = format!(" {suffix}");
            let name_room = 120usize.saturating_sub(name_suffix.chars().count());
            let base_name = name
                .chars()
                .take(name_room)
                .collect::<String>()
                .trim_end()
                .to_string();
            return (candidate, format!("{base_name}{name_suffix}"));
        }
        suffix += 1;
    }
}

const MAX_ATTEMPTS: usize = 2;
const REROUTE_GRACE: std::time::Duration = std::time::Duration::from_millis(300);

struct Batch {
    index: usize,
    content: Arc<str>,
    attempts: usize,
    avoid: Option<(usize, Instant)>,
}

impl Batch {
    fn new(index: usize, content: Arc<str>) -> Self {
        Self {
            index,
            content,
            attempts: 0,
            avoid: None,
        }
    }
}

struct Assignment {
    batch: Batch,
    permit: PoolConcurrencyPermit,
}

struct BatchWorker {
    service: usize,
    concurrency: Arc<ServiceConcurrency>,
    assignments: mpsc::UnboundedSender<Assignment>,
}

enum WorkerEvent {
    Ready(usize),
    Outcome {
        worker: usize,
        batch: Batch,
        result: Result<Vec<Value>, String>,
    },
    Stopped(usize),
}

// One panicking worker cannot close the event channel while its peers
// are alive. Account for its outstanding batch even in that case.
struct WorkerExit(usize, mpsc::UnboundedSender<WorkerEvent>);

impl Drop for WorkerExit {
    fn drop(&mut self) {
        let _ = self.1.send(WorkerEvent::Stopped(self.0));
    }
}

#[derive(Default)]
struct BatchScheduler {
    queue: VecDeque<Batch>,
    ready: VecDeque<usize>,
    // Remaining work is exactly the queue plus these worker -> batch pairs.
    in_flight: HashMap<usize, usize>,
    errors: Vec<String>,
}

fn stopped_batch(index: usize) -> String {
    format!("batch {}: AI service worker stopped", index + 1)
}

impl BatchScheduler {
    async fn dispatch<'a>(
        &mut self,
        workers: &'a [BatchWorker],
    ) -> (FuturesUnordered<Notified<'a>>, Option<Instant>) {
        let changes = FuturesUnordered::new();
        let Some(&first) = self.ready.front().filter(|_| !self.queue.is_empty()) else {
            return (changes, None);
        };
        // All workers were bound under the same pool configuration lock.
        let snapshot = workers[first].concurrency.configuration.read().await;
        let now = Instant::now();
        let mut full = HashSet::new();
        self.ready.retain(|&id| {
            let worker = &workers[id];
            if self.queue.is_empty() || full.contains(&worker.service) {
                return true;
            }
            let Some(position) = self.queue.iter().position(|batch| {
                batch
                    .avoid
                    .is_none_or(|(service, until)| service != worker.service || now >= until)
            }) else {
                return true;
            };

            // notify_waiters covers a Notified created before the check,
            // even if capacity returns before select! first polls it.
            let changed = worker.concurrency.changed.notified();
            let Some(permit) = worker.concurrency.try_acquire_locked(&snapshot) else {
                full.insert(worker.service);
                changes.push(changed);
                return true;
            };
            let batch = self.queue.remove(position).unwrap();
            let index = batch.index;
            if worker
                .assignments
                .send(Assignment { batch, permit })
                .is_ok()
            {
                self.in_flight.insert(id, index);
            } else {
                self.errors.push(stopped_batch(index));
            }
            false
        });
        drop(snapshot);
        // New batches are seeded once, and retries are always appended.
        // Scan only that suffix, using the same time as the eligibility check.
        let deadline = self
            .queue
            .iter()
            .rev()
            .map_while(|batch| batch.avoid.map(|(_, until)| until))
            .filter(|&until| until > now)
            .min();
        (changes, deadline)
    }

    async fn run(
        mut self,
        workers: &[BatchWorker],
        mut events: mpsc::UnboundedReceiver<WorkerEvent>,
    ) -> (Vec<Value>, Vec<String>) {
        let mut proposals = Vec::new();
        loop {
            let (mut changes, deadline) = self.dispatch(workers).await;
            if self.queue.is_empty() && self.in_flight.is_empty() {
                break;
            }
            let event = tokio::select! {
                event = events.recv() => event,
                _ = changes.next(), if !changes.is_empty() && !self.queue.is_empty() => continue,
                _ = async {
                    tokio::time::sleep_until(deadline.unwrap()).await
                }, if deadline.is_some() => continue,
            };
            match event {
                Some(WorkerEvent::Ready(worker)) => self.ready.push_back(worker),
                Some(WorkerEvent::Outcome {
                    worker,
                    mut batch,
                    result,
                }) => {
                    self.in_flight.remove(&worker);
                    match result {
                        Ok(found) => proposals.extend(found),
                        Err(_) if batch.attempts + 1 < MAX_ATTEMPTS => {
                            batch.attempts += 1;
                            batch.avoid =
                                Some((workers[worker].service, Instant::now() + REROUTE_GRACE));
                            self.queue.push_back(batch);
                        }
                        Err(message) => self
                            .errors
                            .push(format!("batch {}: {message}", batch.index + 1)),
                    }
                }
                Some(WorkerEvent::Stopped(worker)) => {
                    self.ready.retain(|&id| id != worker);
                    if let Some(index) = self.in_flight.remove(&worker) {
                        self.errors.push(stopped_batch(index));
                    }
                }
                None => {
                    self.errors
                        .extend(self.queue.drain(..).map(|batch| stopped_batch(batch.index)));
                    self.errors.extend(
                        self.in_flight
                            .drain()
                            .map(|(_, index)| stopped_batch(index)),
                    );
                    break;
                }
            }
        }
        (proposals, self.errors)
    }
}

pub async fn generate_routes(
    State(state): State<AppState>,
    Json(body): Json<GenerateBody>,
) -> Response {
    if body.instruction.trim().is_empty() {
        return error(StatusCode::BAD_REQUEST, "instruction required");
    }
    match state.store.ai_pool_enabled().await {
        Ok(true) => {}
        Ok(false) => {
            return error(
                StatusCode::CONFLICT,
                "AI service pool is disabled; enable it in Settings → AI",
            );
        }
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    }
    let configuration = state.ai_concurrency.configuration.read().await;
    let services = match state.store.ai_pool_services().await {
        Ok(services) => services,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let providers = match state.store.providers().await {
        Ok(providers) => providers,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let mut active = Vec::new();
    let mut skipped = Vec::<SkippedAiPoolService>::new();
    for service in services
        .into_iter()
        .filter(|service| service.enabled && !service.model.is_empty())
    {
        match state
            .store
            .resolve_ai_pool_service(&service, &providers, &state.keys)
            .await
        {
            Ok(PoolServiceResolution::Ready { endpoint, secret }) => {
                // Later batches must not look up a recycled id after deletion.
                let concurrency = state
                    .ai_concurrency
                    .bind_service(service.id, service.concurrency as usize);
                active.push((service, secret, endpoint, concurrency));
            }
            Ok(PoolServiceResolution::Skipped(reason)) => skipped.push(SkippedAiPoolService {
                id: service.id,
                name: service.name,
                reason,
            }),
            Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
        }
    }
    drop(configuration);
    if active.is_empty() {
        if skipped.is_empty() {
            return error(
                StatusCode::CONFLICT,
                "no enabled AI service with a model; add one in Settings → AI",
            );
        }
        let details = skipped
            .iter()
            .map(|service| format!("{} ({})", service.name, service.reason))
            .collect::<Vec<_>>()
            .join("; ");
        let message = format!(
            "no usable AI service; skipped {} service(s): {details}. Fix or remove these services in Settings → AI",
            skipped.len()
        );
        return (
            StatusCode::CONFLICT,
            Json(json!({"error":{"message":message},"skipped":skipped})),
        )
            .into_response();
    }
    let scopes = match state.store.routable_model_scopes().await {
        Ok(scopes) => scopes,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    // Hints can group eligible models but cannot add pairs to the catalog.
    let hint_map: std::collections::HashMap<(i64, String), String> = body
        .families
        .iter()
        .filter_map(|hint| {
            let family = family_key(&hint.family)?;
            Some(((hint.provider_id, hint.model.clone()), family))
        })
        .collect();
    let mut catalog = Vec::new();
    for provider in providers.iter().filter(|provider| provider.enabled) {
        let Some(scope) = scopes.get(&provider.id) else {
            continue;
        };
        for model in &provider.models {
            if scope
                .as_ref()
                .is_some_and(|allowed| !allowed.contains(model))
            {
                continue;
            }
            catalog.push(CatalogEntry {
                provider_id: provider.id,
                provider: provider.name.clone(),
                model: model.clone(),
                // `metadata::base_model` strips vendor/ path prefixes and
                // dated/free suffixes, so auto/kimi-k3.1-pro and
                // moonshotai/kimi-k3.1-pro share a family without hints.
                family: hint_map
                    .get(&(provider.id, model.clone()))
                    .cloned()
                    .unwrap_or_else(|| crate::metadata::base_model(model)),
            });
        }
    }
    if catalog.is_empty() {
        return error(
            StatusCode::CONFLICT,
            "no enabled provider models available to route",
        );
    }
    // Group by family so variants of one logical model land in one batch;
    // within a family keep catalog order (model, then provider) stable.
    catalog.sort_by(|a, b| {
        a.family
            .cmp(&b.family)
            .then(a.model.cmp(&b.model))
            .then(a.provider.cmp(&b.provider))
            .then(a.provider_id.cmp(&b.provider_id))
    });
    let batch_size = body.batch_size.unwrap_or(10).clamp(1, 50) as usize;
    // Pack batches without ever splitting a family: a family that does not fit
    // in the current batch starts a new one, and a family larger than
    // batch_size gets an oversize batch of its own.
    let mut batch_groups: Vec<&[CatalogEntry]> = Vec::new();
    let mut batch_start = 0;
    let mut family_start = 0;
    while family_start < catalog.len() {
        let mut family_end = family_start + 1;
        while family_end < catalog.len()
            && catalog[family_end].family == catalog[family_start].family
        {
            family_end += 1;
        }
        if family_start > batch_start && family_end - batch_start > batch_size {
            batch_groups.push(&catalog[batch_start..family_start]);
            batch_start = family_start;
        }
        family_start = family_end;
    }
    batch_groups.push(&catalog[batch_start..]);
    let batch_count_hint = batch_groups.len();
    let batches: Vec<String> = batch_groups
        .iter()
        .enumerate()
        .map(|(index, group)| {
            let lines = group
                .iter()
                .map(|entry| {
                    format!(
                        "provider_id={} provider={} model={} family={}",
                        entry.provider_id, entry.provider, entry.model, entry.family
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "Instruction: {}\n\nCatalog batch {} of {}:\n{}",
                body.instruction.trim(),
                index + 1,
                batch_count_hint,
                lines
            )
        })
        .collect();
    let existing = match state.store.routes().await {
        Ok(routes) => routes,
        Err(message) => return error(StatusCode::INTERNAL_SERVER_ERROR, message),
    };
    let mut existing_slugs: std::collections::HashSet<String> =
        existing.iter().map(|route| route.slug.clone()).collect();
    let batch_count = batches.len();
    let scheduler = BatchScheduler {
        queue: batches
            .into_iter()
            .enumerate()
            .map(|(index, content)| Batch::new(index, Arc::from(content)))
            .collect(),
        ..Default::default()
    };
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let mut dispatchers = Vec::new();
    let mut workers = tokio::task::JoinSet::new();
    for (service_index, (service, secret, endpoint, concurrency)) in active.iter().enumerate() {
        for _ in 0..service.concurrency {
            // Channels are indexed by global worker id, never by service
            // index: several workers share one service, and the scheduler
            // must hand each ready worker its own channel.
            let worker_id = dispatchers.len();
            let (assignments, mut assign_rx) = mpsc::unbounded_channel();
            dispatchers.push(BatchWorker {
                service: service_index,
                concurrency: concurrency.clone(),
                assignments,
            });
            let events = event_tx.clone();
            let client = state.http();
            let endpoint = endpoint.to_string();
            let model = service.model.clone();
            let timeout = service.timeout_seconds;
            let secret = secret.to_string();
            let traffic = state.traffic.clone();
            workers.spawn(async move {
                let _exit = WorkerExit(worker_id, events.clone());
                while events.send(WorkerEvent::Ready(worker_id)).is_ok() {
                    let Some(Assignment { batch, permit }) = assign_rx.recv().await else {
                        break;
                    };
                    let result = pool_chat(
                        &client,
                        &endpoint,
                        &secret,
                        &model,
                        timeout,
                        &batch.content,
                        &traffic,
                    )
                    .await
                    .and_then(|text| parse_proposals(&text));
                    drop(permit);
                    let sent = events.send(WorkerEvent::Outcome {
                        worker: worker_id,
                        batch,
                        result,
                    });
                    if sent.is_err() {
                        break;
                    }
                }
            });
        }
    }
    drop(event_tx);
    let (proposals, errors) = scheduler.run(&dispatchers, event_rx).await;
    drop(dispatchers);
    while workers.join_next().await.is_some() {}
    let families: std::collections::HashMap<(i64, String), String> = catalog
        .iter()
        .map(|entry| {
            (
                (entry.provider_id, entry.model.clone()),
                entry.family.clone(),
            )
        })
        .collect();
    let routes = sanitize_proposals(proposals, &providers, &families, &mut existing_slugs);
    Json(json!({"routes":routes,"errors":errors,"skipped":skipped,"batches":batch_count,"services":active.len()}))
        .into_response()
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/ai/pool", get(list_pool).post(create_pool_service))
        .route("/ai/pool/test", post(test_pool_draft))
        .route(
            "/ai/pool/{id}",
            axum::routing::put(update_pool_service).delete(delete_pool_service),
        )
        .route("/ai/pool/{id}/enabled", post(set_pool_service_enabled))
        .route("/ai/pool/{id}/test", post(test_pool_service))
        .route("/ai/routes/generate", post(generate_routes))
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;

    #[test]
    fn ai_service_error_message_reads_error_message_and_top_level_fields() {
        assert_eq!(
            ai_service_error_message(&json!({"error":{"message":"nested"}})),
            "nested"
        );
        assert_eq!(
            ai_service_error_message(&json!({"message":"top-level"})),
            "top-level"
        );
        assert_eq!(
            ai_service_error_message(&json!({"detail":"detail-text"})),
            "detail-text"
        );
        assert_eq!(ai_service_error_message(&json!({"message": 17})), "");
    }

    use futures_util::FutureExt;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use tokio::time::{Duration, timeout};

    fn worker(
        service: usize,
        counter: &Arc<ServiceConcurrency>,
    ) -> (BatchWorker, UnboundedReceiver<Assignment>) {
        let (assignments, rx) = unbounded_channel();
        (
            BatchWorker {
                service,
                concurrency: counter.clone(),
                assignments,
            },
            rx,
        )
    }

    fn scheduler(count: usize) -> BatchScheduler {
        BatchScheduler {
            queue: (0..count)
                .map(|index| Batch::new(index, Arc::from("m")))
                .collect(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn saturated_first_worker_leaves_the_only_batch_for_an_idle_service() {
        let pool = PoolConcurrency::default();
        let a = pool.bind_service(1, 1);
        let _held = a.acquire().await;
        let b = pool.bind_service(2, 1);
        let (first, mut rx_a) = worker(0, &a);
        let (second, mut rx_b) = worker(1, &b);
        let workers = [first, second];
        let (tx, rx) = unbounded_channel();
        tx.send(WorkerEvent::Ready(0)).unwrap();
        tx.send(WorkerEvent::Ready(1)).unwrap();
        let run = scheduler(1).run(&workers, rx);
        tokio::pin!(run);
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(rx_a.try_recv().is_err());
        let Assignment { batch, permit } = rx_b.try_recv().unwrap();
        assert_eq!(batch.attempts, 0);
        drop(permit);
        tx.send(WorkerEvent::Outcome {
            worker: 1,
            batch,
            result: Ok(vec![json!(1)]),
        })
        .unwrap();
        let (found, errors) = timeout(Duration::from_secs(5), run).await.unwrap();
        assert_eq!(found, [json!(1)]);
        assert!(errors.is_empty());
        assert_eq!(a.counts.lock().unwrap().0, 1);
        assert_eq!(b.counts.lock().unwrap().0, 0);
    }

    #[tokio::test]
    async fn full_services_wake_without_ready_even_before_the_first_wait_poll() {
        let pool = PoolConcurrency::default();
        let a = pool.bind_service(1, 1);
        let b = pool.bind_service(2, 1);
        let _held_a = a.acquire().await;
        let held_b = b.acquire().await;
        let (first, mut rx_a) = worker(0, &a);
        let (second, mut rx_b) = worker(1, &b);
        let workers = [first, second];
        let mut pending = scheduler(1);
        pending.ready.extend([0, 1]);
        let (mut changes, deadline) = pending.dispatch(&workers).await;
        assert!(deadline.is_none());
        assert_eq!(pending.queue.len(), 1);
        assert_eq!(pending.ready.len(), 2);
        assert!(pending.in_flight.is_empty());
        drop(held_b);
        assert_eq!(changes.next().now_or_never(), Some(Some(())));
        drop(changes);

        // Both full again. A release alone must drive the event loop.
        let held_b = b.acquire().await;
        let (_tx, rx) = unbounded_channel();
        let mut run = Box::pin(pending.run(&workers, rx));
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(rx_a.try_recv().is_err() && rx_b.try_recv().is_err());
        drop(held_b);
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(rx_a.try_recv().is_err());
        assert_eq!(rx_b.len(), 1);
        drop(run);
        drop(rx_b);
        assert_eq!(b.counts.lock().unwrap().0, 0);
    }

    #[tokio::test]
    async fn retry_deadlines_are_individual_and_capacity_does_not_spend_an_attempt() {
        let pool = PoolConcurrency::default();
        let a = pool.bind_service(1, 2);
        let b = pool.bind_service(2, 1);
        let held_b = b.acquire().await;
        let (first, mut rx_a) = worker(0, &a);
        let (second, mut rx_b) = worker(1, &b);
        let (third, mut rx_other_a) = worker(0, &a);
        let workers = [first, second, third];
        let mut pending = scheduler(2);
        pending.ready.extend([0, 1, 2]);
        let now = Instant::now();
        let later = now + Duration::from_secs(60);
        for (batch, until) in pending.queue.iter_mut().zip([now, later]) {
            batch.attempts = 1;
            batch.avoid = Some((0, until));
        }
        let (_, deadline) = pending.dispatch(&workers).await;
        assert_eq!(deadline, Some(later));
        assert_eq!(rx_a.try_recv().unwrap().batch.index, 0);
        assert!(rx_other_a.try_recv().is_err());
        drop(held_b);
        let _ = pending.dispatch(&workers).await;
        let retry = rx_b.try_recv().unwrap();
        assert_eq!((retry.batch.index, retry.batch.attempts), (1, 1));
        assert!(pending.queue.is_empty());
    }

    #[tokio::test]
    async fn retry_returns_to_original_service_after_grace_and_stops_at_two() {
        let pool = PoolConcurrency::default();
        let a = pool.bind_service(1, 1);
        let (only, mut assignments) = worker(0, &a);
        let workers = [only];
        let (tx, rx) = unbounded_channel();
        let respond = async {
            tx.send(WorkerEvent::Ready(0)).unwrap();
            let mut failed_at = None;
            for attempt in 0..2 {
                let Assignment { batch, permit } = assignments.recv().await.unwrap();
                assert_eq!(batch.attempts, attempt);
                if let Some(at) = failed_at {
                    assert!(Instant::now() >= at + REROUTE_GRACE);
                }
                drop(permit);
                failed_at = Some(Instant::now());
                tx.send(WorkerEvent::Outcome {
                    worker: 0,
                    batch,
                    result: Err("failed".into()),
                })
                .unwrap();
                tx.send(WorkerEvent::Ready(0)).unwrap();
            }
        };
        let ((_, errors), ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(scheduler(1).run(&workers, rx), respond)
        })
        .await
        .unwrap();
        assert_eq!(errors, ["batch 1: failed"]);
        assert_eq!(a.counts.lock().unwrap().0, 0);
    }

    #[tokio::test]
    async fn limit_increase_wakes_the_scheduler_after_publication() {
        let pool = PoolConcurrency::default();
        let service = pool.bind_service(1, 1);
        let _held = service.acquire().await;
        let (only, mut assignments) = worker(0, &service);
        let workers = [only];
        let (_tx, rx) = unbounded_channel();
        let mut pending = scheduler(1);
        pending.ready.push_back(0);
        let run = pending.run(&workers, rx);
        tokio::pin!(run);
        assert!(futures_util::poll!(&mut run).is_pending());
        let edit = pool.configuration.try_write().unwrap();
        pool.bind_service(1, 2);
        assert!(futures_util::poll!(&mut run).is_pending());
        assert!(assignments.try_recv().is_err());
        drop(edit);
        assert!(futures_util::poll!(&mut run).is_pending());
        drop(assignments.try_recv().unwrap());
        assert_eq!(service.counts.lock().unwrap().0, 1);
    }

    #[tokio::test]
    async fn worker_exit_settles_its_batch_while_a_peer_is_alive() {
        let pool = PoolConcurrency::default();
        let service = pool.bind_service(1, 1);
        let (first, mut first_rx) = worker(0, &service);
        let (second, mut second_rx) = worker(0, &service);
        let workers = [first, second];
        let (tx, rx) = unbounded_channel();
        tx.send(WorkerEvent::Ready(0)).unwrap();
        tx.send(WorkerEvent::Ready(1)).unwrap();
        let run = scheduler(2).run(&workers, rx);
        tokio::pin!(run);
        assert!(futures_util::poll!(&mut run).is_pending());
        drop(first_rx.try_recv().unwrap());
        drop(WorkerExit(0, tx.clone()));
        assert!(futures_util::poll!(&mut run).is_pending());
        let Assignment { batch, permit } = second_rx.try_recv().unwrap();
        assert_eq!(batch.index, 1);
        drop(permit);
        tx.send(WorkerEvent::Outcome {
            worker: 1,
            batch,
            result: Ok(Vec::new()),
        })
        .unwrap();
        let (_, errors) = timeout(Duration::from_secs(5), run).await.unwrap();
        assert_eq!(errors, ["batch 1: AI service worker stopped"]);
        assert_eq!(service.counts.lock().unwrap().0, 0);
    }

    #[tokio::test]
    async fn stopped_workers_settle_failed_sends_and_all_outstanding_batches() {
        for disconnected in [true, false] {
            let pool = PoolConcurrency::default();
            let service = pool.bind_service(1, 1);
            let (only, assignments) = worker(0, &service);
            let mut receiver = Some(assignments);
            if disconnected {
                drop(receiver.take());
            }
            let (tx, rx) = unbounded_channel();
            tx.send(WorkerEvent::Ready(0)).unwrap();
            drop(tx);
            let (_, mut errors) = timeout(Duration::from_secs(5), scheduler(2).run(&[only], rx))
                .await
                .unwrap();
            errors.sort();
            assert_eq!(
                errors,
                [
                    "batch 1: AI service worker stopped",
                    "batch 2: AI service worker stopped"
                ]
            );
            assert_eq!(service.counts.lock().unwrap().0, usize::from(!disconnected));
            drop(receiver);
            assert_eq!(service.counts.lock().unwrap().0, 0);
        }
    }

    fn service_body(name: &str, concurrency: i64) -> Json<PoolServiceBody> {
        Json(PoolServiceBody {
            name: name.into(),
            endpoint: "https://planner.invalid".into(),
            provider_id: None,
            secret: uuid::Uuid::new_v4().to_string(),
            model: "planner".into(),
            models: vec![],
            timeout_seconds: 10,
            concurrency,
            enabled: Some(true),
        })
    }

    #[tokio::test]
    async fn cancelling_admitted_update_still_publishes_limit_and_config_version() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("ai.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store).await;
        let created = create_pool_service(State(state.clone()), service_body("A", 2)).await;
        assert_eq!(created.status(), StatusCode::OK);
        let id = state.store.ai_pool_services().await.unwrap()[0].id;
        let bound = state.ai_concurrency.bind_service(id, 2);
        let held = bound.acquire().await;
        let version = state.store.config_version().await.unwrap();

        // On this single-threaded runtime the spawned edit cannot run until
        // we yield. Drop the handler as soon as it hands off the write guard.
        let update = update_pool_service(State(state.clone()), Path(id), service_body("A", 1));
        assert!(update.now_or_never().is_none());
        assert!(bound.acquire().now_or_never().is_none());
        let published = state.ai_concurrency.configuration.read().await;
        assert_eq!(state.store.config_version().await.unwrap(), version + 1);
        assert_eq!(
            state.store.ai_pool_services().await.unwrap()[0].concurrency,
            1
        );
        drop(published);
        assert!(bound.acquire().now_or_never().is_none());
        drop(held);
        assert!(bound.acquire().now_or_never().is_some());

        let toggle = set_pool_service_enabled(
            State(state.clone()),
            Path(id),
            Json(PoolEnabledBody { enabled: false }),
        );
        assert!(toggle.now_or_never().is_none());
        let _published = state.ai_concurrency.configuration.read().await;
        assert!(!state.store.ai_pool_services().await.unwrap()[0].enabled);
        assert_eq!(state.store.config_version().await.unwrap(), version + 2);
    }

    #[tokio::test]
    async fn enabled_only_route_preserves_edits_from_another_window() {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("ai.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store).await;
        let created = create_pool_service(State(state.clone()), service_body("Original", 2)).await;
        assert_eq!(created.status(), StatusCode::OK);
        let id = state.store.ai_pool_services().await.unwrap()[0].id;
        let bound = state.ai_concurrency.bind_service(id, 2);
        let mut revised = service_body("Revised", 8);
        revised.0.model = "v2".into();
        revised.0.models = vec!["v2".into()];
        revised.0.timeout_seconds = 90;
        let edited = update_pool_service(State(state.clone()), Path(id), revised).await;
        assert_eq!(edited.status(), StatusCode::OK);

        let app = routes().with_state(state.clone());
        let toggle = |body: Value| {
            app.clone().oneshot(
                Request::post(format!("/ai/pool/{id}/enabled"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
        };
        for body in [json!({}), json!({"enabled":false,"concurrency":2})] {
            assert_eq!(
                toggle(body).await.unwrap().status(),
                StatusCode::UNPROCESSABLE_ENTITY
            );
        }
        // A same-value retry can affect zero rows on MySQL.
        for enabled in [false, false, true] {
            let response = toggle(json!({"enabled":enabled})).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let saved = state.store.ai_pool_services().await.unwrap().pop().unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!(saved)
            );
            assert_eq!(saved.enabled, enabled);
            assert_eq!(saved.name, "Revised");
            assert_eq!(saved.model, "v2");
            assert_eq!(saved.models, ["v2"]);
            assert_eq!(saved.timeout_seconds, 90);
            assert_eq!(saved.concurrency, 8);
            assert_eq!(bound.counts.lock().unwrap().1, 8);
        }
        state.store.delete_ai_pool_service(id).await.unwrap();
        let missing = toggle(json!({"enabled":false})).await.unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        let bytes = axum::body::to_bytes(missing.into_body(), 4096)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&bytes).unwrap()["error"]["code"],
            "ai_pool_service_not_found"
        );
    }

    #[tokio::test]
    async fn sqlite_replacement_rejects_stale_toggles_and_gets_independent_permits() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("ai.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store).await;
        let create = async |name: &str, limit| {
            let response =
                create_pool_service(State(state.clone()), service_body(name, limit)).await;
            assert_eq!(response.status(), StatusCode::OK);
            state.store.ai_pool_services().await.unwrap().pop().unwrap()
        };
        let pool = &state.ai_concurrency;
        let a = create("A", 1).await;
        let old = pool.bind_service(a.id, a.concurrency as usize);
        let held = old.acquire().await;
        let deleted = delete_pool_service(State(state.clone()), Path(a.id)).await;
        assert_eq!(deleted.status(), StatusCode::OK);
        let b = create("B", 2).await;
        assert_ne!(b.id, a.id);
        let version = state.store.config_version().await.unwrap();
        let stale = set_pool_service_enabled(
            State(state.clone()),
            Path(a.id),
            Json(PoolEnabledBody { enabled: false }),
        )
        .await;
        assert_eq!(stale.status(), StatusCode::NOT_FOUND);
        assert!(state.store.ai_pool_services().await.unwrap()[0].enabled);
        assert_eq!(state.store.config_version().await.unwrap(), version);

        let current = pool.bind_service(b.id, b.concurrency as usize);
        let acquire = || current.acquire().now_or_never();
        let first = acquire().expect("A's in-flight work must not block B");
        let second = acquire().expect("B must get its configured second slot");
        drop(held);
        let _late_batch = old.acquire().now_or_never().unwrap();
        assert!(acquire().is_none());

        let updated =
            update_pool_service(State(state.clone()), Path(b.id), service_body("B", 1)).await;
        assert_eq!(updated.status(), StatusCode::OK);
        drop(first);
        assert!(acquire().is_none());
        drop(second);
        assert!(acquire().is_some());
    }

    #[tokio::test]
    async fn service_permits_are_shared_and_follow_live_limit_changes() {
        let pool = PoolConcurrency::default();
        let service = pool.bind_service(7, 1);
        let first = service.acquire().await;
        let other_request = pool.bind_service(7, 1);
        let second_request = other_request.acquire();
        tokio::pin!(second_request);
        assert!(futures_util::poll!(&mut second_request).is_pending());
        // A different service is independent of the saturated service.
        let other_service = pool.bind_service(8, 1).acquire().await;
        let stale = pool.bind_service(7, 2);
        let second = second_request.await;
        pool.bind_service(7, 1);
        // An already bound worker cannot restore its old limit.
        let next = stale.acquire();
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(first);
        assert!(futures_util::poll!(&mut next).is_pending());
        drop(second);
        let next = next.await;
        drop(next);
        drop(other_service);
        // A cancelled waiter owns no slot and cannot strand the next attempt.
        let held = service.acquire().await;
        let mut cancelled = Box::pin(service.acquire());
        assert!(futures_util::poll!(&mut cancelled).is_pending());
        drop(cancelled);
        drop(held);
        let _replacement = service.acquire().await;
    }
}

#[cfg(test)]
mod proposal_tests {
    use super::*;

    #[test]
    fn pattern_cap_counts_only_unique_valid_aliases_in_order() {
        let provider = Provider {
            id: 1,
            name: "relay".into(),
            protocol: ProviderProtocol::OpenAI,
            endpoint: String::new(),
            models: vec!["model".into()],
            key_count: 1,
            group_id: String::new(),
            enabled: true,
            plugin_id: None,
            proxy_pool_id: None,
            rewrite: Default::default(),
        };
        let sanitize = |patterns: Value| {
            let routes = sanitize_proposals(
                vec![json!({
                    "slug": "route",
                    "candidates": [{"provider_id": 1, "model": "model"}],
                    "patterns": patterns
                })],
                std::slice::from_ref(&provider),
                &std::collections::HashMap::from([((1, "model".into()), "model".into())]),
                &mut Default::default(),
            );
            routes[0]["patterns"].clone()
        };
        assert_eq!(
            sanitize(json!([" a ", "b", "a", "c", "d", "e", "f", "g", "h", "i"])),
            json!(["a", "b", "c", "d", "e", "f", "g", "h"])
        );
        assert_eq!(sanitize(json!([null, " ", " x ", "x"])), json!(["x"]));
        assert_eq!(sanitize(json!([null, " "])), json!(["route"]));
    }
}

#[cfg(test)]
mod slug_tests {
    use super::slugify;

    /// A generated route keeps the dots of the model name it was proposed
    /// for: callers ask for `glm-5.3`, and a route named `glm-5-3` does not
    /// answer (issue #33).
    #[test]
    fn slugify_keeps_dots_and_stays_a_valid_route_id() {
        assert_eq!(slugify("GLM 5.3 Flash"), "glm-5.3-flash");
        assert_eq!(slugify("qwen3.5-397b-a17b"), "qwen3.5-397b-a17b");
        assert_eq!(slugify(".gpt-4.1."), "gpt-4.1");
        assert_eq!(slugify("..."), "ai-route");
    }
}
