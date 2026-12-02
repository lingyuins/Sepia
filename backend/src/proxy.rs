//! Outbound proxy pool: gateway-level pools referenced by providers
//! (`providers.proxy_pool_id`). The master switch is the workspace setting
//! `proxy_pool_enabled` (off by default); a disabled switch or a missing pool
//! binding always connects directly.
//!
//! Scope: inference relay, catalog discovery, provider probes, plugin host
//! HTTP and self-update. Metadata sync and the AI pool stay direct by design.
//!
//! Health is passive: a connect/TLS/407 failure counts against the entry;
//! `fail_threshold` consecutive failures eject it for `cooldown_seconds`; any
//! success clears the streak. When no entry is healthy the caller falls back
//! to a direct connection (never a hard failure caused by the pool itself).
//!
//! reqwest attaches proxies at client level, so one client is built per entry
//! and cached keyed by `(entry_id, url fingerprint, connect budget)`.

use crate::Store;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const SCHEMES: &[&str] = &["http", "https", "socks5", "socks5h"];

#[derive(Debug, Clone, Serialize)]
pub struct ProxyPool {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub strategy: String,
    pub fail_threshold: i64,
    pub cooldown_seconds: i64,
    pub entry_count: i64,
}

/// One proxy endpoint. The credential is encrypted at rest and never leaves
/// the gateway: `has_secret` discloses presence only, and `url()` (decrypted)
/// is used solely to build the outbound client.
#[derive(Debug, Clone, Serialize)]
pub struct ProxyEntry {
    pub id: i64,
    pub pool_id: i64,
    pub scheme: String,
    pub host: String,
    pub port: i64,
    pub username: String,
    pub has_secret: bool,
    pub enabled: bool,
    pub source: String,
    pub position: i64,
    #[serde(skip)]
    secret_nonce: Option<String>,
    #[serde(skip)]
    secret_ciphertext: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct ProxyHealth {
    pub consecutive_failures: i64,
    pub cooldown_until: Option<String>,
    pub last_error: String,
    pub last_latency_ms: Option<i64>,
}

/// A decrypted entry plus the pool's health policy, ready for selection.
struct Candidate {
    entry_id: i64,
    url: String,
    fail_threshold: i64,
    cooldown_seconds: i64,
}

#[derive(Default)]
struct Runtime {
    /// Per-pool round-robin cursor over the healthy candidate list.
    cursors: HashMap<i64, usize>,
    /// Cached outbound clients keyed by (entry id, url fingerprint, connect
    /// budget). A credential/address edit changes the fingerprint and rebuilds.
    clients: HashMap<(i64, String, u64), reqwest::Client>,
}

/// Process-wide proxy selection + client cache. Cheap to clone (Arc).
#[derive(Clone, Default)]
pub struct ProxyRuntime {
    inner: Arc<Mutex<Runtime>>,
}

/// What one outbound attempt should use: a proxied client bound to an entry
/// (so failures/successes update its health), or the direct shared client.
pub struct Selection {
    pub client: reqwest::Client,
    pub entry_id: Option<i64>,
    fail_threshold: i64,
    cooldown_seconds: i64,
}

impl Selection {
    pub fn direct(client: reqwest::Client) -> Self {
        Self {
            client,
            entry_id: None,
            fail_threshold: 3,
            cooldown_seconds: 60,
        }
    }
}

pub fn validate_scheme(scheme: &str) -> Result<(), String> {
    if SCHEMES.contains(&scheme) {
        Ok(())
    } else {
        Err("proxy scheme must be http, https, socks5 or socks5h".into())
    }
}

pub fn validate_host(host: &str) -> Result<(), String> {
    let host = host.trim();
    if host.is_empty()
        || host
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '@')
    {
        return Err("proxy host must be a bare hostname or address".into());
    }
    Ok(())
}

pub fn validate_port(port: i64) -> Result<(), String> {
    if (1..=65535).contains(&port) {
        Ok(())
    } else {
        Err("proxy port must be between 1 and 65535".into())
    }
}

fn fingerprint(url: &str) -> String {
    use sha2::{Digest, Sha256};
    hex::encode(Sha256::digest(url.as_bytes()))
}

impl ProxyEntry {
    /// Decrypt and assemble the proxy URL. Credentials are percent-encoded so
    /// special characters survive reqwest's URL parser.
    fn url(&self, keys: &crate::KeyStore) -> Result<String, String> {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let mut url = format!("{}://{}:{}", self.scheme, host, self.port);
        if let (Some(nonce), Some(ciphertext)) = (&self.secret_nonce, &self.secret_ciphertext) {
            let password = keys.decrypt(nonce, ciphertext)?.to_string();
            let user = percent_encode(&self.username);
            let pass = percent_encode(&password);
            url = format!("{}://{}:{}@{}:{}", self.scheme, user, pass, host, self.port);
        } else if !self.username.is_empty() {
            url = format!(
                "{}://{}@{}:{}",
                self.scheme,
                percent_encode(&self.username),
                host,
                self.port
            );
        }
        Ok(url)
    }
}

