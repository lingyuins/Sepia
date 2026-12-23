use crate::{
    ClientKey,
    crypto::{KeyStore, password_hash, random_token, token_hash, verify_password},
};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::{Row, any::AnyPoolOptions};
use std::collections::HashSet;
use std::path::Path;
use zeroize::Zeroizing;

#[derive(Deserialize)]
pub struct ProviderKeyReplacement {
    pub key_id: i64,
    pub secret: String,
}

pub struct ProviderEndpointSave {
    /// Missing: legacy positional reconciliation; null: new row; value: retain id.
    pub id: Option<Option<i64>>,
    pub endpoint: String,
    pub keys: Vec<(String, Option<Vec<String>>)>,
}

pub struct ProviderCreateOptions<'a> {
    pub enabled: bool,
    pub group: &'a str,
    pub proxy_pool_id: Option<i64>,
    pub endpoints: &'a [ProviderEndpointSave],
}

pub struct RouteCreateOptions<'a> {
    pub enabled: bool,
    pub strategy: &'a str,
    pub weights: &'a [i64],
    pub max_attempts: Option<i64>,
}

#[derive(Default)]
pub struct ClientKeySaveOptions<'a> {
    pub mcp_enabled: Option<bool>,
    pub mcp_write: Option<bool>,
    pub enabled: Option<bool>,
    pub policy: Option<&'a crate::policy::ClientPolicy>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderProtocol {
    OpenAI,
    Anthropic,
    Gemini,
    #[serde(rename = "openai-responses")]
    OpenAIResponses,
    #[serde(rename = "openai-chat-first")]
    OpenAIChatFirst,
    #[serde(rename = "openai-chat-only")]
    OpenAIChatOnly,
    #[serde(rename = "openai-responses-only")]
    OpenAIResponsesOnly,
}
impl ProviderProtocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAI => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenAIResponses => "openai-responses",
            Self::OpenAIChatFirst => "openai-chat-first",
            Self::OpenAIChatOnly => "openai-chat-only",
            Self::OpenAIResponsesOnly => "openai-responses-only",
        }
    }
    pub(crate) fn parse(value: &str) -> Result<Self, String> {
        match value {
            "openai" => Ok(Self::OpenAI),
            "anthropic" => Ok(Self::Anthropic),
            "gemini" => Ok(Self::Gemini),
            "openai-responses" => Ok(Self::OpenAIResponses),
            "openai-chat-first" => Ok(Self::OpenAIChatFirst),
            "openai-chat-only" => Ok(Self::OpenAIChatOnly),
            "openai-responses-only" => Ok(Self::OpenAIResponsesOnly),
            _ => Err("unknown provider protocol".into()),
        }
    }

    pub fn is_openai(self) -> bool {
        matches!(
            self,
            Self::OpenAI
                | Self::OpenAIResponses
                | Self::OpenAIChatFirst
                | Self::OpenAIChatOnly
                | Self::OpenAIResponsesOnly
        )
    }
}
fn provider_key_models(
    key_scopes: &[(String, Vec<String>)],
    secret: &str,
) -> Result<Option<String>, String> {
    key_scopes
        .iter()
        .find(|(key, _)| key == secret)
        .map(|(_, models)| serde_json::to_string(models))
        .transpose()
        .map_err(|e| e.to_string())
}

/// Parse one stored rewrite column (a JSON array) into its typed rule list.
/// An empty/blank column yields an empty list; malformed JSON is an error.
fn parse_rewrite_column<T: serde::de::DeserializeOwned>(raw: String) -> Result<Vec<T>, String> {
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&raw).map_err(|e| format!("invalid rewrite column: {e}"))
}

#[derive(Debug, Clone)]
pub struct NewProvider {
    pub name: String,
    pub protocol: ProviderProtocol,
    pub endpoint: String,
    pub models: Vec<String>,
    pub plugin_id: Option<String>,
    /// `single` (one address) or `unified` (several addresses, one model set).
    pub mode: String,
    /// Built-in outbound request rewriting (headers/params/prompt/defaults).
    pub rewrite: crate::rewrite::RewriteConfig,
}