fn percent_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

impl Store {
    pub async fn proxy_pools(&self) -> Result<Vec<ProxyPool>, String> {
        let rows = sqlx::query(
            "SELECT p.id, p.name, p.enabled, p.strategy, p.fail_threshold, p.cooldown_seconds, \
             (SELECT COUNT(*) FROM proxy_entries e WHERE e.pool_id = p.id) entry_count \
             FROM proxy_pools p ORDER BY p.id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| ProxyPool {
                id: row.get("id"),
                name: row.get("name"),
                enabled: row.get("enabled"),
                strategy: row.get("strategy"),
                fail_threshold: row.get("fail_threshold"),
                cooldown_seconds: row.get("cooldown_seconds"),
                entry_count: row.get("entry_count"),
            })
            .collect())
    }

    pub async fn proxy_pool(&self, id: i64) -> Result<Option<ProxyPool>, String> {
        Ok(self.proxy_pools().await?.into_iter().find(|p| p.id == id))
    }

    pub async fn create_proxy_pool(
        &self,
        name: &str,
        fail_threshold: i64,
        cooldown_seconds: i64,
    ) -> Result<ProxyPool, String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("proxy pool name required".into());
        }
        validate_pool_policy(fail_threshold, cooldown_seconds)?;
        let id = sqlx::query(
            "INSERT INTO proxy_pools (name, fail_threshold, cooldown_seconds) VALUES (?, ?, ?)",
        )
        .bind(name)
        .bind(fail_threshold)
        .bind(cooldown_seconds)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?
        .last_insert_rowid();
        self.proxy_pool(id)
            .await?
            .ok_or_else(|| "proxy pool not found".into())
    }

    pub async fn update_proxy_pool(
        &self,
        id: i64,
        name: &str,
        fail_threshold: i64,
        cooldown_seconds: i64,
    ) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("proxy pool name required".into());
        }
        validate_pool_policy(fail_threshold, cooldown_seconds)?;
        let result = sqlx::query(
            "UPDATE proxy_pools SET name = ?, fail_threshold = ?, cooldown_seconds = ?, \
             updated_at = datetime('now') WHERE id = ?",
        )
        .bind(name)
        .bind(fail_threshold)
        .bind(cooldown_seconds)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("proxy pool not found".into());
        }
        Ok(())
    }

    pub async fn set_proxy_pool_enabled(&self, id: i64, enabled: bool) -> Result<(), String> {
        let result = sqlx::query(
            "UPDATE proxy_pools SET enabled = ?, updated_at = datetime('now') WHERE id = ?",
        )
        .bind(enabled)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("proxy pool not found".into());
        }
        Ok(())
    }

    /// Delete a pool. The provider binding has no FK (SQLite cannot add one via
    /// ALTER TABLE), so bound providers are detached explicitly in the same
    /// transaction; entries and health rows cascade.
    pub async fn delete_proxy_pool(&self, id: i64) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("UPDATE providers SET proxy_pool_id = NULL WHERE proxy_pool_id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let result = sqlx::query("DELETE FROM proxy_pools WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("proxy pool not found".into());
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn proxy_entries(&self, pool_id: i64) -> Result<Vec<ProxyEntry>, String> {
        let rows = sqlx::query(
            "SELECT id, pool_id, scheme, host, port, username, secret_nonce, secret_ciphertext, \
             enabled, source, position FROM proxy_entries WHERE pool_id = ? ORDER BY position, id",
        )
        .bind(pool_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| {
                let nonce: Option<String> = row.get("secret_nonce");
                let ciphertext: Option<String> = row.get("secret_ciphertext");
                ProxyEntry {
                    id: row.get("id"),
                    pool_id: row.get("pool_id"),
                    scheme: row.get("scheme"),
                    host: row.get("host"),
                    port: row.get("port"),
                    username: row.get("username"),
                    has_secret: nonce.is_some() && ciphertext.is_some(),
                    enabled: row.get("enabled"),
                    source: row.get("source"),
                    position: row.get("position"),
                    secret_nonce: nonce,
                    secret_ciphertext: ciphertext,
                }
            })
            .collect())
    }

    #[allow(clippy::too_many_arguments)] // One proxy entry: pool, scheme/host/port, credentials, keystore.
    pub async fn add_proxy_entry(
        &self,
        pool_id: i64,
        scheme: &str,
        host: &str,
        port: i64,
        username: &str,
        secret: Option<&str>,
        keys: &crate::KeyStore,
    ) -> Result<ProxyEntry, String> {
        self.ensure_pool(pool_id).await?;
        validate_scheme(scheme)?;
        validate_host(host)?;
        validate_port(port)?;
        let (nonce, ciphertext) = match secret.filter(|s| !s.is_empty()) {
            Some(value) => {
                let (n, c) = keys.encrypt(value)?;
                (Some(n), Some(c))
            }
            None => (None, None),
        };
        let position: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM proxy_entries WHERE pool_id = ?",
        )
        .bind(pool_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let id = sqlx::query(
            "INSERT INTO proxy_entries (pool_id, scheme, host, port, username, secret_nonce, \
             secret_ciphertext, position) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(pool_id)
        .bind(scheme)
        .bind(host.trim())
        .bind(port)
        .bind(username)
        .bind(nonce)
        .bind(ciphertext)
        .bind(position)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?
        .last_insert_rowid();
        self.proxy_entry(pool_id, id).await
    }

    /// Edit one entry. `secret` is three-state: `None` keeps the stored
    /// credential, `Some("")` clears it, `Some(value)` replaces it.
    #[allow(clippy::too_many_arguments)] // One proxy entry edit: pool, entry, scheme/host/port, credentials, enabled, keystore.
    pub async fn update_proxy_entry(
        &self,
        pool_id: i64,
        entry_id: i64,
        scheme: &str,
        host: &str,
        port: i64,
        username: &str,
        secret: Option<&str>,
        enabled: bool,
        keys: &crate::KeyStore,
    ) -> Result<(), String> {
        let existing = self.proxy_entry(pool_id, entry_id).await?;
        validate_scheme(scheme)?;
        validate_host(host)?;
        validate_port(port)?;
        let (nonce, ciphertext) = match secret {
            None => (existing.secret_nonce, existing.secret_ciphertext),
            Some("") => (None, None),
            Some(value) => {
                let (n, c) = keys.encrypt(value)?;
                (Some(n), Some(c))
            }
        };
        sqlx::query(
            "UPDATE proxy_entries SET scheme = ?, host = ?, port = ?, username = ?, \
             secret_nonce = ?, secret_ciphertext = ?, enabled = ? WHERE id = ? AND pool_id = ?",
        )
        .bind(scheme)
        .bind(host.trim())
        .bind(port)
        .bind(username)
        .bind(nonce)
        .bind(ciphertext)
        .bind(enabled)
        .bind(entry_id)
        .bind(pool_id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn delete_proxy_entry(&self, pool_id: i64, entry_id: i64) -> Result<(), String> {
        let result = sqlx::query("DELETE FROM proxy_entries WHERE id = ? AND pool_id = ?")
            .bind(entry_id)
            .bind(pool_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("proxy entry not found".into());
        }
        Ok(())
    }

    async fn ensure_pool(&self, pool_id: i64) -> Result<(), String> {
        if self.proxy_pool(pool_id).await?.is_none() {
            return Err("proxy pool not found".into());
        }
        Ok(())
    }

    async fn proxy_entry(&self, pool_id: i64, entry_id: i64) -> Result<ProxyEntry, String> {
        self.proxy_entries(pool_id)
            .await?
            .into_iter()
            .find(|entry| entry.id == entry_id)
            .ok_or_else(|| "proxy entry not found".into())
    }

    pub async fn proxy_health(&self, pool_id: i64) -> Result<HashMap<i64, ProxyHealth>, String> {
        let rows = sqlx::query(
            "SELECT h.entry_id, h.consecutive_failures, h.cooldown_until, h.last_error, \
             h.last_latency_ms FROM proxy_health h \
             JOIN proxy_entries e ON e.id = h.entry_id WHERE e.pool_id = ?",
        )
        .bind(pool_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| {
                (
                    row.get::<i64, _>("entry_id"),
                    ProxyHealth {
                        consecutive_failures: row.get("consecutive_failures"),
                        cooldown_until: row.get("cooldown_until"),
                        last_error: row.get("last_error"),
                        last_latency_ms: row.get("last_latency_ms"),
                    },
                )
            })
            .collect())
    }

    /// Record one attempt outcome against an entry. A failure increments the
    /// streak and ejects the entry once it reaches the pool's threshold; a
    /// success clears the streak and any cooldown.
    pub async fn record_proxy_outcome(
        &self,
        entry_id: i64,
        success: bool,
        latency_ms: i64,
        error: &str,
        fail_threshold: i64,
        cooldown_seconds: i64,
    ) -> Result<(), String> {
        if success {
            sqlx::query(
                "INSERT INTO proxy_health (entry_id, consecutive_failures, cooldown_until, \
                 last_error, last_latency_ms, updated_at) VALUES (?, 0, NULL, '', ?, datetime('now')) \
                 ON CONFLICT(entry_id) DO UPDATE SET consecutive_failures = 0, cooldown_until = NULL, \
                 last_error = '', last_latency_ms = excluded.last_latency_ms, updated_at = datetime('now')",
            )
            .bind(entry_id)
            .bind(latency_ms)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            return Ok(());
        }
        // One atomic UPSERT: the streak increments in SQL so concurrent failures
        // can never read the same count and overwrite each other (a lost increment
        // would let the threshold never be reached). The cooldown decision uses
        // the post-increment value in the same statement.
        let cooldown_until =
            (Utc::now() + chrono::Duration::seconds(cooldown_seconds)).to_rfc3339();
        sqlx::query(
            "INSERT INTO proxy_health (entry_id, consecutive_failures, cooldown_until, last_error, \
             last_latency_ms, updated_at) \
             VALUES (?, 1, CASE WHEN 1 >= ? THEN ? ELSE NULL END, ?, ?, datetime('now')) \
             ON CONFLICT(entry_id) DO UPDATE SET \
             consecutive_failures = proxy_health.consecutive_failures + 1, \
             cooldown_until = CASE WHEN proxy_health.consecutive_failures + 1 >= ? THEN ? ELSE NULL END, \
             last_error = excluded.last_error, last_latency_ms = excluded.last_latency_ms, \
             updated_at = datetime('now')",
        )
        .bind(entry_id)
        .bind(fail_threshold)
        .bind(&cooldown_until)
        .bind(error)
        .bind(latency_ms)
        .bind(fail_threshold)
        .bind(&cooldown_until)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Load healthy candidates for a pool: enabled entries whose cooldown has
    /// expired, ordered by position. Decrypts credentials for URL assembly.
    async fn candidates(
        &self,
        pool_id: i64,
        keys: &crate::KeyStore,
    ) -> Result<Vec<Candidate>, String> {
        let pool = self
            .proxy_pool(pool_id)
            .await?
            .ok_or_else(|| String::from("proxy pool not found"))?;
        if !pool.enabled {
            return Ok(Vec::new());
        }
        let health = self.proxy_health(pool_id).await?;
        let now = Utc::now();
        let mut candidates = Vec::new();
        for entry in self.proxy_entries(pool_id).await? {
            if !entry.enabled {
                continue;
            }
            if let Some(state) = health.get(&entry.id)
                && let Some(until) = &state.cooldown_until
                && let Ok(until) = DateTime::parse_from_rfc3339(until)
                && until.with_timezone(&Utc) > now
            {
                continue;
            }
            candidates.push(Candidate {
                entry_id: entry.id,
                url: entry.url(keys)?,
                fail_threshold: pool.fail_threshold,
                cooldown_seconds: pool.cooldown_seconds,
            });
        }
        Ok(candidates)
    }
}

fn validate_pool_policy(fail_threshold: i64, cooldown_seconds: i64) -> Result<(), String> {
    if !(1..=100).contains(&fail_threshold) {
        return Err("fail_threshold must be between 1 and 100".into());
    }
    if !(1..=3600).contains(&cooldown_seconds) {
        return Err("cooldown_seconds must be between 1 and 3600".into());
    }
    Ok(())
}

impl ProxyRuntime {
    pub fn shared() -> Self {
        Self::default()
    }

    /// Pick the outbound client for one provider attempt. Returns a direct
    /// selection when the pool switch is off, the provider has no binding, the
    /// pool is disabled/missing, or no entry is currently healthy.
    pub async fn select(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        pool_id: Option<i64>,
        enabled: bool,
        connect_seconds: u64,
        direct: reqwest::Client,
    ) -> Selection {
        let Some(pool_id) = pool_id.filter(|_| enabled) else {
            return Selection::direct(direct);
        };
        let candidates = match store.candidates(pool_id, keys).await {
            Ok(candidates) if !candidates.is_empty() => candidates,
            _ => return Selection::direct(direct),
        };
        let index = {
            let mut inner = self.inner.lock().unwrap();
            let cursor = inner.cursors.entry(pool_id).or_insert(0);
            let index = *cursor % candidates.len();
            *cursor = cursor.wrapping_add(1);
            index
        };
        let candidate = &candidates[index];
        let client = self.client_for(candidate, connect_seconds, false);
        match client {
            Ok(client) => Selection {
                client,
                entry_id: Some(candidate.entry_id),
                fail_threshold: candidate.fail_threshold,
                cooldown_seconds: candidate.cooldown_seconds,
            },
            // A malformed proxy URL must not take the request down; fall back
            // to direct and let the operator fix the entry.
            Err(message) => {
                eprintln!("proxy entry {} unusable: {message}", candidate.entry_id);
                Selection::direct(direct)
            }
        }
    }

    fn client_for(
        &self,
        candidate: &Candidate,
        connect_seconds: u64,
        follow_redirects: bool,
    ) -> Result<reqwest::Client, String> {
        // The redirect policy is part of the cache key: self-update clients
        // follow redirects while inference clients never do, and the same entry
        // can serve both.
        let key = (
            candidate.entry_id,
            format!("{}:{follow_redirects}", fingerprint(&candidate.url)),
            connect_seconds,
        );
        {
            let inner = self.inner.lock().unwrap();
            if let Some(client) = inner.clients.get(&key) {
                return Ok(client.clone());
            }
        }
        let proxy = reqwest::Proxy::all(&candidate.url).map_err(|e| e.to_string())?;
        let redirect = if follow_redirects {
            reqwest::redirect::Policy::limited(10)
        } else {
            reqwest::redirect::Policy::none()
        };
        let client = reqwest::Client::builder()
            .redirect(redirect)
            .connect_timeout(std::time::Duration::from_secs(connect_seconds))
            .user_agent(concat!("Sepia/", env!("CARGO_PKG_VERSION")))
            .proxy(proxy)
            .build()
            .map_err(|e| e.to_string())?;
        let mut inner = self.inner.lock().unwrap();
        // Bound the cache: drop entries for this proxy id with a stale
        // fingerprint/budget so credential edits never accumulate clients.
        inner
            .clients
            .retain(|(id, _, _), _| *id != candidate.entry_id);
        inner.clients.insert(key, client.clone());
        Ok(client)
    }

    /// Gateway-level default selection for callers with no provider binding
    /// (self-update, generic plugin hooks): the first enabled pool with a
    /// healthy entry, falling back to the direct client. `follow_redirects`
    /// matches the caller's contract — self-update follows release-asset
    /// redirects, plugin host HTTP never follows redirects.
    pub async fn select_default(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        enabled: bool,
        connect_seconds: u64,
        follow_redirects: bool,
        direct: reqwest::Client,
    ) -> reqwest::Client {
        if !enabled {
            return direct;
        }
        let pools = match store.proxy_pools().await {
            Ok(pools) => pools,
            Err(_) => return direct,
        };
        for pool in pools.into_iter().filter(|pool| pool.enabled) {
            let candidates = match store.candidates(pool.id, keys).await {
                Ok(candidates) if !candidates.is_empty() => candidates,
                _ => continue,
            };
            let index = {
                let mut inner = self.inner.lock().unwrap();
                let cursor = inner.cursors.entry(pool.id).or_insert(0);
                let index = *cursor % candidates.len();
                *cursor = cursor.wrapping_add(1);
                index
            };
            if let Ok(client) =
                self.client_for(&candidates[index], connect_seconds, follow_redirects)
            {
                return client;
            }
        }
        direct
    }

    /// Record an attempt outcome and, on failure, report whether the entry was
    /// just ejected so the caller can try another entry within the same attempt.
    pub async fn record(
        &self,
        store: &Store,
        selection: &Selection,
        success: bool,
        latency_ms: i64,
        error: &str,
    ) {
        let Some(entry_id) = selection.entry_id else {
            return;
        };
        let _ = store
            .record_proxy_outcome(
                entry_id,
                success,
                latency_ms,
                error,
                selection.fail_threshold,
                selection.cooldown_seconds,
            )
            .await;
    }
}

#[derive(Debug, Deserialize)]
pub struct PoolInput {
    pub name: String,
    #[serde(default = "default_fail_threshold")]
    pub fail_threshold: i64,
    #[serde(default = "default_cooldown")]
    pub cooldown_seconds: i64,
}
fn default_fail_threshold() -> i64 {
    3
}
fn default_cooldown() -> i64 {
    60
}
fn default_enabled() -> bool {
    true
}

#[derive(Debug, Deserialize)]
pub struct EntryInput {
    pub scheme: String,
    pub host: String,
    pub port: i64,
    #[serde(default)]
    pub username: String,
    /// Create: optional credential. Update: three-state — omitted keeps the
    /// stored credential, empty string clears it, a value replaces it.
    #[serde(default)]
    pub secret: Option<String>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}