/// The first upstream secret plus per-key model scopes, for the keyed
/// provider-creation path. `None` means a keyless provider.
type ProviderKeys<'a> = (&'a str, &'a [(String, Vec<String>)]);
#[derive(Debug, Clone)]
pub struct Provider {
    pub id: i64,
    pub name: String,
    pub protocol: ProviderProtocol,
    pub endpoint: String,
    pub models: Vec<String>,
    pub key_count: i64,
    pub group_id: String,
    pub enabled: bool,
    pub plugin_id: Option<String>,
    /// Optional outbound proxy pool; `None` connects directly.
    pub proxy_pool_id: Option<i64>,
    /// Built-in outbound request rewriting (headers/params/prompt/defaults).
    pub rewrite: crate::rewrite::RewriteConfig,
}
#[derive(Debug, Clone)]
pub struct ProviderEndpoint {
    pub id: i64,
    pub endpoint: String,
}
#[derive(Debug, Clone)]
pub struct ProviderKeyInfo {
    pub id: i64,
    pub models: Option<Vec<String>>,
    pub endpoint_id: Option<i64>,
}
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProviderMonitor {
    pub provider_id: i64,
    pub enabled: bool,
    pub interval_seconds: i64,
    pub timeout_seconds: i64,
    pub failure_threshold: i64,
    pub recovery_threshold: i64,
    pub status: String,
    pub consecutive_failures: i64,
    pub consecutive_successes: i64,
    pub last_checked_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_error: String,
    pub last_latency_ms: Option<i64>,
}
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProviderMonitorCheck {
    pub provider_id: i64,
    pub checked_at: String,
    pub status: String,
    pub latency_ms: Option<i64>,
    pub error: String,
}
#[derive(Debug, Clone)]
pub struct NewRoute {
    pub slug: String,
    pub name: String,
    pub description: String,
    pub patterns: Vec<String>,
    pub provider_id: i64,
    pub model: String,
    pub is_default: bool,
    pub list_members: bool,
    pub candidates: Vec<(i64, String)>,
    /// Built-in outbound request rewriting; overrides the provider's rules.
    pub rewrite: crate::rewrite::RewriteConfig,
}
#[derive(Debug, Clone)]
pub struct Route {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub description: String,
    pub patterns: Vec<String>,
    pub is_default: bool,
    pub list_members: bool,
    pub enabled: bool,
    pub candidates: Vec<(i64, String)>,
    /// Built-in candidate ordering algorithm (see `crate::strategy`).
    pub strategy: String,
    /// Per-route attempt-budget override: None inherits the gateway setting,
    /// Some(0) retries all candidates in rounds until success, Some(1-64) is a
    /// fixed budget for this route only.
    pub max_attempts: Option<i64>,
    /// Per-candidate weights, parallel to `candidates`; default 1.
    pub weights: Vec<i64>,
    /// Built-in outbound request rewriting; overrides the provider's rules.
    pub rewrite: crate::rewrite::RewriteConfig,
}
#[derive(Clone)]
pub struct UpsertClientKey {
    pub name: String,
    pub models: Vec<String>,
    pub token_limit: i64,
    pub max_amount_micros: i64,
    pub rpm: i64,
    pub tpm: i64,
    pub expires_at: Option<String>,
    pub secret: Option<String>,
}
/// The struct may be logged, so the secret is never shown by `Debug`.
impl std::fmt::Debug for UpsertClientKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("UpsertClientKey")
            .field("name", &self.name)
            .field("models", &self.models)
            .field("token_limit", &self.token_limit)
            .field("max_amount_micros", &self.max_amount_micros)
            .field("rpm", &self.rpm)
            .field("tpm", &self.tpm)
            .field("expires_at", &self.expires_at)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct ChannelGroup {
    pub id: String,
    pub name: String,
    pub description: String,
}
pub struct CreatedClientKey {
    pub id: i64,
    pub plaintext: String,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserRole {
    Admin,
    Editor,
    Viewer,
}
impl UserRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admin => "admin",
            Self::Editor => "editor",
            Self::Viewer => "viewer",
        }
    }
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "admin" => Ok(Self::Admin),
            "editor" => Ok(Self::Editor),
            "viewer" => Ok(Self::Viewer),
            _ => Err("unknown user role".into()),
        }
    }
    pub fn can_edit(self) -> bool {
        matches!(self, Self::Admin | Self::Editor)
    }
}
#[derive(Debug, Clone)]
pub struct User {
    pub id: i64,
    pub username: String,
    pub role: UserRole,
    pub created_at: String,
}
#[derive(Debug, Clone)]
pub struct PasskeyInfo {
    pub id: i64,
    pub name: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
}
#[derive(Debug, Clone)]
pub struct AdminSession {
    pub username: String,
    pub role: UserRole,
}
#[derive(Debug, Clone)]
pub struct PluginRecord {
    pub id: String,
    pub name: String,
    pub version: String,
    pub enabled: bool,
    pub status: String,
    pub manifest: crate::plugin::Manifest,
    pub config: Value,
    pub wasm: Vec<u8>,
    pub ui_bundle: Value,
    pub sha256: String,
    pub installed_at: String,
    pub updated_at: String,
}
#[derive(Clone)]
pub struct Store {
    pub(crate) pool: crate::database::DatabasePool,
}
impl Store {
    pub async fn acquire_instance_lock(
        &self,
    ) -> Result<Option<crate::database::InstanceLock>, String> {
        self.pool.acquire_instance_lock().await
    }
    pub fn maintenance(&self) -> crate::maintenance::Maintenance {
        self.pool.maintenance().clone()
    }
    pub async fn connect(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| e.to_string())?;
        }
        let path = path
            .to_string_lossy()
            .replace('\\', "/")
            .replace(' ', "%20");
        #[cfg(windows)]
        let url = format!("sqlite:///{}?mode=rwc", path.trim_start_matches('/'));
        #[cfg(not(windows))]
        let url = format!("sqlite://{}?mode=rwc", path);
        Self::connect_url(&url).await
    }

    pub async fn connect_url(url: &str) -> Result<Self, String> {
        let kind = crate::database::DatabaseKind::from_url(url)?;
        crate::database::install_drivers();
        let pool = AnyPoolOptions::new()
            .max_connections(8)
            .after_connect(move |connection, _| {
                Box::pin(async move {
                    use sqlx::Executor;
                    match kind {
                        crate::database::DatabaseKind::Sqlite => {
                            connection.execute("PRAGMA foreign_keys = ON").await?;
                            connection.execute("PRAGMA journal_mode = WAL").await?;
                            connection.execute("PRAGMA synchronous = NORMAL").await?;
                        }
                        crate::database::DatabaseKind::Postgres => {
                            connection.execute("SET TIME ZONE 'UTC'").await?;
                        }
                        crate::database::DatabaseKind::MySql => {
                            connection.execute("SET time_zone = '+00:00'").await?;
                            connection
                                .execute("SET SESSION TRANSACTION ISOLATION LEVEL READ COMMITTED")
                                .await?;
                            connection
                                .execute(
                                    "SET SESSION sql_mode = CONCAT(@@sql_mode, ',PIPES_AS_CONCAT')",
                                )
                                .await?;
                        }
                    }
                    Ok(())
                })
            })
            .connect(url)
            .await
            .map_err(|e| e.to_string())?;
        let pool = crate::database::DatabasePool::new(pool, kind);
        match kind {
            crate::database::DatabaseKind::Sqlite => {
                crate::MIGRATIONS
                    .run(pool.raw())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            crate::database::DatabaseKind::Postgres => {
                crate::POSTGRES_MIGRATIONS
                    .run(pool.raw())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            crate::database::DatabaseKind::MySql => {
                crate::MYSQL_MIGRATIONS
                    .run(pool.raw())
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(Self { pool })
    }
    pub async fn verify_keystore(&self, keys: &KeyStore) -> Result<(), String> {
        let marker = sqlx::query("SELECT nonce, ciphertext FROM keystore_metadata WHERE id = 1")
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        match marker {
            Some(marker) => {
                let nonce: String = sqlx::Row::get(&marker, "nonce");
                let ciphertext: String = sqlx::Row::get(&marker, "ciphertext");
                match keys.decrypt(&nonce, &ciphertext) {
                    Ok(value) if &*value == "sepia-key-check-v1" => Ok(()),
                    _ => Err("master key cannot decrypt existing credentials".into()),
                }
            }
            None => {
                let (nonce, ciphertext) = keys.encrypt("sepia-key-check-v1")?;
                sqlx::query(
                    "INSERT INTO keystore_metadata (id, nonce, ciphertext) VALUES (1, ?, ?)",
                )
                .bind(nonce)
                .bind(ciphertext)
                .execute(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
                Ok(())
            }
        }
    }

    pub async fn initialized(&self) -> Result<bool, String> {
        Ok(sqlx::query("SELECT 1 FROM admins LIMIT 1")
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .is_some())
    }
    pub async fn bootstrap(
        &self,
        username: &str,
        password: &str,
        supplied_token: &str,
        expected_token: &str,
    ) -> Result<(), String> {
        if self.initialized().await? {
            return Ok(());
        }
        if supplied_token != expected_token {
            return Err("invalid bootstrap token".into());
        }
        if username.trim().is_empty() || password.len() < 8 {
            return Err("username and a password of at least 8 characters required".into());
        }
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        if sqlx::query("SELECT 1 FROM admins LIMIT 1")
            .fetch_optional(&mut transaction)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Ok(());
        }
        let hash = password_hash(password)?;
        let created_at = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO admins (id, username, password_hash, created_at) VALUES (1, ?, ?, ?)",
        )
        .bind(username)
        .bind(&hash)
        .bind(&created_at)
        .execute(&mut transaction)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO users (username, password_hash, role, webauthn_user_id, created_at) VALUES (?, ?, 'admin', ?, ?)",
        )
        .bind(username)
        .bind(&hash)
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(&created_at)
        .execute(&mut transaction)
        .await
        .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())
    }
    pub async fn login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<(String, UserRole), String> {
        static VERIFICATIONS: std::sync::LazyLock<std::sync::Arc<tokio::sync::Semaphore>> =
            std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Semaphore::new(4)));
        let permit = VERIFICATIONS
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        self.login_bounded(username, password, permit).await
    }
    /// Verifies a console password inside the caller's blocking permit and
    /// returns the role plus the stored hash. It has no session side effect, so
    /// second-factor enrollment can re-check the current password without
    /// minting another session; `login_bounded` builds the session from it.
    pub(crate) async fn verify_console_password_bounded(
        &self,
        username: &str,
        password: &str,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<(UserRole, String), String> {
        let row = sqlx::query("SELECT password_hash, role FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("invalid credentials")?;
        let hash: String = row.get("password_hash");
        let candidate = password.to_owned();
        let (verified, hash) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            (verify_password(&hash, &candidate), hash)
        })
        .await
        .map_err(|e| e.to_string())?;
        if !verified {
            return Err("invalid credentials".into());
        }
        let role = UserRole::parse(&row.get::<String, _>("role"))?;
        Ok((role, hash))
    }
    pub(crate) async fn login_bounded(
        &self,
        username: &str,
        password: &str,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> Result<(String, UserRole), String> {
        let (role, hash) = self
            .verify_console_password_bounded(username, password, permit)
            .await?;
        let token = self.login_token_for_password(username, &hash).await?;
        Ok((token, role))
    }
    async fn login_token_for_password(&self, username: &str, hash: &str) -> Result<String, String> {
        let token = random_token("sepia_session_");
        let result = sqlx::query("INSERT INTO sessions (token_hash, username, expires_at) SELECT ?, username, ? FROM users WHERE username = ? AND password_hash = ?")
            .bind(token_hash(&token))
            .bind((Utc::now() + chrono::Duration::hours(12)).to_rfc3339())
            .bind(username)
            .bind(hash)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("invalid credentials".into());
        }
        Ok(token)
    }
    pub async fn session(&self, token: &str) -> Result<Option<AdminSession>, String> {
        let Some(row) = sqlx::query(
            "SELECT sessions.username, sessions.expires_at, users.role FROM sessions JOIN users ON users.username = sessions.username WHERE sessions.token_hash = ?",
        )
        .bind(token_hash(token))
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        if DateTime::parse_from_rfc3339(&row.get::<String, _>("expires_at"))
            .map_err(|e| e.to_string())?
            < Utc::now()
        {
            return Ok(None);
        }
        Ok(Some(AdminSession {
            username: row.get("username"),
            role: UserRole::parse(&row.get::<String, _>("role"))?,
        }))
    }
    pub async fn logout(&self, token: &str) -> Result<(), String> {
        sqlx::query("DELETE FROM sessions WHERE token_hash = ?")
            .bind(token_hash(token))
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn users(&self) -> Result<Vec<User>, String> {
        let rows = sqlx::query("SELECT id, username, role, created_at FROM users ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        rows.iter()
            .map(|row| {
                Ok(User {
                    id: row.get("id"),
                    username: row.get("username"),
                    role: UserRole::parse(&row.get::<String, _>("role"))?,
                    created_at: row.get("created_at"),
                })
            })
            .collect()
    }
    pub async fn create_user(
        &self,
        username: &str,
        password: &str,
        role: UserRole,
    ) -> Result<User, String> {
        let username = username.trim();
        if username.is_empty() || password.len() < 8 {
            return Err("username and a password of at least 8 characters required".into());
        }
        if sqlx::query("SELECT 1 FROM users WHERE username = ?")
            .bind(username)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .is_some()
        {
            return Err("username already exists".into());
        }
        let created_at = Utc::now().to_rfc3339();
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO users (username, password_hash, role, webauthn_user_id, created_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(username)
            .bind(password_hash(password)?)
            .bind(role.as_str())
            .bind(uuid::Uuid::new_v4().to_string())
            .bind(&created_at),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(User {
            id,
            username: username.into(),
            role,
            created_at,
        })
    }
    async fn last_admin_guard(
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        id: i64,
    ) -> Result<(), String> {
        let row = sqlx::query(
            "SELECT role, (SELECT COUNT(*) FROM users WHERE role = 'admin') AS admins FROM users WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("user not found")?;
        if row.get::<String, _>("role") == "admin" && row.get::<i64, _>("admins") <= 1 {
            return Err("cannot remove the last administrator".into());
        }
        Ok(())
    }
    pub async fn set_user_role(&self, id: i64, role: UserRole) -> Result<(), String> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        if role != UserRole::Admin {
            Self::last_admin_guard(&mut transaction, id).await?;
        }
        let result = sqlx::query("UPDATE users SET role = ? WHERE id = ?")
            .bind(role.as_str())
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("user not found".into());
        }
        transaction.commit().await.map_err(|e| e.to_string())
    }
    pub async fn reset_user_password(&self, id: i64, password: &str) -> Result<(), String> {
        if password.len() < 8 {
            return Err("a password of at least 8 characters required".into());
        }
        let hash = password_hash(password)?;
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let result = sqlx::query("UPDATE users SET password_hash = ? WHERE id = ?")
            .bind(hash)
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("user not found".into());
        }
        sqlx::query(
            "DELETE FROM sessions WHERE username = (SELECT username FROM users WHERE id = ?)",
        )
        .bind(id)
        .execute(&mut transaction)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM webauthn_challenges WHERE user_id = ? AND kind = 'register'")
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())
    }
    pub async fn delete_user(&self, id: i64) -> Result<(), String> {
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        Self::last_admin_guard(&mut transaction, id).await?;
        let username: String = sqlx::query("SELECT username FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut transaction)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("user not found")?
            .get("username");
        sqlx::query("DELETE FROM sessions WHERE username = ?")
            .bind(&username)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())
    }
    pub async fn user_by_name(&self, username: &str) -> Result<Option<User>, String> {
        let Some(row) =
            sqlx::query("SELECT id, username, role, created_at FROM users WHERE username = ?")
                .bind(username)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        Ok(Some(User {
            id: row.get("id"),
            username: row.get("username"),
            role: UserRole::parse(&row.get::<String, _>("role"))?,
            created_at: row.get("created_at"),
        }))
    }
    pub async fn passkey_user(&self, id: i64) -> Result<(String, String, Vec<Vec<u8>>), String> {
        let row = sqlx::query("SELECT username, webauthn_user_id FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("user not found")?;
        let username: String = row.get("username");
        let handle: String = row.get("webauthn_user_id");
        let credentials =
            sqlx::query("SELECT credential FROM webauthn_credentials WHERE user_id = ?")
                .bind(id)
                .fetch_all(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        let mut ids = Vec::new();
        for row in &credentials {
            let value: serde_json::Value =
                serde_json::from_str(&row.get::<String, _>("credential"))
                    .map_err(|e| e.to_string())?;
            let encoded = value["cred_id"]
                .as_str()
                .ok_or("stored passkey is malformed")?;
            ids.push(
                base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, encoded)
                    .map_err(|e| e.to_string())?,
            );
        }
        Ok((username, handle, ids))
    }
    pub async fn passkey_user_by_handle(
        &self,
        handle: &str,
    ) -> Result<Option<(User, Vec<String>)>, String> {
        let Some(row) = sqlx::query(
            "SELECT id, username, role, created_at FROM users WHERE webauthn_user_id = ?",
        )
        .bind(handle)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        let user = User {
            id: row.get("id"),
            username: row.get("username"),
            role: UserRole::parse(&row.get::<String, _>("role"))?,
            created_at: row.get("created_at"),
        };
        let rows = sqlx::query("SELECT credential FROM webauthn_credentials WHERE user_id = ?")
            .bind(user.id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Some((
            user,
            rows.iter().map(|row| row.get("credential")).collect(),
        )))
    }
    pub async fn passkeys(&self, user_id: i64) -> Result<Vec<PasskeyInfo>, String> {
        let rows = sqlx::query(
            "SELECT id, name, created_at, last_used_at FROM webauthn_credentials WHERE user_id = ? ORDER BY id",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .iter()
            .map(|row| PasskeyInfo {
                id: row.get("id"),
                name: row.get("name"),
                created_at: row.get("created_at"),
                last_used_at: row.get("last_used_at"),
            })
            .collect())
    }
    pub async fn add_passkey(
        &self,
        user_id: i64,
        name: &str,
        credential: &str,
    ) -> Result<PasskeyInfo, String> {
        let created_at = Utc::now().to_rfc3339();
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO webauthn_credentials (user_id, name, credential, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(user_id)
            .bind(name)
            .bind(credential)
            .bind(&created_at),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(PasskeyInfo {
            id,
            name: name.into(),
            created_at,
            last_used_at: None,
        })
    }
    pub async fn delete_passkey(&self, user_id: i64, id: i64) -> Result<(), String> {
        let result = sqlx::query("DELETE FROM webauthn_credentials WHERE id = ? AND user_id = ?")
            .bind(id)
            .bind(user_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("passkey not found".into());
        }
        Ok(())
    }
    pub async fn update_passkey(
        &self,
        user_id: i64,
        cred_id: &[u8],
        credential: &str,
    ) -> Result<(), String> {
        let expression = match self.pool.kind() {
            crate::database::DatabaseKind::Sqlite => "json_extract(credential, '$.cred_id')",
            crate::database::DatabaseKind::Postgres => "(credential::json ->> 'cred_id')",
            crate::database::DatabaseKind::MySql => {
                "JSON_UNQUOTE(JSON_EXTRACT(credential, '$.cred_id'))"
            }
        };
        let statement = format!(
            "UPDATE webauthn_credentials SET credential = ?, last_used_at = ? WHERE user_id = ? AND {expression} = ?"
        );
        let result = sqlx::query(&statement)
            .bind(credential)
            .bind(Utc::now().to_rfc3339())
            .bind(user_id)
            .bind(base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                cred_id,
            ))
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("passkey not found".into());
        }
        Ok(())
    }
    pub async fn create_passkey_challenge(
        &self,
        kind: &str,
        user_id: Option<i64>,
        state: &str,
    ) -> Result<String, String> {
        // Expired rows are never taken again; drop them so unauthenticated
        // login-options calls cannot grow the table without bound.
        let _ = sqlx::query("DELETE FROM webauthn_challenges WHERE expires_at < ?")
            .bind(Utc::now().to_rfc3339())
            .execute(&self.pool)
            .await;
        let token = random_token("sepia_wa_");
        sqlx::query(
            "INSERT INTO webauthn_challenges (token_hash, kind, user_id, state, expires_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(token_hash(&token))
        .bind(kind)
        .bind(user_id)
        .bind(state)
        .bind((Utc::now() + chrono::Duration::minutes(5)).to_rfc3339())
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(token)
    }
    pub async fn take_passkey_challenge(
        &self,
        token: &str,
        kind: &str,
    ) -> Result<Option<(Option<i64>, String)>, String> {
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let Some(row) = sqlx::query(
            "SELECT kind, user_id, state, expires_at FROM webauthn_challenges WHERE token_hash = ?",
        )
        .bind(token_hash(token))
        .fetch_optional(&mut transaction)
        .await
        .map_err(|e| e.to_string())?
        else {
            return Ok(None);
        };
        sqlx::query("DELETE FROM webauthn_challenges WHERE token_hash = ?")
            .bind(token_hash(token))
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        if row.get::<String, _>("kind") != kind
            || DateTime::parse_from_rfc3339(&row.get::<String, _>("expires_at"))
                .map_err(|e| e.to_string())?
                < Utc::now()
        {
            return Ok(None);
        }
        Ok(Some((row.get("user_id"), row.get("state"))))
    }
    pub async fn login_token(&self, username: &str) -> Result<String, String> {
        let token = random_token("sepia_session_");
        sqlx::query("INSERT INTO sessions (token_hash, username, expires_at) VALUES (?, ?, ?)")
            .bind(token_hash(&token))
            .bind(username)
            .bind((Utc::now() + chrono::Duration::hours(12)).to_rfc3339())
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(token)
    }
    pub async fn create_provider(
        &self,
        input: NewProvider,
        secret: &str,
        key_scopes: &[(String, Vec<String>)],
        key_store: &KeyStore,
    ) -> Result<Provider, String> {
        self.insert_provider(
            input,
            Some((secret, key_scopes)),
            Some(key_store),
            true,
            "official",
        )
        .await
    }
    /// Creates a provider with no upstream key at all. MCP-managed channels use
    /// this: an empty secret must never become an encrypted phantom key, and a
    /// keyless provider simply cannot serve inference until the console adds a
    /// key. Unified channels need a key per address, so they stay console-only.
    pub async fn create_provider_without_keys(
        &self,
        input: NewProvider,
    ) -> Result<Provider, String> {
        self.create_provider_without_keys_with_options(input, true, "official")
            .await
    }
    pub async fn create_provider_without_keys_with_options(
        &self,
        input: NewProvider,
        enabled: bool,
        group: &str,
    ) -> Result<Provider, String> {
        if input.mode != "single" {
            return Err("only single-address providers can be created without keys".into());
        }
        self.insert_provider(input, None, None, enabled, group)
            .await
    }
    /// Shared provider insertion. `keys`/`key_store` are `None` for the keyless
    /// path, so no encryption happens and no provider_keys row is written.
    async fn insert_provider(
        &self,
        input: NewProvider,
        keys: Option<ProviderKeys<'_>>,
        key_store: Option<&KeyStore>,
        enabled: bool,
        group: &str,
    ) -> Result<Provider, String> {
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let id = self
            .insert_provider_tx(&mut transaction, input, keys, key_store, enabled, group)
            .await?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        self.provider(id).await
    }

    pub async fn create_provider_configuration(
        &self,
        input: NewProvider,
        options: ProviderCreateOptions<'_>,
        key_store: &KeyStore,
    ) -> Result<(i64, i64), String> {
        crate::updates::validate_provider_fields(
            &input.name,
            &input.endpoint,
            &input.models,
            input.plugin_id.as_deref(),
            &input.mode,
        )?;
        for endpoint in options.endpoints {
            crate::updates::validate_provider_endpoint(
                &endpoint.endpoint,
                input.plugin_id.as_deref(),
            )?;
        }
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let id = self
            .insert_provider_tx(
                &mut transaction,
                input,
                None,
                None,
                options.enabled,
                options.group,
            )
            .await?;
        sqlx::query("UPDATE providers SET proxy_pool_id = ? WHERE id = ?")
            .bind(options.proxy_pool_id)
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        Self::save_provider_endpoints_tx(&mut transaction, id, options.endpoints, key_store)
            .await?;
        let key_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM provider_keys WHERE provider_id = ? AND disabled = 0",
        )
        .bind(id)
        .fetch_one(&mut transaction)
        .await
        .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok((id, key_count))
    }

    async fn insert_provider_tx(
        &self,
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        input: NewProvider,
        keys: Option<ProviderKeys<'_>>,
        key_store: Option<&KeyStore>,
        enabled: bool,
        group: &str,
    ) -> Result<i64, String> {
        crate::updates::validate_provider_fields(
            &input.name,
            &input.endpoint,
            &input.models,
            input.plugin_id.as_deref(),
            &input.mode,
        )?;
        sqlx::query("INSERT INTO channel_groups (id, name, description) VALUES ('official', 'Official', 'Built-in provider group') ON CONFLICT(id) DO NOTHING")
            .execute(&mut *transaction)
            .await
            .map_err(|e| e.to_string())?;
        let endpoint = input.endpoint.trim_end_matches('/');
        let headers_json =
            serde_json::to_string(&input.rewrite.headers).map_err(|e| e.to_string())?;
        let param_replace =
            serde_json::to_string(&input.rewrite.param_replace).map_err(|e| e.to_string())?;
        let prompt_replace =
            serde_json::to_string(&input.rewrite.prompt_replace).map_err(|e| e.to_string())?;
        let param_defaults =
            serde_json::to_string(&input.rewrite.param_defaults).map_err(|e| e.to_string())?;
        let id = crate::database::insert_id(
            &mut *transaction,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO providers (name, protocol, endpoint, plugin_id, mode, headers, param_replace, prompt_replace, param_defaults, enabled, group_id) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(input.name)
            .bind(input.protocol.as_str())
            .bind(endpoint)
            .bind(input.plugin_id)
            .bind(input.mode)
            .bind(headers_json)
            .bind(param_replace)
            .bind(prompt_replace)
            .bind(param_defaults)
            .bind(enabled)
            .bind(group),
        )
        .await
        .map_err(|e| e.to_string())?;
        let endpoint_id = crate::database::insert_id(
            &mut *transaction,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO provider_endpoints (provider_id, endpoint, position) VALUES (?, ?, 0)",
            )
            .bind(id)
            .bind(endpoint),
        )
        .await
        .map_err(|e| e.to_string())?;
        for model in &input.models {
            sqlx::query("INSERT INTO provider_models (provider_id, model) VALUES (?, ?)")
                .bind(id)
                .bind(model)
                .execute(&mut *transaction)
                .await
                .map_err(|e| e.to_string())?;
        }
        // A model added after the last metadata sync must not wait for the
        // next sync to get its reference prices: backfill from the stored
        // catalog in the same transaction (configured prices stay untouched).
        Self::backfill_new_models(transaction, id, &input.models).await?;
        if let (Some((secret, key_scopes)), Some(key_store)) = (keys, key_store) {
            let (nonce, ciphertext) = key_store.encrypt(secret)?;
            sqlx::query("INSERT INTO provider_keys (provider_id, nonce, ciphertext, models, endpoint_id) VALUES (?, ?, ?, ?, ?)")
                .bind(id)
                .bind(nonce)
                .bind(ciphertext)
                .bind(provider_key_models(key_scopes, secret)?)
                .bind(endpoint_id)
                .execute(&mut *transaction)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(id)
    }
    pub async fn provider(&self, id: i64) -> Result<Provider, String> {
        self.providers()
            .await?
            .into_iter()
            .find(|provider| provider.id == id)
            .ok_or("provider not found".into())
    }
    pub async fn route_by_id(&self, id: i64) -> Result<Option<Route>, String> {
        Ok(self
            .routes()
            .await?
            .into_iter()
            .find(|route| route.id == id))
    }
    pub async fn providers(&self) -> Result<Vec<Provider>, String> {
        let rows = sqlx::query("SELECT p.id, p.name, p.protocol, p.endpoint, p.group_id, p.enabled, p.plugin_id, p.headers, p.param_replace, p.prompt_replace, p.param_defaults, p.proxy_pool_id, COUNT(k.id) key_count FROM providers p LEFT JOIN provider_keys k ON k.provider_id = p.id AND k.disabled = 0 GROUP BY p.id ORDER BY p.id").fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
        let mut providers = Vec::new();
        for row in rows {
            let id = row.get("id");
            let models = sqlx::query(
                "SELECT model FROM provider_models WHERE provider_id = ? ORDER BY model",
            )
            .bind(id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|r| r.get("model"))
            .collect();
            providers.push(Provider {
                id,
                name: row.get("name"),
                protocol: ProviderProtocol::parse(row.get("protocol"))?,
                endpoint: row.get("endpoint"),
                models,
                key_count: row.get("key_count"),
                group_id: row.get("group_id"),
                enabled: row.get("enabled"),
                plugin_id: row.get("plugin_id"),
                proxy_pool_id: row.get("proxy_pool_id"),
                rewrite: crate::rewrite::RewriteConfig {
                    headers: parse_rewrite_column(row.get::<String, _>("headers"))?,
                    param_replace: parse_rewrite_column(row.get::<String, _>("param_replace"))?,
                    prompt_replace: parse_rewrite_column(row.get::<String, _>("prompt_replace"))?,
                    param_defaults: parse_rewrite_column(row.get::<String, _>("param_defaults"))?,
                },
            });
        }
        Ok(providers)
    }
    fn default_provider_monitor(provider_id: i64) -> ProviderMonitor {
        ProviderMonitor {
            provider_id,
            enabled: false,
            interval_seconds: 60,
            timeout_seconds: 10,
            failure_threshold: 1,
            recovery_threshold: 1,
            status: "unknown".into(),
            consecutive_failures: 0,
            consecutive_successes: 0,
            last_checked_at: None,
            last_success_at: None,
            last_error: String::new(),
            last_latency_ms: None,
        }
    }
    fn provider_monitor_from_row(row: &sqlx::any::AnyRow) -> ProviderMonitor {
        ProviderMonitor {
            provider_id: row.get("provider_id"),
            enabled: row.get("enabled"),
            interval_seconds: row.get("interval_seconds"),
            timeout_seconds: row.get("timeout_seconds"),
            failure_threshold: row.get("failure_threshold"),
            recovery_threshold: row.get("recovery_threshold"),
            status: row.get("status"),
            consecutive_failures: row.get("consecutive_failures"),
            consecutive_successes: row.get("consecutive_successes"),
            last_checked_at: row.get("last_checked_at"),
            last_success_at: row.get("last_success_at"),
            last_error: row.get("last_error"),
            last_latency_ms: row.get("last_latency_ms"),
        }
    }
    fn provider_monitor_check_from_row(row: &sqlx::any::AnyRow) -> ProviderMonitorCheck {
        ProviderMonitorCheck {
            provider_id: row.get("provider_id"),
            checked_at: row.get("checked_at"),
            status: row.get("status"),
            latency_ms: row.get("latency_ms"),
            error: row.get("error"),
        }
    }
    /// Range contract for one provider's availability monitor; shared by the
    /// save path and callers that validate a whole patch before writing.
    pub fn validate_provider_monitor_policy(
        interval_seconds: i64,
        timeout_seconds: i64,
        failure_threshold: i64,
        recovery_threshold: i64,
    ) -> Result<(), String> {
        if !(5..=86_400).contains(&interval_seconds) {
            return Err("monitor interval must be between 5 and 86400 seconds".into());
        }
        if !(1..=120).contains(&timeout_seconds) {
            return Err("monitor timeout must be between 1 and 120 seconds".into());
        }
        if !(1..=10).contains(&failure_threshold) || !(1..=10).contains(&recovery_threshold) {
            return Err("monitor thresholds must be between 1 and 10".into());
        }
        Ok(())
    }
    pub async fn provider_monitor(&self, provider_id: i64) -> Result<ProviderMonitor, String> {
        let row = sqlx::query("SELECT provider_id, enabled, interval_seconds, timeout_seconds, failure_threshold, recovery_threshold, status, consecutive_failures, consecutive_successes, last_checked_at, last_success_at, last_error, last_latency_ms FROM provider_monitor WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(row
            .as_ref()
            .map(Self::provider_monitor_from_row)
            .unwrap_or_else(|| Self::default_provider_monitor(provider_id)))
    }
    pub async fn provider_monitors(&self) -> Result<Vec<ProviderMonitor>, String> {
        sqlx::query("SELECT provider_id, enabled, interval_seconds, timeout_seconds, failure_threshold, recovery_threshold, status, consecutive_failures, consecutive_successes, last_checked_at, last_success_at, last_error, last_latency_ms FROM provider_monitor ORDER BY provider_id")
            .fetch_all(&self.pool)
            .await
            .map(|rows| rows.iter().map(Self::provider_monitor_from_row).collect())
            .map_err(|e| e.to_string())
    }
    pub async fn provider_monitor_history(
        &self,
        limit: i64,
    ) -> Result<Vec<ProviderMonitorCheck>, String> {
        if !(1..=128).contains(&limit) {
            return Err("monitor history limit must be between 1 and 128".into());
        }
        let monitors = self.provider_monitors().await?;
        let mut history = Vec::new();
        for monitor in monitors.into_iter().filter(|monitor| monitor.enabled) {
            let mut rows = sqlx::query(
                "SELECT provider_id, checked_at, status, latency_ms, error FROM provider_monitor_checks WHERE provider_id = ? ORDER BY id DESC LIMIT ?",
            )
            .bind(monitor.provider_id)
            .bind(limit)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            rows.reverse();
            history.extend(rows.iter().map(Self::provider_monitor_check_from_row));
        }
        Ok(history)
    }
    pub async fn update_provider_monitor(
        &self,
        provider_id: i64,
        enabled: bool,
        interval_seconds: i64,
        timeout_seconds: i64,
        failure_threshold: i64,
        recovery_threshold: i64,
    ) -> Result<ProviderMonitor, String> {
        Self::validate_provider_monitor_policy(
            interval_seconds,
            timeout_seconds,
            failure_threshold,
            recovery_threshold,
        )?;
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        let exists = sqlx::query_scalar::<_, i64>("SELECT id FROM providers WHERE id = ?")
            .bind(provider_id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        if exists.is_none() {
            return Err("provider not found".into());
        }
        let old = sqlx::query("SELECT enabled, status, consecutive_failures, consecutive_successes, last_checked_at, last_success_at, last_error, last_latency_ms FROM provider_monitor WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let reset = !enabled
            || old
                .as_ref()
                .is_none_or(|row| row.get::<bool, _>("enabled") != enabled);
        let (status, failures, successes, checked, success_at, error, latency): (
            String,
            i64,
            i64,
            Option<String>,
            Option<String>,
            String,
            Option<i64>,
        ) = if reset {
            ("unknown".to_string(), 0, 0, None, None, String::new(), None)
        } else if let Some(row) = old.as_ref() {
            (
                row.get("status"),
                row.get("consecutive_failures"),
                row.get("consecutive_successes"),
                row.get("last_checked_at"),
                row.get("last_success_at"),
                row.get("last_error"),
                row.get("last_latency_ms"),
            )
        } else {
            ("unknown".to_string(), 0, 0, None, None, String::new(), None)
        };
        sqlx::query("INSERT INTO provider_monitor (provider_id, enabled, interval_seconds, timeout_seconds, failure_threshold, recovery_threshold, status, consecutive_failures, consecutive_successes, last_checked_at, last_success_at, last_error, last_latency_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT(provider_id) DO UPDATE SET enabled = excluded.enabled, interval_seconds = excluded.interval_seconds, timeout_seconds = excluded.timeout_seconds, failure_threshold = excluded.failure_threshold, recovery_threshold = excluded.recovery_threshold, status = excluded.status, consecutive_failures = excluded.consecutive_failures, consecutive_successes = excluded.consecutive_successes, last_checked_at = excluded.last_checked_at, last_success_at = excluded.last_success_at, last_error = excluded.last_error, last_latency_ms = excluded.last_latency_ms")
            .bind(provider_id)
            .bind(enabled)
            .bind(interval_seconds)
            .bind(timeout_seconds)
            .bind(failure_threshold)
            .bind(recovery_threshold)
            .bind(status)
            .bind(failures)
            .bind(successes)
            .bind(checked)
            .bind(success_at)
            .bind(error)
            .bind(latency)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        self.provider_monitor(provider_id).await
    }
    pub async fn record_provider_monitor_check(
        &self,
        provider_id: i64,
        ok: bool,
        latency_ms: Option<i64>,
        error: Option<&str>,
    ) -> Result<(ProviderMonitor, bool), String> {
        let current = self.provider_monitor(provider_id).await?;
        self.record_provider_monitor_check_with_thresholds(
            provider_id,
            ok,
            latency_ms,
            error,
            current.failure_threshold,
            current.recovery_threshold,
        )
        .await
    }
    pub async fn record_provider_monitor_check_with_thresholds(
        &self,
        provider_id: i64,
        ok: bool,
        latency_ms: Option<i64>,
        error: Option<&str>,
        failure_threshold: i64,
        recovery_threshold: i64,
    ) -> Result<(ProviderMonitor, bool), String> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let current = sqlx::query("SELECT provider_id, enabled, interval_seconds, timeout_seconds, failure_threshold, recovery_threshold, status, consecutive_failures, consecutive_successes, last_checked_at, last_success_at, last_error, last_latency_ms FROM provider_monitor WHERE provider_id = ?")
            .bind(provider_id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?
            .as_ref()
            .map(Self::provider_monitor_from_row)
            .unwrap_or_else(|| Self::default_provider_monitor(provider_id));
        if !current.enabled {
            tx.rollback().await.map_err(|e| e.to_string())?;
            return Ok((current, false));
        }
        let now = chrono::Utc::now().to_rfc3339();
        let (failures, successes, status) = if ok {
            let successes = current.consecutive_successes.saturating_add(1);
            let status = if successes >= recovery_threshold {
                "online"
            } else {
                current.status.as_str()
            };
            (0, successes, status.to_string())
        } else {
            let failures = current.consecutive_failures.saturating_add(1);
            let status = if failures >= failure_threshold {
                "offline"
            } else {
                current.status.as_str()
            };
            (failures, 0, status.to_string())
        };
        let changed = current.status != status;
        sqlx::query("UPDATE provider_monitor SET status = ?, consecutive_failures = ?, consecutive_successes = ?, last_checked_at = ?, last_success_at = CASE WHEN ? THEN ? ELSE last_success_at END, last_error = ?, last_latency_ms = ? WHERE provider_id = ?")
            .bind(&status)
            .bind(failures)
            .bind(successes)
            .bind(&now)
            .bind(ok)
            .bind(&now)
            .bind(error.unwrap_or_default())
            .bind(latency_ms)
            .bind(provider_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("INSERT INTO provider_monitor_checks (provider_id, checked_at, status, latency_ms, error) VALUES (?, ?, ?, ?, ?)")
            .bind(provider_id)
            .bind(&now)
            .bind(if ok { "online" } else { "offline" })
            .bind(latency_ms)
            .bind(error.unwrap_or_default())
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let cutoff = sqlx::query_scalar::<_, i64>(
            "SELECT id FROM provider_monitor_checks WHERE provider_id = ? ORDER BY id DESC LIMIT 1 OFFSET ?",
        )
        .bind(provider_id)
        .bind(256_i64)
        .fetch_optional(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        if let Some(cutoff) = cutoff {
            sqlx::query("DELETE FROM provider_monitor_checks WHERE provider_id = ? AND id < ?")
                .bind(provider_id)
                .bind(cutoff)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok((self.provider_monitor(provider_id).await?, changed))
    }
    pub async fn provider_mode(&self, provider_id: i64) -> Result<String, String> {
        Ok(sqlx::query("SELECT mode FROM providers WHERE id = ?")
            .bind(provider_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("provider not found")?
            .get("mode"))
    }
    pub async fn provider_endpoints(
        &self,
        provider_id: i64,
    ) -> Result<Vec<ProviderEndpoint>, String> {
        let rows = sqlx::query("SELECT id, endpoint FROM provider_endpoints WHERE provider_id = ? ORDER BY position, id").bind(provider_id).fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| ProviderEndpoint {
                id: row.get("id"),
                endpoint: row.get("endpoint"),
            })
            .collect())
    }
    /// Legacy callers omit identities and retain positional reconciliation.
    /// Management saves carry explicit identities, so reordering or removal
    /// never moves a stored credential to another address.
    pub async fn sync_provider_endpoints(
        &self,
        provider_id: i64,
        endpoints: &[String],
    ) -> Result<Vec<ProviderEndpoint>, String> {
        if endpoints.is_empty() {
            return Err("at least one endpoint required".into());
        }
        let addresses: Vec<_> = endpoints
            .iter()
            .map(|endpoint| (None, endpoint.as_str()))
            .collect();
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let synced =
            Self::sync_provider_endpoints_tx(&mut transaction, provider_id, &addresses).await?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(synced)
    }

    pub(crate) async fn sync_provider_endpoints_tx(
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        provider_id: i64,
        endpoints: &[(Option<Option<i64>>, &str)],
    ) -> Result<Vec<ProviderEndpoint>, String> {
        if endpoints.is_empty() {
            return Err("at least one endpoint required".into());
        }
        let existing = sqlx::query(
            "SELECT id FROM provider_endpoints WHERE provider_id = ? ORDER BY position, id",
        )
        .bind(provider_id)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?;
        let explicit = endpoints.iter().any(|(id, _)| id.is_some());
        if explicit && endpoints.iter().any(|(id, _)| id.is_none()) {
            return Err(
                "endpoint ids must be supplied for every address or omitted for all".into(),
            );
        }
        let mut retained = Vec::with_capacity(endpoints.len());
        for (index, (id, _)) in endpoints.iter().enumerate() {
            let id = if explicit {
                id.flatten()
            } else {
                existing.get(index).map(|row| row.get::<i64, _>("id"))
            };
            if let Some(id) = id {
                if !existing.iter().any(|row| row.get::<i64, _>("id") == id) {
                    return Err("endpoint does not belong to this provider".into());
                }
                if retained.contains(&Some(id)) {
                    return Err("duplicate endpoint id".into());
                }
            }
            retained.push(id);
        }
        for (index, ((_, endpoint), id)) in endpoints.iter().zip(&retained).enumerate() {
            let endpoint = endpoint.trim_end_matches('/');
            if let Some(id) = id {
                sqlx::query(
                    "UPDATE provider_endpoints SET endpoint = ?, position = ? WHERE id = ?",
                )
                .bind(endpoint)
                .bind(index as i64)
                .bind(id)
                .execute(&mut *transaction)
                .await
                .map_err(|e| e.to_string())?;
            } else {
                sqlx::query("INSERT INTO provider_endpoints (provider_id, endpoint, position) VALUES (?, ?, ?)")
                    .bind(provider_id)
                    .bind(endpoint)
                    .bind(index as i64)
                    .execute(&mut *transaction)
                    .await
                    .map_err(|e| e.to_string())?;
            }
        }
        for row in &existing {
            if retained.contains(&Some(row.get::<i64, _>("id"))) {
                continue;
            }
            sqlx::query("DELETE FROM provider_endpoints WHERE id = ?")
                .bind(row.get::<i64, _>("id"))
                .execute(&mut *transaction)
                .await
                .map_err(|e| e.to_string())?;
        }
        sqlx::query("UPDATE providers SET endpoint = ? WHERE id = ?")
            .bind(endpoints[0].1.trim_end_matches('/'))
            .bind(provider_id)
            .execute(&mut *transaction)
            .await
            .map_err(|e| e.to_string())?;
        let rows = sqlx::query("SELECT id, endpoint FROM provider_endpoints WHERE provider_id = ? ORDER BY position, id")
            .bind(provider_id).fetch_all(&mut *transaction).await.map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| ProviderEndpoint {
                id: row.get("id"),
                endpoint: row.get("endpoint"),
            })
            .collect())
    }

    /// Metadata, address reconciliation and key changes form one save. A
    /// rejected save must never change the address or remove stored secrets.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_provider_configuration(
        &self,
        input: crate::updates::ProviderUpdate<'_>,
        endpoints: Option<&[ProviderEndpointSave]>,
        key_scopes: &[(String, Vec<String>)],
        key_updates: &[(i64, Option<Vec<String>>)],
        replacements: &[ProviderKeyReplacement],
        removed_key_ids: &[i64],
        key_store: &KeyStore,
    ) -> Result<(), String> {
        let id = input.id;
        crate::updates::validate_provider_fields(
            input.name,
            input.endpoint,
            input.models,
            input.plugin_id,
            input.mode,
        )?;
        if let Some(endpoints) = endpoints {
            for endpoint in endpoints {
                crate::updates::validate_provider_endpoint(&endpoint.endpoint, input.plugin_id)?;
            }
        }
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        Self::update_provider_tx(&mut tx, input).await?;
        for key_id in key_updates
            .iter()
            .map(|(key_id, _)| key_id)
            .chain(removed_key_ids)
            .chain(replacements.iter().map(|change| &change.key_id))
        {
            let belongs = sqlx::query_scalar::<_, i64>(
                "SELECT id FROM provider_keys WHERE id = ? AND provider_id = ?",
            )
            .bind(key_id)
            .bind(id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
            if belongs.is_none() {
                return Err("provider key not found".into());
            }
        }
        let updated_key_ids: HashSet<i64> = key_updates.iter().map(|(key_id, _)| *key_id).collect();
        let removed_ids: HashSet<i64> = removed_key_ids.iter().copied().collect();
        if updated_key_ids.len() != key_updates.len()
            || removed_ids.len() != removed_key_ids.len()
            || removed_key_ids
                .iter()
                .any(|key_id| updated_key_ids.contains(key_id))
        {
            return Err("duplicate provider key change".into());
        }
        for key_id in removed_key_ids {
            sqlx::query("DELETE FROM provider_keys WHERE id = ? AND provider_id = ?")
                .bind(key_id)
                .bind(id)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        if let Some(endpoints) = endpoints {
            Self::save_provider_endpoints_tx(&mut tx, id, endpoints, key_store).await?;
        }
        // Reconcile addresses first so a removed key cannot be replaced and a
        // newly inserted duplicate is visible in the same transaction.
        let mut replaced = HashSet::new();
        for change in replacements {
            let secret = change.secret.trim();
            if secret.is_empty()
                || !replaced.insert(change.key_id)
                || removed_ids.contains(&change.key_id)
            {
                return Err("invalid provider key replacement".into());
            }
            let rows = sqlx::query("SELECT id, nonce, ciphertext FROM provider_keys WHERE provider_id = ? AND COALESCE(endpoint_id, 0) = (SELECT COALESCE(endpoint_id, 0) FROM provider_keys WHERE id = ? AND provider_id = ?)")
                .bind(id).bind(change.key_id).bind(id).fetch_all(&mut tx).await.map_err(|e| e.to_string())?;
            if rows.is_empty() {
                return Err("provider key address was removed".into());
            }
            for row in rows {
                if row.get::<i64, _>("id") != change.key_id
                    && key_store
                        .decrypt(row.get("nonce"), row.get("ciphertext"))?
                        .as_str()
                        == secret
                {
                    return Err("duplicate provider key on this address".into());
                }
            }
            let (nonce, ciphertext) = key_store.encrypt(secret)?;
            sqlx::query("UPDATE provider_keys SET nonce = ?, ciphertext = ? WHERE provider_id = ? AND id = ?")
                .bind(nonce).bind(ciphertext).bind(id).bind(change.key_id).execute(&mut tx).await.map_err(|e| e.to_string())?;
        }
        if !key_scopes.is_empty() {
            let keys = sqlx::query(
                "SELECT id, nonce, ciphertext FROM provider_keys WHERE provider_id = ?",
            )
            .bind(id)
            .fetch_all(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
            for row in keys {
                let secret = key_store.decrypt(
                    &row.get::<String, _>("nonce"),
                    &row.get::<String, _>("ciphertext"),
                )?;
                if let Some((_, models)) = key_scopes
                    .iter()
                    .find(|(key, _)| key.as_str() == secret.as_str())
                {
                    sqlx::query("UPDATE provider_keys SET models = ? WHERE id = ?")
                        .bind(serde_json::to_string(models).map_err(|e| e.to_string())?)
                        .bind(row.get::<i64, _>("id"))
                        .execute(&mut tx)
                        .await
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        for (key_id, models) in key_updates {
            let exists = sqlx::query_scalar::<_, i64>(
                "SELECT id FROM provider_keys WHERE id = ? AND provider_id = ?",
            )
            .bind(key_id)
            .bind(id)
            .fetch_optional(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
            if exists.is_none() {
                return Err("provider key address was removed".into());
            }
            sqlx::query("UPDATE provider_keys SET models = ? WHERE id = ? AND provider_id = ?")
                .bind(
                    models
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|e| e.to_string())?,
                )
                .bind(key_id)
                .bind(id)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    async fn save_provider_endpoints_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        id: i64,
        endpoints: &[ProviderEndpointSave],
        key_store: &KeyStore,
    ) -> Result<(), String> {
        let addresses: Vec<_> = endpoints
            .iter()
            .map(|entry| (entry.id, entry.endpoint.as_str()))
            .collect();
        let stored = Self::sync_provider_endpoints_tx(tx, id, &addresses).await?;
        for (entry, endpoint) in endpoints.iter().zip(stored) {
            let existing = sqlx::query("SELECT nonce, ciphertext FROM provider_keys WHERE provider_id = ? AND endpoint_id = ?")
                .bind(id).bind(endpoint.id).fetch_all(&mut *tx).await.map_err(|e| e.to_string())?;
            let mut secrets = Vec::with_capacity(existing.len());
            for row in existing {
                secrets.push(key_store.decrypt(
                    &row.get::<String, _>("nonce"),
                    &row.get::<String, _>("ciphertext"),
                )?);
            }
            for (secret, models) in &entry.keys {
                if secrets
                    .iter()
                    .any(|existing| existing.as_str() == secret.as_str())
                {
                    continue;
                }
                let (nonce, ciphertext) = key_store.encrypt(secret)?;
                sqlx::query("INSERT INTO provider_keys (provider_id, nonce, ciphertext, models, endpoint_id) VALUES (?, ?, ?, ?, ?)")
                    .bind(id).bind(nonce).bind(ciphertext)
                    .bind(models.as_ref().map(serde_json::to_string).transpose().map_err(|e| e.to_string())?)
                    .bind(endpoint.id).execute(&mut *tx).await.map_err(|e| e.to_string())?;
                secrets.push(zeroize::Zeroizing::new(secret.clone()));
            }
        }
        Ok(())
    }
    pub async fn append_provider_endpoint(
        &self,
        provider_id: i64,
        endpoint: &str,
    ) -> Result<i64, String> {
        let position = sqlx::query(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM provider_endpoints WHERE provider_id = ?",
        )
        .bind(provider_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?
        .get::<i64, _>(0);
        crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO provider_endpoints (provider_id, endpoint, position) VALUES (?, ?, ?)",
            )
            .bind(provider_id)
            .bind(endpoint.trim_end_matches('/'))
            .bind(position),
        )
        .await
        .map_err(|e| e.to_string())
    }
    pub async fn add_provider_key(
        &self,
        provider_id: i64,
        secret: &str,
        models: Option<&[String]>,
        endpoint_id: Option<i64>,
        key_store: &KeyStore,
    ) -> Result<i64, String> {
        let endpoint_id = match endpoint_id {
            Some(id) => {
                // The id must be one of THIS provider's address rows: a
                // foreign or stale id would fail the FK or silently bind the
                // key to another channel's address, where it is never picked.
                if !self
                    .provider_endpoints(provider_id)
                    .await?
                    .iter()
                    .any(|endpoint| endpoint.id == id)
                {
                    return Err("endpoint does not belong to this provider".into());
                }
                Some(id)
            }
            None => self
                .provider_endpoints(provider_id)
                .await?
                .first()
                .map(|endpoint| endpoint.id),
        };
        let (nonce, ciphertext) = key_store.encrypt(secret)?;
        crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO provider_keys (provider_id, nonce, ciphertext, models, endpoint_id) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(provider_id)
            .bind(nonce)
            .bind(ciphertext)
            .bind(models.map(serde_json::to_string).transpose().map_err(|e| e.to_string())?)
            .bind(endpoint_id),
        )
        .await
        .map_err(|e| e.to_string())
    }
    /// Hard-delete one provider key. `attempts.provider_key_id` carries no
    /// foreign key and `auxiliary_tasks` uses ON DELETE SET NULL, so recorded
    /// history and pinned async tasks survive the removal.
    pub async fn delete_provider_key(&self, provider_id: i64, key_id: i64) -> Result<bool, String> {
        let result = sqlx::query("DELETE FROM provider_keys WHERE id = ? AND provider_id = ?")
            .bind(key_id)
            .bind(provider_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() > 0)
    }
    /// Removes a provider's configuration and candidates atomically. Only
    /// affected routes left empty are deleted; request/attempt history survives.
    pub async fn delete_provider(&self, provider_id: i64) -> Result<bool, String> {
        // Acquire SQLite's write reservation before reading the rows that the
        // transaction will reconcile. A deferred transaction can otherwise
        // retain a stale snapshot while an in-flight stream persists its
        // attempt, producing SQLITE_BUSY_SNAPSHOT during the first DELETE.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let affected_routes: Vec<i64> = sqlx::query_scalar(
            "SELECT DISTINCT route_id FROM route_candidates WHERE provider_id = ?",
        )
        .bind(provider_id)
        .fetch_all(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM route_candidates WHERE provider_id = ?")
            .bind(provider_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        for route_id in affected_routes {
            sqlx::query(
                "DELETE FROM routes WHERE id = ? AND NOT EXISTS (SELECT 1 FROM route_candidates WHERE route_id = ?)",
            )
            .bind(route_id)
            .bind(route_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        sqlx::query("UPDATE attempts SET provider_id = NULL WHERE provider_id = ?")
            .bind(provider_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let deleted = sqlx::query("DELETE FROM providers WHERE id = ?")
            .bind(provider_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected()
            > 0;
        if deleted {
            let policies = sqlx::query("SELECT client_key_id, excluded_providers FROM client_key_policies WHERE excluded_providers <> '[]'")
                .fetch_all(&mut tx).await.map_err(|e| e.to_string())?;
            for row in policies {
                let mut excluded: Vec<i64> = serde_json::from_str(row.get("excluded_providers"))
                    .map_err(|e| e.to_string())?;
                let count = excluded.len();
                excluded.retain(|id| *id != provider_id);
                if excluded.len() != count {
                    sqlx::query("UPDATE client_key_policies SET excluded_providers = ? WHERE client_key_id = ?")
                        .bind(serde_json::to_string(&excluded).map_err(|e| e.to_string())?)
                        .bind(row.get::<i64,_>("client_key_id")).execute(&mut tx).await.map_err(|e| e.to_string())?;
                }
            }
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(deleted)
    }
    pub async fn provider_keys(&self, provider_id: i64) -> Result<Vec<ProviderKeyInfo>, String> {
        let rows = sqlx::query("SELECT id, models, endpoint_id FROM provider_keys WHERE provider_id = ? AND disabled = 0 ORDER BY id").bind(provider_id).fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                let models: Option<String> = row.get("models");
                Ok(ProviderKeyInfo {
                    id: row.get("id"),
                    endpoint_id: row.get("endpoint_id"),
                    models: models
                        .map(|models| serde_json::from_str(&models))
                        .transpose()
                        .map_err(|e| e.to_string())?,
                })
            })
            .collect()
    }
    pub async fn provider_model_sync_state(
        &self,
        provider_id: i64,
    ) -> Result<(bool, Option<String>, String), String> {
        let row = sqlx::query(
            "SELECT enabled, last_attempt_at, last_error FROM provider_model_sync WHERE provider_id = ?",
        )
        .bind(provider_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(row.map_or((false, None, String::new()), |row| {
            (
                row.get("enabled"),
                row.get("last_attempt_at"),
                row.get("last_error"),
            )
        }))
    }

    pub async fn set_provider_model_sync(
        &self,
        provider_id: i64,
        enabled: bool,
    ) -> Result<(), String> {
        sqlx::query(
            "INSERT INTO provider_model_sync (provider_id, enabled) VALUES (?, ?) ON CONFLICT(provider_id) DO UPDATE SET enabled = excluded.enabled",
        )
        .bind(provider_id)
        .bind(enabled)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Provider ids whose hourly discovery is enabled and due. RFC3339 string
    /// ordering matches the stored timestamps on every supported SQL backend.
    pub async fn due_provider_model_syncs(&self) -> Result<Vec<i64>, String> {
        let cutoff = (Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
        sqlx::query_scalar(
            "SELECT sync.provider_id FROM provider_model_sync sync JOIN providers p ON p.id = sync.provider_id WHERE sync.enabled = ? AND p.enabled = ? AND (sync.last_attempt_at IS NULL OR sync.last_attempt_at <= ?) ORDER BY sync.provider_id",
        )
        .bind(true)
        .bind(true)
        .bind(cutoff)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())
    }

    pub async fn begin_provider_model_sync(&self, provider_id: i64) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO provider_model_sync (provider_id, enabled, last_attempt_at, last_error) VALUES (?, ?, ?, ?) ON CONFLICT(provider_id) DO NOTHING",
        )
        .bind(provider_id)
        .bind(false)
        .bind(now)
        .bind("sync in progress")
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        sqlx::query(
            "UPDATE provider_model_sync SET last_attempt_at = ?, last_error = ? WHERE provider_id = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind("sync in progress")
        .bind(provider_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn finish_provider_model_sync(
        &self,
        provider_id: i64,
        error: Option<&str>,
    ) -> Result<(), String> {
        sqlx::query("UPDATE provider_model_sync SET last_error = ? WHERE provider_id = ?")
            .bind(error.unwrap_or_default())
            .bind(provider_id)
            .execute(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Credentials for catalog discovery on the provider's first address.
    /// Unified providers share one catalog and intentionally probe only that
    /// address; disabled keys are never returned.
    pub async fn provider_discovery_credentials(
        &self,
        provider_id: i64,
        key_store: &KeyStore,
    ) -> Result<Vec<(i64, String, Option<Vec<String>>)>, String> {
        let endpoint_id = self
            .provider_endpoints(provider_id)
            .await?
            .first()
            .map(|endpoint| endpoint.id);
        let rows = match endpoint_id {
            Some(endpoint_id) => sqlx::query(
                "SELECT id, nonce, ciphertext, models FROM provider_keys WHERE provider_id = ? AND (endpoint_id IS NULL OR endpoint_id = ?) AND disabled = ? ORDER BY id",
            )
            .bind(provider_id)
            .bind(endpoint_id)
            .bind(false)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| error.to_string())?,
            None => sqlx::query(
                "SELECT id, nonce, ciphertext, models FROM provider_keys WHERE provider_id = ? AND disabled = ? ORDER BY id",
            )
            .bind(provider_id)
            .bind(false)
            .fetch_all(&self.pool)
            .await
            .map_err(|error| error.to_string())?,
        };
        rows.into_iter()
            .map(|row| {
                let models: Option<String> = row.get("models");
                Ok((
                    row.get("id"),
                    key_store
                        .decrypt(row.get("nonce"), row.get("ciphertext"))?
                        .to_string(),
                    models
                        .map(|models| {
                            serde_json::from_str(&models).map_err(|error| error.to_string())
                        })
                        .transpose()?,
                ))
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderDiscoveryKey {
    pub id: i64,
    pub endpoint_id: Option<i64>,
    pub nonce: String,
    pub ciphertext: String,
    pub models: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProviderDiscoveryConfig {
    pub protocol: String,
    pub plugin_id: Option<String>,
    pub endpoint: String,
    pub enabled: bool,
    pub mode: String,
    pub proxy_pool_id: Option<i64>,
    pub rewrite: crate::rewrite::RewriteConfig,
    pub endpoints: Vec<(i64, String)>,
    pub models: Vec<String>,
    pub keys: Vec<ProviderDiscoveryKey>,
}

pub struct ProviderDiscoverySnapshot {
    pub provider: Provider,
    pub config: ProviderDiscoveryConfig,
    pub credentials: Vec<(i64, String, Option<Vec<String>>)>,
}

impl Store {
    async fn read_provider_discovery_keys_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        provider_id: i64,
        endpoint_id: Option<i64>,
    ) -> Result<Vec<ProviderDiscoveryKey>, String> {
        let rows = match endpoint_id {
            Some(endpoint_id) => sqlx::query(
                "SELECT id, endpoint_id, nonce, ciphertext, models FROM provider_keys WHERE provider_id = ? AND (endpoint_id IS NULL OR endpoint_id = ?) AND disabled = ? ORDER BY id",
            )
            .bind(provider_id)
            .bind(endpoint_id)
            .bind(false)
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| error.to_string())?,
            None => sqlx::query(
                "SELECT id, endpoint_id, nonce, ciphertext, models FROM provider_keys WHERE provider_id = ? AND disabled = ? ORDER BY id",
            )
            .bind(provider_id)
            .bind(false)
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| error.to_string())?,
        };
        Ok(rows
            .into_iter()
            .map(|row| ProviderDiscoveryKey {
                id: row.get("id"),
                endpoint_id: row.get("endpoint_id"),
                nonce: row.get("nonce"),
                ciphertext: row.get("ciphertext"),
                models: row.get("models"),
            })
            .collect())
    }

    /// Reads the discovery target and every configuration fact that can change
    /// its catalog in one transaction, so a snapshot can never mix two saved
    /// versions of the provider.
    async fn read_provider_discovery_state_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        provider_id: i64,
    ) -> Result<(Provider, ProviderDiscoveryConfig), String> {
        let row = sqlx::query(
            "SELECT id, name, protocol, endpoint, group_id, enabled, plugin_id, mode, proxy_pool_id, headers, param_replace, prompt_replace, param_defaults FROM providers WHERE id = ?",
        )
        .bind(provider_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| error.to_string())?
        .ok_or("provider not found")?;
        let endpoints: Vec<(i64, String)> = sqlx::query(
            "SELECT id, endpoint FROM provider_endpoints WHERE provider_id = ? ORDER BY position, id",
        )
        .bind(provider_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|row| (row.get("id"), row.get("endpoint")))
        .collect();
        let models: Vec<String> = sqlx::query_scalar(
            "SELECT model FROM provider_models WHERE provider_id = ? ORDER BY model",
        )
        .bind(provider_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
        let keys = Self::read_provider_discovery_keys_tx(
            tx,
            provider_id,
            endpoints.first().map(|(id, _)| *id),
        )
        .await?;
        let protocol = ProviderProtocol::parse(row.get("protocol"))?;
        let endpoint: String = row.get("endpoint");
        let effective_endpoint = endpoints
            .first()
            .map(|(_, endpoint)| endpoint.clone())
            .unwrap_or_else(|| endpoint.clone());
        let rewrite = crate::rewrite::RewriteConfig {
            headers: parse_rewrite_column(row.get::<String, _>("headers"))?,
            param_replace: parse_rewrite_column(row.get::<String, _>("param_replace"))?,
            prompt_replace: parse_rewrite_column(row.get::<String, _>("prompt_replace"))?,
            param_defaults: parse_rewrite_column(row.get::<String, _>("param_defaults"))?,
        };
        // Everything a catalog response depends on besides the stored
        // metadata and prices. Rewrite rules and proxy binding determine the
        // outbound request too, so they count as configuration changes even
        // when only the address string stayed the same.
        let config = ProviderDiscoveryConfig {
            protocol: protocol.as_str().to_string(),
            plugin_id: row.get("plugin_id"),
            endpoint,
            enabled: row.get("enabled"),
            mode: row.get("mode"),
            proxy_pool_id: row.get("proxy_pool_id"),
            rewrite: rewrite.clone(),
            endpoints,
            models: models.clone(),
            keys,
        };
        let provider = Provider {
            id: row.get("id"),
            name: row.get("name"),
            protocol,
            endpoint: effective_endpoint,
            models,
            key_count: config.keys.len() as i64,
            group_id: row.get("group_id"),
            enabled: row.get("enabled"),
            plugin_id: row.get("plugin_id"),
            proxy_pool_id: row.get("proxy_pool_id"),
            rewrite,
        };
        Ok((provider, config))
    }

    /// Snapshot the discovery target (first address, enabled keys and the
    /// configuration that produced them) before any upstream network call.
    pub async fn provider_discovery_snapshot(
        &self,
        provider_id: i64,
        key_store: &KeyStore,
    ) -> Result<ProviderDiscoverySnapshot, String> {
        let mut tx = self.pool.begin().await.map_err(|error| error.to_string())?;
        let (provider, config) =
            Self::read_provider_discovery_state_tx(&mut tx, provider_id).await?;
        let mut credentials: Vec<(i64, String, Option<Vec<String>>)> =
            Vec::with_capacity(config.keys.len());
        for key in &config.keys {
            let models = key
                .models
                .as_ref()
                .map(|models| {
                    serde_json::from_str::<Vec<String>>(models).map_err(|error| error.to_string())
                })
                .transpose()?;
            credentials.push((
                key.id,
                key_store.decrypt(&key.nonce, &key.ciphertext)?.to_string(),
                models,
            ));
        }
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(ProviderDiscoverySnapshot {
            provider,
            config,
            credentials,
        })
    }

    /// Replaces a provider catalog without a config-version guard; callers
    /// that ran discovery over the network should use the checked variant.
    pub async fn apply_discovered_provider_models(
        &self,
        provider_id: i64,
        models: &[String],
    ) -> Result<(usize, usize, usize, usize), String> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        let result =
            Self::apply_discovered_provider_models_tx(&mut tx, provider_id, models, None).await?;
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(result)
    }

    /// Applies a discovered catalog only when the provider still matches the
    /// discovery snapshot that produced it, inside the same write transaction.
    pub async fn apply_discovered_provider_models_checked(
        &self,
        provider_id: i64,
        models: &[String],
        expected: &ProviderDiscoveryConfig,
    ) -> Result<(usize, usize, usize, usize), String> {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| error.to_string())?;
        let result =
            Self::apply_discovered_provider_models_tx(&mut tx, provider_id, models, Some(expected))
                .await?;
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(result)
    }

    /// Replaces a provider catalog with the complete union returned by all
    /// enabled discovery keys. Removed models and their candidates for this
    /// provider are pruned; matching routes are then filled from the new set.
    /// Other providers' candidates and empty pattern routes remain untouched.
    async fn apply_discovered_provider_models_tx(
        tx: &mut crate::database::DatabaseTransaction<'_>,
        provider_id: i64,
        models: &[String],
        expected: Option<&ProviderDiscoveryConfig>,
    ) -> Result<(usize, usize, usize, usize), String> {
        let (_, current_config) = Self::read_provider_discovery_state_tx(tx, provider_id).await?;
        if expected.is_some_and(|expected| &current_config != expected) {
            return Err("provider configuration changed during model discovery".into());
        }
        let existing: HashSet<String> =
            sqlx::query_scalar("SELECT model FROM provider_models WHERE provider_id = ?")
                .bind(provider_id)
                .fetch_all(&mut *tx)
                .await
                .map_err(|error| error.to_string())?
                .into_iter()
                .collect();
        let mut catalog: Vec<String> = models
            .iter()
            .map(|model| model.trim())
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        catalog.sort();
        if catalog.is_empty() {
            return Err(
                "refusing to replace a provider catalog with an empty discovery result".into(),
            );
        }
        let current: HashSet<String> = existing;
        let desired: HashSet<String> = catalog.iter().cloned().collect();
        let mut removed: Vec<_> = current.difference(&desired).cloned().collect();
        removed.sort();
        let mut removed_candidates = 0usize;
        for model in &removed {
            removed_candidates +=
                sqlx::query("DELETE FROM route_candidates WHERE provider_id = ? AND model = ?")
                    .bind(provider_id)
                    .bind(model)
                    .execute(&mut *tx)
                    .await
                    .map_err(|error| error.to_string())?
                    .rows_affected() as usize;
            sqlx::query("DELETE FROM provider_models WHERE provider_id = ? AND model = ?")
                .bind(provider_id)
                .bind(model)
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
        }
        let mut newly_added = Vec::new();
        for model in &catalog {
            if current.contains(model) {
                continue;
            }
            sqlx::query("INSERT INTO provider_models (provider_id, model) VALUES (?, ?)")
                .bind(provider_id)
                .bind(model)
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
            newly_added.push(model.clone());
        }
        Self::backfill_new_models(tx, provider_id, &newly_added).await?;

        // Fill matching route candidates from the complete authoritative
        // provider catalog, repairing matching routes missing older candidates.
        let routes = sqlx::query("SELECT id, patterns FROM routes ORDER BY position")
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| error.to_string())?;
        let mut added_candidates = 0usize;
        for route in routes {
            let patterns: Vec<String> =
                serde_json::from_str(route.get("patterns")).map_err(|error| error.to_string())?;
            if patterns.is_empty() {
                continue;
            }
            let route_id: i64 = route.get("id");
            let candidates: Vec<String> = sqlx::query_scalar(
                "SELECT model FROM route_candidates WHERE route_id = ? AND provider_id = ?",
            )
            .bind(route_id)
            .bind(provider_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(|error| error.to_string())?;
            let mut present: HashSet<String> = candidates.into_iter().collect();
            let mut position: i64 = sqlx::query_scalar(
                "SELECT COALESCE(MAX(position), -1) + 1 FROM route_candidates WHERE route_id = ?",
            )
            .bind(route_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|error| error.to_string())?;
            for model in &catalog {
                if present.contains(model)
                    || !patterns
                        .iter()
                        .any(|pattern| crate::server::glob(pattern, model))
                {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO route_candidates (route_id, provider_id, model, position, weight) VALUES (?, ?, ?, ?, ?)",
                )
                .bind(route_id)
                .bind(provider_id)
                .bind(model)
                .bind(position)
                .bind(1i64)
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
                present.insert(model.clone());
                position += 1;
                added_candidates += 1;
            }
        }
        let added_models = newly_added.len();
        let removed_models = removed.len();
        Ok((
            added_models,
            removed_models,
            added_candidates,
            removed_candidates,
        ))
    }

    pub async fn model_prices(&self) -> Result<Vec<(i64, String, i64, i64, i64, i64)>, String> {
        // Same configured-price gate as billing (`quota::PRICED_GATE`): both
        // prices > 0. Input-only sync fills stay display-only in the catalog.
        let rows = sqlx::query(&format!("SELECT provider_id, model, input_price_micros, output_price_micros, cache_read_price_micros, cache_write_price_micros FROM provider_models WHERE {}", crate::quota::PRICED_GATE))
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get("provider_id"),
                    row.get("model"),
                    row.get("input_price_micros"),
                    row.get("output_price_micros"),
                    row.get("cache_read_price_micros"),
                    row.get("cache_write_price_micros"),
                )
            })
            .collect())
    }
    /// Every channel price row, including input-only sync fills and cache-only
    /// rows. The catalog DISPLAY reads this (an embedding channel shows its
    /// synced input price); billing/strategy keep the dual-price
    /// `model_prices` gate.
    pub async fn channel_price_rows(
        &self,
    ) -> Result<Vec<(i64, String, i64, i64, i64, i64)>, String> {
        let rows = sqlx::query("SELECT provider_id, model, input_price_micros, output_price_micros, cache_read_price_micros, cache_write_price_micros FROM provider_models")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get("provider_id"),
                    row.get("model"),
                    row.get("input_price_micros"),
                    row.get("output_price_micros"),
                    row.get("cache_read_price_micros"),
                    row.get("cache_write_price_micros"),
                )
            })
            .collect())
    }
    pub async fn set_provider_key_models(
        &self,
        provider_id: i64,
        key_id: i64,
        models: Option<&[String]>,
    ) -> Result<(), String> {
        let result =
            sqlx::query("UPDATE provider_keys SET models = ? WHERE id = ? AND provider_id = ?")
                .bind(
                    models
                        .map(serde_json::to_string)
                        .transpose()
                        .map_err(|e| e.to_string())?,
                )
                .bind(key_id)
                .bind(provider_id)
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("provider key not found".into());
        }
        Ok(())
    }
    pub async fn upstream_key_for_attempt(
        &self,
        provider_id: i64,
        endpoint_id: Option<i64>,
        model: &str,
        start_index: usize,
        cooldowns: &std::collections::HashMap<i64, chrono::DateTime<Utc>>,
        key_store: &KeyStore,
    ) -> Result<Option<(i64, String)>, String> {
        self.upstream_key_for_attempt_excluding(
            provider_id,
            endpoint_id,
            model,
            start_index,
            &[],
            cooldowns,
            &mut None,
            key_store,
        )
        .await
    }
    /// Select an eligible key not yet attempted in this endpoint leg.
    #[allow(clippy::too_many_arguments)]
    pub async fn upstream_key_for_attempt_excluding(
        &self,
        provider_id: i64,
        endpoint_id: Option<i64>,
        model: &str,
        start_index: usize,
        excluded: &[i64],
        cooldowns: &std::collections::HashMap<i64, chrono::DateTime<Utc>>,
        next_ready: &mut Option<DateTime<Utc>>,
        key_store: &KeyStore,
    ) -> Result<Option<(i64, String)>, String> {
        let rows = match endpoint_id {
            Some(endpoint_id) => sqlx::query("SELECT id, nonce, ciphertext, models FROM provider_keys WHERE provider_id = ? AND endpoint_id = ? AND disabled = 0 ORDER BY id").bind(provider_id).bind(endpoint_id).fetch_all(&self.pool).await.map_err(|e| e.to_string())?,
            None => sqlx::query("SELECT id, nonce, ciphertext, models FROM provider_keys WHERE provider_id = ? AND disabled = 0 ORDER BY id").bind(provider_id).fetch_all(&self.pool).await.map_err(|e| e.to_string())?,
        };
        // A scoped key only serves requests for models inside its scope; an
        // unscoped (NULL) key serves every provider model.
        let rows: Vec<_> = rows
            .into_iter()
            .filter(|row| {
                let models: Option<String> = row.get("models");
                match models {
                    None => true,
                    Some(models) => serde_json::from_str::<Vec<String>>(&models)
                        .is_ok_and(|models| models.iter().any(|item| item == model)),
                }
            })
            .collect();
        if rows.is_empty() {
            return Ok(None);
        }
        for offset in 0..rows.len() {
            let row = &rows[(start_index + offset) % rows.len()];
            let id = row.get("id");
            if excluded.contains(&id) {
                continue;
            }
            if let Some(&until) = cooldowns.get(&id).filter(|until| **until > Utc::now()) {
                *next_ready = Some(next_ready.map_or(until, |prior| prior.min(until)));
                continue;
            }
            return Ok(Some((
                id,
                key_store
                    .decrypt(row.get("nonce"), row.get("ciphertext"))?
                    .to_string(),
            )));
        }
        Ok(None)
    }
    pub async fn upstream_key_by_id(
        &self,
        provider_id: i64,
        key_id: i64,
        key_store: &KeyStore,
    ) -> Result<String, String> {
        let row = sqlx::query("SELECT nonce, ciphertext FROM provider_keys WHERE id = ? AND provider_id = ? AND disabled = 0").bind(key_id).bind(provider_id).fetch_optional(&self.pool).await.map_err(|e| e.to_string())?.ok_or("provider key not found")?;
        Ok(key_store
            .decrypt(row.get("nonce"), row.get("ciphertext"))?
            .to_string())
    }
    pub async fn upstream_key(
        &self,
        provider_id: i64,
        key_store: &KeyStore,
    ) -> Result<String, String> {
        let row = sqlx::query("SELECT nonce, ciphertext FROM provider_keys WHERE provider_id = ? AND disabled = 0 ORDER BY id LIMIT 1").bind(provider_id).fetch_optional(&self.pool).await.map_err(|e| e.to_string())?.ok_or("provider has no enabled key")?;
        Ok(key_store
            .decrypt(row.get("nonce"), row.get("ciphertext"))?
            .to_string())
    }
    pub async fn create_route(&self, input: NewRoute) -> Result<Route, String> {
        self.insert_route(input, None).await.map(|(route, _)| route)
    }
    pub async fn create_route_with_options(
        &self,
        input: NewRoute,
        options: RouteCreateOptions<'_>,
    ) -> Result<(Route, u64), String> {
        self.insert_route(input, Some(options)).await
    }
    async fn insert_route(
        &self,
        input: NewRoute,
        options: Option<RouteCreateOptions<'_>>,
    ) -> Result<(Route, u64), String> {
        if input.slug.is_empty() {
            return Err("route slug required".into());
        }
        if let Some(options) = &options {
            if crate::strategy::Strategy::parse(options.strategy).is_none() {
                return Err(format!("unknown route strategy: {}", options.strategy));
            }
            if options
                .max_attempts
                .is_some_and(|value| !(0..=64).contains(&value))
            {
                return Err("max_attempts must be between 0 and 64".into());
            }
            if !options.weights.is_empty() && options.weights.len() != input.candidates.len() {
                return Err("weights must match candidates".into());
            }
        }
        // Acquire the write reservation before reading MAX(position): a
        // deferred transaction could hold a stale snapshot while an in-flight
        // request persists its attempt, failing the first INSERT with
        // SQLITE_BUSY_SNAPSHOT instead of waiting for the writer.
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let position = sqlx::query("SELECT COALESCE(MAX(position), -1) + 1 FROM routes")
            .fetch_one(&mut transaction)
            .await
            .map_err(|e| e.to_string())?
            .get::<i64, _>(0);
        let id = crate::database::insert_id(
            &mut transaction,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO routes (slug, name, description, patterns, is_default, list_members, position, headers, param_replace, prompt_replace, param_defaults) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&input.slug)
            .bind(&input.name)
            .bind(&input.description)
            .bind(serde_json::to_string(&input.patterns).map_err(|e| e.to_string())?)
            .bind(input.is_default)
            .bind(input.list_members)
            .bind(position)
            .bind(serde_json::to_string(&input.rewrite.headers).map_err(|e| e.to_string())?)
            .bind(serde_json::to_string(&input.rewrite.param_replace).map_err(|e| e.to_string())?)
            .bind(serde_json::to_string(&input.rewrite.prompt_replace).map_err(|e| e.to_string())?)
            .bind(serde_json::to_string(&input.rewrite.param_defaults).map_err(|e| e.to_string())?),
        )
        .await
        .map_err(|e| e.to_string())?;
        let candidates = if input.candidates.is_empty() {
            vec![(input.provider_id, input.model)]
        } else {
            input.candidates
        };
        let mut weights = Vec::with_capacity(candidates.len());
        for (position, (provider_id, model)) in candidates.iter().enumerate() {
            let weight = options
                .as_ref()
                .and_then(|options| options.weights.get(position))
                .copied()
                .unwrap_or(1)
                .clamp(1, 100);
            weights.push(weight);
            sqlx::query("INSERT INTO route_candidates (route_id, provider_id, model, position, weight) VALUES (?, ?, ?, ?, ?)").bind(id).bind(provider_id).bind(model).bind(position as i64).bind(weight).execute(&mut transaction).await.map_err(|e| e.to_string())?;
        }
        let updated_keys = if let Some(options) = &options {
            sqlx::query(
                "UPDATE routes SET enabled = ?, strategy = ?, max_attempts = ? WHERE id = ?",
            )
            .bind(options.enabled)
            .bind(options.strategy)
            .bind(options.max_attempts)
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
            Self::auto_grant_route_slug_tx(&mut transaction, id, &input.slug).await?
        } else {
            // The column default predates the current default strategy: store
            // the default explicitly, as the options path does.
            sqlx::query("UPDATE routes SET strategy = ? WHERE id = ?")
                .bind(crate::strategy::DEFAULT_STRATEGY)
                .bind(id)
                .execute(&mut transaction)
                .await
                .map_err(|e| e.to_string())?;
            0
        };
        let route = Route {
            id,
            slug: input.slug,
            name: input.name,
            description: input.description,
            patterns: input.patterns,
            is_default: input.is_default,
            list_members: input.list_members,
            enabled: options.as_ref().is_none_or(|options| options.enabled),
            candidates,
            strategy: options
                .as_ref()
                .map_or(crate::strategy::DEFAULT_STRATEGY, |options| {
                    options.strategy
                })
                .to_string(),
            max_attempts: options.as_ref().and_then(|options| options.max_attempts),
            weights,
            rewrite: input.rewrite,
        };
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok((route, updated_keys))
    }
    /// Sets the route's ordering strategy and per-candidate weights.
    /// `weights` must be parallel to the stored candidates; values clamp to 1..=100.
    pub async fn set_route_strategy(
        &self,
        id: i64,
        strategy: &str,
        weights: &[i64],
    ) -> Result<(), String> {
        if crate::strategy::Strategy::parse(strategy).is_none() {
            return Err(format!("unknown route strategy: {strategy}"));
        }
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("UPDATE routes SET strategy = ? WHERE id = ?")
            .bind(strategy)
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        let candidate_ids: Vec<i64> =
            sqlx::query("SELECT id FROM route_candidates WHERE route_id = ? ORDER BY position")
                .bind(id)
                .fetch_all(&mut transaction)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| row.get("id"))
                .collect();
        for (index, candidate_id) in candidate_ids.iter().enumerate() {
            let weight = weights.get(index).copied().unwrap_or(1).clamp(1, 100);
            sqlx::query("UPDATE route_candidates SET weight = ? WHERE id = ?")
                .bind(weight)
                .bind(candidate_id)
                .execute(&mut transaction)
                .await
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().await.map_err(|e| e.to_string())
    }
    /// Set (or clear, with None) this route's attempt-budget override.
    pub async fn set_route_max_attempts(
        &self,
        id: i64,
        max_attempts: Option<i64>,
    ) -> Result<(), String> {
        if let Some(number) = max_attempts
            && !(0..=64).contains(&number)
        {
            return Err(
                "route max_attempts must be an integer between 0 and 64 (0 = unlimited)".into(),
            );
        }
        sqlx::query("UPDATE routes SET max_attempts = ? WHERE id = ?")
            .bind(max_attempts)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn routes(&self) -> Result<Vec<Route>, String> {
        let rows = sqlx::query(
            "SELECT id, slug, name, description, patterns, is_default, list_members, enabled, strategy, max_attempts, headers, param_replace, prompt_replace, param_defaults FROM routes ORDER BY position",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut routes = Vec::new();
        for row in rows {
            let id = row.get("id");
            let candidate_rows = sqlx::query("SELECT provider_id, model, weight FROM route_candidates WHERE route_id = ? ORDER BY position").bind(id).fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
            let candidates = candidate_rows
                .iter()
                .map(|r| (r.get("provider_id"), r.get("model")))
                .collect();
            let weights = candidate_rows.iter().map(|r| r.get("weight")).collect();
            routes.push(Route {
                id,
                slug: row.get("slug"),
                name: row.get("name"),
                description: row.get("description"),
                patterns: serde_json::from_str(row.get("patterns")).map_err(|e| e.to_string())?,
                is_default: row.get("is_default"),
                list_members: row.get("list_members"),
                max_attempts: row.get("max_attempts"),
                enabled: row.get("enabled"),
                candidates,
                strategy: row.get("strategy"),
                weights,
                rewrite: crate::rewrite::RewriteConfig {
                    headers: parse_rewrite_column(row.get::<String, _>("headers"))?,
                    param_replace: parse_rewrite_column(row.get::<String, _>("param_replace"))?,
                    prompt_replace: parse_rewrite_column(row.get::<String, _>("prompt_replace"))?,
                    param_defaults: parse_rewrite_column(row.get::<String, _>("param_defaults"))?,
                },
            });
        }
        Ok(routes)
    }
    pub async fn create_client_key(
        &self,
        input: UpsertClientKey,
    ) -> Result<CreatedClientKey, String> {
        validate_client_key_limits(&input)?;
        let expires_at = validated_expiration(input.expires_at.as_deref())?;
        let plaintext = input
            .secret
            .filter(|secret| !secret.trim().is_empty())
            .unwrap_or_else(|| random_token("sk-sepia-"));
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query("INSERT INTO client_keys (token_hash, token_hint, name, models, token_limit, max_amount_micros, rpm, tpm, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)").bind(token_hash(&plaintext)).bind(mask_token(&plaintext)).bind(input.name).bind(serde_json::to_string(&input.models).map_err(|e| e.to_string())?).bind(input.token_limit).bind(input.max_amount_micros).bind(input.rpm).bind(input.tpm).bind(expires_at),
        )
        .await
        .map_err(|e| e.to_string())?;
        Ok(CreatedClientKey { id, plaintext })
    }
    /// Creates a key with explicit MCP grants. `None` keeps the column default
    /// (off); write without read is rejected rather than silently normalized so
    /// a caller never believes it granted management access it did not get.
    pub async fn create_client_key_with_mcp(
        &self,
        input: UpsertClientKey,
        mcp_enabled: Option<bool>,
        mcp_write: Option<bool>,
    ) -> Result<CreatedClientKey, String> {
        let (read, write) = resolved_mcp_grants(mcp_enabled, mcp_write, false, false)?;
        let created = self.create_client_key(input).await?;
        if read || write {
            sqlx::query("UPDATE client_keys SET mcp_enabled = ?, mcp_write = ? WHERE id = ?")
                .bind(read)
                .bind(write)
                .bind(created.id)
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(created)
    }
    /// Creates a key whose plaintext is retained, encrypted at rest, so an
    /// administrator can reveal it again after a second factor. A blank or
    /// omitted secret is generated server-side. Hash, grants and ciphertext
    /// are written by one INSERT, so a key never exists with only half its
    /// state; the partial display hint stays NULL because this key can be
    /// revealed in full. Returns only the new id; the plaintext is only
    /// available through `copyable_client_key`. A duplicate secret is reported
    /// without echoing the secret or the database constraint text.
    pub async fn create_copyable_client_key(
        &self,
        input: UpsertClientKey,
        mcp_enabled: Option<bool>,
        mcp_write: Option<bool>,
        keys: &KeyStore,
    ) -> Result<i64, String> {
        self.create_copyable_client_key_configuration(
            input,
            ClientKeySaveOptions {
                mcp_enabled,
                mcp_write,
                ..Default::default()
            },
            keys,
        )
        .await
    }

    pub async fn create_copyable_client_key_configuration(
        &self,
        input: UpsertClientKey,
        options: ClientKeySaveOptions<'_>,
        keys: &KeyStore,
    ) -> Result<i64, String> {
        validate_client_key_limits(&input)?;
        let (read, write) =
            resolved_mcp_grants(options.mcp_enabled, options.mcp_write, false, false)?;
        let expires_at = validated_expiration(input.expires_at.as_deref())?;
        let plaintext = match validated_client_secret(input.secret.as_deref())? {
            Some(secret) => secret,
            None => random_token("sk-sepia-"),
        };
        let (nonce, ciphertext) = keys.encrypt(&plaintext)?;
        let query = sqlx::query(
            "INSERT INTO client_keys (token_hash, token_hint, name, models, token_limit, max_amount_micros, rpm, tpm, expires_at, mcp_enabled, mcp_write, client_key_nonce, client_key_ciphertext, enabled) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(token_hash(&plaintext))
        // A copyable key is revealed in full, so it never needs a partial
        // display hint; legacy rows keep the hint they already have.
        .bind(Option::<String>::None)
        .bind(input.name)
        .bind(serde_json::to_string(&input.models).map_err(|e| e.to_string())?)
        .bind(input.token_limit)
        .bind(input.max_amount_micros)
        .bind(input.rpm)
        .bind(input.tpm)
        .bind(expires_at)
        .bind(read)
        .bind(write)
        .bind(nonce)
        .bind(ciphertext)
        .bind(options.enabled.unwrap_or(true));
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        let id = crate::database::insert_id(&mut tx, self.pool.kind(), query)
            .await
            .map_err(|error| {
                if is_unique_violation(&error) {
                    "client key secret is already in use".to_string()
                } else {
                    error.to_string()
                }
            })?;
        if let Some(policy) = options.policy {
            Self::set_client_policy_tx(&mut tx, id, policy).await?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(id)
    }
    /// Reveals a copyable key's plaintext for a fresh second-factor check.
    /// `None` means the row keeps no reversible secret (legacy hash-only keys
    /// and unknown ids). The ciphertext is bound to its row by re-hashing the
    /// decrypted plaintext and comparing it with the stored hash, so a swapped
    /// or tampered blob fails instead of returning another key's secret.
    pub async fn copyable_client_key(
        &self,
        id: i64,
        keys: &KeyStore,
    ) -> Result<Option<Zeroizing<String>>, String> {
        let Some(row) = sqlx::query("SELECT token_hash, client_key_nonce, client_key_ciphertext FROM client_keys WHERE id = ? AND client_key_nonce IS NOT NULL AND client_key_ciphertext IS NOT NULL").bind(id).fetch_optional(&self.pool).await.map_err(|e| e.to_string())? else { return Ok(None) };
        let nonce: String = row.get("client_key_nonce");
        let ciphertext: String = row.get("client_key_ciphertext");
        let secret = keys.decrypt(&nonce, &ciphertext)?;
        let stored_hash: String = row.get("token_hash");
        if token_hash(secret.as_str()) != stored_hash {
            return Err("stored client key secret does not belong to this key".into());
        }
        Ok(Some(secret))
    }
    /// Whether a client key id exists, for read-only `key_id` scopes: a stale
    /// console filter must 404, never silently read as another key's zero.
    pub async fn client_key_exists(&self, id: i64) -> Result<bool, String> {
        Ok(sqlx::query("SELECT id FROM client_keys WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .is_some())
    }
    /// Sets the MCP grants of an existing key. `None` keeps the stored value;
    /// turning read off always drops write with it. Metadata edits through
    /// `update_client_key` never touch these columns.
    pub async fn set_client_key_mcp(
        &self,
        id: i64,
        mcp_enabled: Option<bool>,
        mcp_write: Option<bool>,
    ) -> Result<(), String> {
        let stored: (bool, bool) =
            sqlx::query_as("SELECT mcp_enabled, mcp_write FROM client_keys WHERE id = ?")
                .bind(id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "client key not found".to_string())?;
        let (read, write) = resolved_mcp_grants(mcp_enabled, mcp_write, stored.0, stored.1)?;
        sqlx::query("UPDATE client_keys SET mcp_enabled = ?, mcp_write = ? WHERE id = ?")
            .bind(read)
            .bind(write)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Edits an existing client key's name, scope and budgets. The token hash
    /// and enabled state are never touched: the plaintext stays valid and
    /// enabling/disabling goes through `set_client_key_enabled`. An expiration
    /// equal to the stored value is kept as-is so editing other fields of an
    /// already-expired key does not require re-futuring the date.
    pub async fn update_client_key(&self, id: i64, input: UpsertClientKey) -> Result<(), String> {
        self.update_client_key_with_mcp(id, input, None, None).await
    }
    pub async fn update_client_key_with_mcp(
        &self,
        id: i64,
        input: UpsertClientKey,
        mcp_enabled: Option<bool>,
        mcp_write: Option<bool>,
    ) -> Result<(), String> {
        self.update_client_key_configuration(
            id,
            input,
            ClientKeySaveOptions {
                mcp_enabled,
                mcp_write,
                ..Default::default()
            },
        )
        .await
    }

    pub async fn update_client_key_configuration(
        &self,
        id: i64,
        input: UpsertClientKey,
        options: ClientKeySaveOptions<'_>,
    ) -> Result<(), String> {
        validate_client_key_limits(&input)?;
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let stored =
            sqlx::query("SELECT expires_at, mcp_enabled, mcp_write FROM client_keys WHERE id = ?")
                .bind(id)
                .fetch_optional(&mut transaction)
                .await
                .map_err(|e| e.to_string())?
                .ok_or("client key not found")?;
        let (read, write) = resolved_mcp_grants(
            options.mcp_enabled,
            options.mcp_write,
            stored.get("mcp_enabled"),
            stored.get("mcp_write"),
        )?;
        let stored_expiration: Option<String> = stored.get("expires_at");
        let expires_at = if input.expires_at == stored_expiration {
            stored_expiration
        } else {
            validated_expiration(input.expires_at.as_deref())?
        };
        sqlx::query("UPDATE client_keys SET name = ?, models = ?, token_limit = ?, max_amount_micros = ?, rpm = ?, tpm = ?, expires_at = ?, mcp_enabled = ?, mcp_write = ? WHERE id = ?")
            .bind(input.name)
            .bind(serde_json::to_string(&input.models).map_err(|e| e.to_string())?)
            .bind(input.token_limit)
            .bind(input.max_amount_micros)
            .bind(input.rpm)
            .bind(input.tpm)
            .bind(expires_at)
            .bind(read)
            .bind(write)
            .bind(id)
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(policy) = options.policy {
            Self::set_client_policy_tx(&mut transaction, id, policy).await?;
        }
        if let Some(enabled) = options.enabled {
            sqlx::query("UPDATE client_keys SET enabled = ? WHERE id = ?")
                .bind(enabled)
                .bind(id)
                .execute(&mut transaction)
                .await
                .map_err(|e| e.to_string())?;
        }
        transaction.commit().await.map_err(|e| e.to_string())
    }
    /// Appends a newly created route's slug to every enabled client key whose
    /// own model list already contains ALL other enabled route slugs (an
    /// implicit "all routes" selection). Keys with partial selections, model
    /// group grants or wildcard patterns are left untouched, and the very
    /// first route never extends any key (an empty list cannot be told apart
    /// from "all routes selected"). Returns the number of keys updated.
    pub async fn auto_grant_route_slug(&self, route_id: i64, slug: &str) -> Result<u64, String> {
        let mut transaction = self.pool.begin().await.map_err(|e| e.to_string())?;
        let updated = Self::auto_grant_route_slug_tx(&mut transaction, route_id, slug).await?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(updated)
    }
    async fn auto_grant_route_slug_tx(
        transaction: &mut crate::database::DatabaseTransaction<'_>,
        route_id: i64,
        slug: &str,
    ) -> Result<u64, String> {
        let existing: Vec<String> =
            sqlx::query("SELECT slug FROM routes WHERE enabled = 1 AND id != ?")
                .bind(route_id)
                .fetch_all(&mut *transaction)
                .await
                .map_err(|e| e.to_string())?
                .into_iter()
                .map(|row| row.get("slug"))
                .collect();
        if existing.is_empty() {
            return Ok(0);
        }
        let keys = sqlx::query("SELECT id, models FROM client_keys WHERE enabled = 1")
            .fetch_all(&mut *transaction)
            .await
            .map_err(|e| e.to_string())?;
        let mut updated = 0;
        for row in keys {
            let mut models: Vec<String> =
                serde_json::from_str(row.get("models")).map_err(|e| e.to_string())?;
            if models.iter().any(|model| model == slug) {
                continue;
            }
            if !existing
                .iter()
                .all(|route_slug| models.iter().any(|model| model == route_slug))
            {
                continue;
            }
            models.push(slug.to_string());
            sqlx::query("UPDATE client_keys SET models = ? WHERE id = ?")
                .bind(serde_json::to_string(&models).map_err(|e| e.to_string())?)
                .bind(row.get::<i64, _>("id"))
                .execute(&mut *transaction)
                .await
                .map_err(|e| e.to_string())?;
            updated += 1;
        }
        Ok(updated)
    }
    pub async fn authenticate_client(&self, token: &str) -> Result<Option<ClientKey>, String> {
        let Some(row) = sqlx::query("SELECT id, name, models, token_limit, max_amount_micros, rpm, tpm, expires_at, enabled, mcp_enabled, mcp_write, (CASE WHEN client_key_nonce IS NOT NULL AND client_key_ciphertext IS NOT NULL THEN 1 ELSE 0 END) AS copyable FROM client_keys WHERE token_hash = ? AND enabled = 1").bind(token_hash(token)).fetch_optional(&self.pool).await.map_err(|e| e.to_string())? else { return Ok(None); };
        if row
            .get::<Option<String>, _>("expires_at")
            .map(|v| DateTime::parse_from_rfc3339(&v).map(|d| d < Utc::now()))
            .transpose()
            .map_err(|e| e.to_string())?
            .unwrap_or(false)
        {
            return Ok(None);
        }
        let id: i64 = row.get("id");
        let mut models: Vec<String> =
            serde_json::from_str(row.get("models")).map_err(|e| e.to_string())?;
        // Model groups widen the key's scope: effective models are the union
        // of the key's own patterns and every referenced group's members.
        for member in self.model_group_members(id).await? {
            if !models.contains(&member) {
                models.push(member);
            }
        }
        Ok(Some(ClientKey {
            id,
            token_hint: None,
            name: row.get("name"),
            models,
            token_limit: row.get("token_limit"),
            max_amount_micros: row.get("max_amount_micros"),
            rpm: row.get("rpm"),
            tpm: row.get("tpm"),
            expires_at: row.get("expires_at"),
            enabled: row.get("enabled"),
            mcp_enabled: row.get("mcp_enabled"),
            mcp_write: row.get("mcp_write"),
            copyable: row.get::<i64, _>("copyable") != 0,
        }))
    }
    pub async fn revoke_client_key(&self, id: i64) -> Result<(), String> {
        sqlx::query("UPDATE client_keys SET enabled = 0 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    /// Hard delete: removes the key and its policy/quota usage. Request
    /// history keeps its rows with a NULL key reference; open reservations
    /// are cleared first (no CASCADE) so in-flight settlements simply find
    /// no reservation instead of blocking the delete on a foreign key.
    pub async fn delete_client_key(&self, id: i64) -> Result<bool, String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM quota_reservations WHERE client_key_id = ?")
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        // requests.client_key_id has no ON DELETE rule; detach history rows
        // explicitly so the delete is not blocked and records survive.
        sqlx::query("UPDATE requests SET client_key_id = NULL WHERE client_key_id = ?")
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let removed = sqlx::query("DELETE FROM client_keys WHERE id = ?")
            .bind(id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(removed > 0)
    }
    pub async fn client_keys(&self) -> Result<Vec<ClientKey>, String> {
        let rows = sqlx::query("SELECT id, token_hint, name, models, token_limit, max_amount_micros, rpm, tpm, expires_at, enabled, mcp_enabled, mcp_write, (CASE WHEN client_key_nonce IS NOT NULL AND client_key_ciphertext IS NOT NULL THEN 1 ELSE 0 END) AS copyable FROM client_keys ORDER BY id").fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                Ok(ClientKey {
                    id: row.get("id"),
                    token_hint: row.get("token_hint"),
                    name: row.get("name"),
                    models: serde_json::from_str(row.get("models")).map_err(|e| e.to_string())?,
                    token_limit: row.get("token_limit"),
                    max_amount_micros: row.get("max_amount_micros"),
                    rpm: row.get("rpm"),
                    tpm: row.get("tpm"),
                    expires_at: row.get("expires_at"),
                    enabled: row.get("enabled"),
                    mcp_enabled: row.get("mcp_enabled"),
                    mcp_write: row.get("mcp_write"),
                    copyable: row.get::<i64, _>("copyable") != 0,
                })
            })
            .collect()
    }
    pub async fn plugin_records(&self) -> Result<Vec<PluginRecord>, String> {
        let rows = sqlx::query("SELECT id, name, version, enabled, status, manifest, config, wasm, ui_bundle, sha256, installed_at, updated_at FROM plugins ORDER BY id").fetch_all(&self.pool).await.map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                Ok(PluginRecord {
                    id: row.get("id"),
                    name: row.get("name"),
                    version: row.get("version"),
                    enabled: row.get("enabled"),
                    status: row.get("status"),
                    manifest: serde_json::from_str(row.get("manifest"))
                        .map_err(|e| e.to_string())?,
                    config: serde_json::from_str(row.get("config")).map_err(|e| e.to_string())?,
                    wasm: row.get("wasm"),
                    ui_bundle: serde_json::from_str(row.get("ui_bundle"))
                        .map_err(|e| e.to_string())?,
                    sha256: row.get("sha256"),
                    installed_at: row.get("installed_at"),
                    updated_at: row.get("updated_at"),
                })
            })
            .collect()
    }
    pub async fn plugin(&self, id: &str) -> Result<Option<PluginRecord>, String> {
        Ok(self
            .plugin_records()
            .await?
            .into_iter()
            .find(|record| record.id == id))
    }
    pub async fn insert_plugin(&self, record: &PluginRecord, replace: bool) -> Result<(), String> {
        let manifest = serde_json::to_string(&record.manifest).map_err(|e| e.to_string())?;
        let config = serde_json::to_string(&record.config).map_err(|e| e.to_string())?;
        let ui_bundle = serde_json::to_string(&record.ui_bundle).map_err(|e| e.to_string())?;
        if replace {
            sqlx::query("UPDATE plugins SET name = ?, version = ?, status = ?, manifest = ?, wasm = ?, ui_bundle = ?, sha256 = ?, updated_at = ? WHERE id = ?")
                .bind(&record.name)
                .bind(&record.version)
                .bind(&record.status)
                .bind(&manifest)
                .bind(&record.wasm)
                .bind(&ui_bundle)
                .bind(&record.sha256)
                .bind(&record.updated_at)
                .bind(&record.id)
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        } else {
            sqlx::query("INSERT INTO plugins (id, name, version, enabled, status, manifest, config, wasm, ui_bundle, sha256, installed_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
                .bind(&record.id)
                .bind(&record.name)
                .bind(&record.version)
                .bind(record.enabled)
                .bind(&record.status)
                .bind(&manifest)
                .bind(&config)
                .bind(&record.wasm)
                .bind(&ui_bundle)
                .bind(&record.sha256)
                .bind(&record.installed_at)
                .bind(&record.updated_at)
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }
    pub async fn set_plugin_enabled(
        &self,
        id: &str,
        enabled: bool,
        status: &str,
    ) -> Result<(), String> {
        sqlx::query("UPDATE plugins SET enabled = ?, status = ?, updated_at = ? WHERE id = ?")
            .bind(enabled)
            .bind(status)
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn set_plugin_config(&self, id: &str, config: &Value) -> Result<(), String> {
        sqlx::query("UPDATE plugins SET config = ?, updated_at = ? WHERE id = ?")
            .bind(serde_json::to_string(config).map_err(|e| e.to_string())?)
            .bind(Utc::now().to_rfc3339())
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn delete_plugin(&self, id: &str) -> Result<(), String> {
        sqlx::query("DELETE FROM plugins WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn plugin_kv_get(
        &self,
        plugin_id: &str,
        key: &str,
    ) -> Result<Option<String>, String> {
        let row = sqlx::query("SELECT value FROM plugin_kv WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(row.map(|row| row.get("value")))
    }
    pub async fn plugin_kv_set(
        &self,
        plugin_id: &str,
        key: &str,
        value: &str,
    ) -> Result<(), String> {
        sqlx::query("INSERT INTO plugin_kv (plugin_id, key, value) VALUES (?, ?, ?) ON CONFLICT(plugin_id, key) DO UPDATE SET value = excluded.value")
            .bind(plugin_id)
            .bind(key)
            .bind(value)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn plugin_kv_delete(&self, plugin_id: &str, key: &str) -> Result<(), String> {
        sqlx::query("DELETE FROM plugin_kv WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn plugin_kv_keys(&self, plugin_id: &str) -> Result<Vec<String>, String> {
        let rows = sqlx::query("SELECT key FROM plugin_kv WHERE plugin_id = ? ORDER BY key")
            .bind(plugin_id)
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(|row| row.get("key")).collect())
    }
    pub async fn plugin_secret_set(
        &self,
        plugin_id: &str,
        key: &str,
        nonce: &str,
        ciphertext: &str,
    ) -> Result<(), String> {
        sqlx::query("INSERT INTO plugin_secrets (plugin_id, key, nonce, ciphertext) VALUES (?, ?, ?, ?) ON CONFLICT(plugin_id, key) DO UPDATE SET nonce = excluded.nonce, ciphertext = excluded.ciphertext")
            .bind(plugin_id)
            .bind(key)
            .bind(nonce)
            .bind(ciphertext)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
    pub async fn plugin_secret_get(
        &self,
        plugin_id: &str,
        key: &str,
    ) -> Result<Option<(String, String)>, String> {
        let row = sqlx::query(
            "SELECT nonce, ciphertext FROM plugin_secrets WHERE plugin_id = ? AND key = ?",
        )
        .bind(plugin_id)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|row| (row.get("nonce"), row.get("ciphertext"))))
    }
    pub async fn plugin_secret_delete(&self, plugin_id: &str, key: &str) -> Result<(), String> {
        sqlx::query("DELETE FROM plugin_secrets WHERE plugin_id = ? AND key = ?")
            .bind(plugin_id)
            .bind(key)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

/// Merges optional MCP grants over the stored (or default) values. Turning read
/// off always drops write with it; explicitly asking for write without read is
/// an error, so a caller never believes it granted access it did not get.
fn resolved_mcp_grants(
    mcp_enabled: Option<bool>,
    mcp_write: Option<bool>,
    stored_read: bool,
    stored_write: bool,
) -> Result<(bool, bool), String> {
    let read = mcp_enabled.unwrap_or(stored_read);
    if !read {
        if mcp_write == Some(true) {
            return Err("mcp_write requires mcp_enabled".into());
        }
        return Ok((false, false));
    }
    Ok((true, mcp_write.unwrap_or(stored_write)))
}

/// Masked display hint for a freshly created client key: the first 10 and
/// last 4 characters around an ellipsis. Character-based so a non-ASCII
/// secret never panics. Short secrets (≤15 characters, user-supplied keys)
/// keep at most their first 4 characters AND at most half the secret — the
/// hint is readable by every authenticated role, so a 1–4 character secret
/// must never collapse to its full plaintext.
fn mask_token(plaintext: &str) -> String {
    let chars: Vec<char> = plaintext.chars().collect();
    if chars.len() <= 15 {
        let keep = (chars.len() / 2).min(4);
        let head: String = chars[..keep].iter().collect();
        return format!("{head}…");
    }
    let head: String = chars[..10].iter().collect();
    let tail: String = chars[chars.len() - 4..].iter().collect();
    format!("{head}…{tail}")
}

/// Bounds for a caller-supplied client-key secret. Server-generated secrets are
/// not constrained, but anything a person types must stay copy-pasteable ASCII
/// and long enough to be meaningful.
const CLIENT_SECRET_MIN_LEN: usize = 16;
const CLIENT_SECRET_MAX_LEN: usize = 256;

/// Validates a caller-supplied client-key secret. `None` means blank or
/// omitted, so the caller generates one server-side. A supplied secret is not
/// trimmed: whitespace is simply outside the accepted alphabet.
fn validate_client_key_limits(input: &UpsertClientKey) -> Result<(), String> {
    if input.token_limit < 0 || input.max_amount_micros < 0 || input.rpm < 0 || input.tpm < 0 {
        return Err("client key quotas must be non-negative (0 = unlimited)".into());
    }
    Ok(())
}

fn validated_client_secret(secret: Option<&str>) -> Result<Option<String>, String> {
    let Some(secret) = secret else {
        return Ok(None);
    };
    if secret.trim().is_empty() {
        return Ok(None);
    }
    if !secret.is_ascii() {
        return Err("client key secret must be ASCII".into());
    }
    if !(CLIENT_SECRET_MIN_LEN..=CLIENT_SECRET_MAX_LEN).contains(&secret.len()) {
        return Err(format!(
            "client key secret must be {CLIENT_SECRET_MIN_LEN} to {CLIENT_SECRET_MAX_LEN} characters"
        ));
    }
    let body = secret.strip_suffix('=').unwrap_or(secret);
    let accepted = |byte: u8| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'+' | b'/' | b'-')
    };
    if !body.bytes().all(accepted) {
        return Err(
            "client key secret may only contain letters, digits and . _ ~ + / - with an optional trailing ="
                .into(),
        );
    }
    Ok(Some(secret.to_string()))
}

/// A duplicate token hash is reported without echoing the database error (which
/// names the unique constraint) or the secret itself.
fn is_unique_violation(error: &sqlx::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("unique") || message.contains("duplicate")
}

fn validated_expiration(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value else { return Ok(None) };
    let normalized = normalize_expiration(value)?;
    let expiry = DateTime::parse_from_rfc3339(&normalized)
        .map_err(|error| format!("invalid client key expiration: {error}"))?;
    if expiry < Utc::now() {
        return Err("client key expiration must be in the future".into());
    }
    Ok(Some(normalized))
}

fn normalize_expiration(value: &str) -> Result<String, String> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Ok(parsed
            .to_utc()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M")
        .map(|local| {
            local
                .and_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .map_err(|error| format!("invalid client key expiration: {error}"))
}

#[cfg(test)]
mod auth_tests {
    use super::*;

    #[test]
    fn client_key_limits_reject_negative_values() {
        let input = UpsertClientKey {
            name: "key".into(),
            models: vec!["model".into()],
            token_limit: -1,
            max_amount_micros: 0,
            rpm: 0,
            tpm: 0,
            expires_at: None,
            secret: None,
        };
        assert!(validate_client_key_limits(&input).is_err());
    }

    #[tokio::test]
    async fn reset_prevents_session_issuance_with_an_already_verified_old_hash() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("reset-race.db"))
            .await
            .unwrap();
        let user = store
            .create_user("admin", "original-pass", UserRole::Admin)
            .await
            .unwrap();
        let verified_hash: String = sqlx::query("SELECT password_hash FROM users WHERE id = ?")
            .bind(user.id)
            .fetch_one(&store.pool)
            .await
            .unwrap()
            .get("password_hash");
        store
            .reset_user_password(user.id, "replacement-pass")
            .await
            .unwrap();
        assert!(
            store
                .login_token_for_password("admin", &verified_hash)
                .await
                .is_err()
        );
        assert!(store.login("admin", "replacement-pass").await.is_ok());
    }
}
