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
//! Monitor probes use a fresh client to observe their own connection phase.

use crate::Store;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::Row;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const SCHEMES: &[&str] = &["http", "https", "socks5", "socks5h"];

/// Reserve an OS-bindable inlet while holding SQLite's writer lock. The
/// listener stays open through the caller's configuration write, then is
/// released immediately before sing-box binds it.
async fn reserve_tunnel_port(
    tx: &mut crate::database::DatabaseTransaction<'_>,
    entry_id: i64,
) -> Result<(i64, std::net::TcpListener), String> {
    let result = sqlx::query("UPDATE proxy_entries SET local_port = local_port WHERE id = ?")
        .bind(entry_id)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    if result.rows_affected() == 0 {
        return Err("proxy entry not found".into());
    }
    let current: Option<i64> =
        sqlx::query_scalar("SELECT local_port FROM proxy_entries WHERE id = ?")
            .bind(entry_id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let used: std::collections::HashSet<i64> = sqlx::query_scalar(
        "SELECT local_port FROM proxy_entries WHERE local_port IS NOT NULL AND id != ?",
    )
    .bind(entry_id)
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?
    .into_iter()
    .collect();
    let candidates = current.into_iter().chain(19000..=65535);
    for port in candidates {
        if used.contains(&port) {
            continue;
        }
        let Ok(listener) =
            std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port as u16))
        else {
            continue;
        };
        sqlx::query("UPDATE proxy_entries SET local_port = ? WHERE id = ?")
            .bind(port)
            .bind(entry_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        return Ok((port, listener));
    }
    Err("no free tunnel inlet port available (19000-65535)".into())
}

async fn assign_tunnel_port(
    tx: &mut crate::database::DatabaseTransaction<'_>,
    entry_id: i64,
) -> Result<(), String> {
    reserve_tunnel_port(tx, entry_id).await?;
    Ok(())
}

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
    pub subscription_id: Option<i64>,
    pub position: i64,
    /// Tunnel node (vmess/vless/trojan/ss): the sing-box sidecar exposes a
    /// loopback SOCKS inlet on this port; the entry connects through it.
    pub is_tunnel: bool,
    pub local_port: Option<i64>,
    #[serde(skip)]
    tunnel_nonce: Option<String>,
    #[serde(skip)]
    tunnel_ciphertext: Option<String>,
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

/// One subscription feed bound to a pool. The URL embeds account tokens, so
/// the wire only ever carries `url_masked`; the full URL stays in the database
/// and is used solely for fetching.
#[derive(Debug, Clone, Serialize)]
pub struct ProxySubscription {
    pub id: i64,
    pub pool_id: i64,
    pub url_masked: String,
    pub format: String,
    pub refresh_seconds: i64,
    pub enabled: bool,
    pub last_refreshed_at: Option<String>,
    pub last_error: String,
    pub last_imported: i64,
    pub last_skipped: i64,
    #[serde(skip)]
    url: String,
    #[serde(skip)]
    generation: String,
}

/// A decrypted entry plus the pool's health policy, ready for selection.
pub struct Candidate {
    pub entry_id: i64,
    pub url: String,
    pub fail_threshold: i64,
    pub cooldown_seconds: i64,
}

impl Candidate {
    pub(crate) fn client_builder(
        &self,
        connect_seconds: u64,
        follow_redirects: bool,
    ) -> Result<reqwest::ClientBuilder, String> {
        let proxy = reqwest::Proxy::all(&self.url).map_err(|e| e.to_string())?;
        let redirect = if follow_redirects {
            reqwest::redirect::Policy::limited(10)
        } else {
            reqwest::redirect::Policy::none()
        };
        Ok(reqwest::Client::builder()
            .redirect(redirect)
            .connect_timeout(std::time::Duration::from_secs(connect_seconds))
            .user_agent(concat!("Sepia/", env!("CARGO_PKG_VERSION")))
            .proxy(proxy))
    }
}

/// Tunnel inlets whose sing-box listener is confirmed live, as
/// `(entry id, local port)` pairs: a reused entry id with a new port must
/// not inherit the readiness of the inlet it replaced.
pub type ReadyInlets = std::collections::HashSet<(i64, i64)>;

#[derive(Default)]
struct Runtime {
    /// Per-pool round-robin cursor over the healthy candidate list.
    cursors: HashMap<i64, usize>,
    default_cursors: HashMap<i64, usize>,
    /// Cached outbound clients keyed by (entry id, url fingerprint, connect
    /// budget). A credential/address edit changes the fingerprint and rebuilds.
    clients: HashMap<(i64, String, u64), reqwest::Client>,
    /// Tunnel entries whose sing-box inlet is currently listening; filled by
    /// the supervisor, consulted (never mutated) during selection.
    ready: ReadyInlets,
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
    if SCHEMES.contains(&scheme) || is_tunnel_scheme(scheme) {
        Ok(())
    } else {
        Err("proxy scheme must be http, https, socks5, socks5h, vmess, vless, trojan or ss".into())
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

/// Whether a scheme is served by the local sing-box sidecar rather than by
/// reqwest directly.
pub fn is_tunnel_scheme(scheme: &str) -> bool {
    crate::proxy_feed::TUNNEL_SCHEMES.contains(&scheme)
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

    /// Decrypt the sing-box outbound spec for a tunnel node.
    pub fn tunnel_spec(&self, keys: &crate::KeyStore) -> Result<Option<serde_json::Value>, String> {
        match (&self.tunnel_nonce, &self.tunnel_ciphertext) {
            (Some(nonce), Some(ciphertext)) => {
                let plain = keys.decrypt(nonce, ciphertext)?;
                let value = serde_json::from_str(&plain)
                    .map_err(|e| format!("tunnel spec unreadable: {e}"))?;
                Ok(Some(value))
            }
            _ => Ok(None),
        }
    }
}

/// Percent-encode credentials for URL userinfo. NOT form_urlencoded: that
/// maps a space to '+', which a URL parser decodes back as a literal '+' —
/// the proxy would receive the wrong password and 407 a healthy node.
fn percent_encode(value: &str) -> String {
    const USERINFO: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'~');
    percent_encoding::utf8_percent_encode(value, USERINFO).to_string()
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
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO proxy_pools (name, fail_threshold, cooldown_seconds) VALUES (?, ?, ?)",
            )
            .bind(name)
            .bind(fail_threshold)
            .bind(cooldown_seconds),
        )
        .await
        .map_err(|e| e.to_string())?;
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
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let result = sqlx::query("DELETE FROM proxy_pools WHERE id = ?")
            .bind(id)
            .execute(&mut tx)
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
             enabled, source, subscription_id, position, tunnel_nonce, tunnel_ciphertext, local_port \
             FROM proxy_entries WHERE pool_id = ? ORDER BY position, id",
        )
        .bind(pool_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(proxy_entry_from_row).collect())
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
        // Tunnel schemes need an encrypted sing-box spec this API cannot
        // carry; a plain row with a tunnel scheme would be a dead entry.
        if is_tunnel_scheme(scheme) {
            return Err(
                "tunnel nodes are imported via subscriptions or paste-import, not the entry API"
                    .into(),
            );
        }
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
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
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
            .bind(position),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.proxy_entry(pool_id, id).await
    }

    /// Apply the enabled flag of a freshly created entry. `add_proxy_entry`
    /// keeps the legacy always-enabled insert so its many callers stay valid;
    /// the admin create handler honors `EntryInput.enabled` through this call.
    pub async fn set_proxy_entry_enabled(
        &self,
        pool_id: i64,
        entry_id: i64,
        enabled: bool,
    ) -> Result<(), String> {
        let result =
            sqlx::query("UPDATE proxy_entries SET enabled = ? WHERE id = ? AND pool_id = ?")
                .bind(enabled)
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

    // SQLite callers acquire the writer before reading. On server databases
    // lock the selected rows after taking sepia_write_lock.
    fn proxy_entry_lock_clause(&self) -> &'static str {
        if self.pool.kind() == crate::database::DatabaseKind::Sqlite {
            ""
        } else {
            " FOR UPDATE"
        }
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
        // Acquire the writer before reading the value an omitted secret keeps.
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let lock = self.proxy_entry_lock_clause();
        let existing = sqlx::query(&format!(
            "SELECT id, pool_id, scheme, host, port, username, secret_nonce, secret_ciphertext, \
             enabled, source, subscription_id, position, tunnel_nonce, tunnel_ciphertext, local_port \
             FROM proxy_entries WHERE id = ? AND pool_id = ?{lock}",
        ))
        .bind(entry_id)
        .bind(pool_id)
        .fetch_optional(&mut tx)
        .await
        .map_err(|e| e.to_string())?
        .map(proxy_entry_from_row)
        .ok_or_else(|| "proxy entry not found".to_string())?;
        validate_scheme(scheme)?;
        validate_host(host)?;
        validate_port(port)?;
        // The scheme class (plain vs tunnel) is immutable here: a plain row
        // turned tunnel would have no spec, and a tunnel turned plain would
        // leave its encrypted spec feeding a ghost inlet.
        if existing.is_tunnel != is_tunnel_scheme(scheme) {
            return Err("a proxy entry cannot change between plain and tunnel schemes".into());
        }
        // A tunnel node's address lives inside its encrypted subscription
        // spec; editing host/port here would silently diverge from it.
        if existing.is_tunnel
            && (existing.scheme != scheme || existing.host != host.trim() || existing.port != port)
        {
            return Err("tunnel node address is owned by its subscription spec".into());
        }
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
        .execute(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        // The locked read proves existence even if MySQL reports no changes.
        tx.commit().await.map_err(|e| e.to_string())
    }

    pub async fn delete_proxy_entry(&self, pool_id: i64, entry_id: i64) -> Result<(), String> {
        // Take the same writer lock as the subscription merge before touching
        // entries. InnoDB can lock primary and secondary indexes in opposite
        // orders for a single DELETE and the merge's locking read.
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        let result = sqlx::query("DELETE FROM proxy_entries WHERE id = ? AND pool_id = ?")
            .bind(entry_id)
            .bind(pool_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("proxy entry not found".into());
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    /// Assign an inlet with database uniqueness and OS bindability checks.
    pub async fn ensure_tunnel_port(&self, entry_id: i64) -> Result<i64, String> {
        let (port, _reservation) = self.reserve_tunnel_port(entry_id).await?;
        Ok(port)
    }

    pub async fn reserve_tunnel_port(
        &self,
        entry_id: i64,
    ) -> Result<(i64, std::net::TcpListener), String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        let reservation = reserve_tunnel_port(&mut tx, entry_id).await?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(reservation)
    }

    /// Every entry id still stored, for pruning the runtime client cache.
    pub async fn proxy_entry_ids(&self) -> Result<std::collections::HashSet<i64>, String> {
        let ids: Vec<i64> = sqlx::query_scalar("SELECT id FROM proxy_entries")
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(ids.into_iter().collect())
    }

    /// Every tunnel entry across all pools, for the sing-box supervisor.
    pub async fn tunnel_entries(&self) -> Result<Vec<ProxyEntry>, String> {
        let rows = sqlx::query(
            "SELECT id, pool_id, scheme, host, port, username, secret_nonce, secret_ciphertext, \
             enabled, source, subscription_id, position, tunnel_nonce, tunnel_ciphertext, local_port \
             FROM proxy_entries WHERE tunnel_ciphertext IS NOT NULL ORDER BY id",
        )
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
                    subscription_id: row.get("subscription_id"),
                    position: row.get("position"),
                    is_tunnel: true,
                    local_port: row.get("local_port"),
                    tunnel_nonce: row.get("tunnel_nonce"),
                    tunnel_ciphertext: row.get("tunnel_ciphertext"),
                    secret_nonce: nonce,
                    secret_ciphertext: ciphertext,
                }
            })
            .collect())
    }

    /// Insert one tunnel node parsed from a feed or a pasted share link. The
    /// outbound spec is encrypted exactly like credentials; the inlet port is
    /// assigned after insertion so it never collides with another entry's.
    /// `subscription_id` is `None` for manually imported (static) nodes, which
    /// subscription deletion must never remove.
    pub async fn add_tunnel_entry(
        &self,
        pool_id: i64,
        subscription_id: Option<i64>,
        node: &crate::proxy_feed::FeedNode,
        keys: &crate::KeyStore,
    ) -> Result<ProxyEntry, String> {
        let spec = node
            .tunnel
            .as_ref()
            .ok_or_else(|| String::from("tunnel node has no outbound spec"))?;
        let (nonce, ciphertext) = keys.encrypt(&spec.to_string())?;
        let position: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM proxy_entries WHERE pool_id = ?",
        )
        .bind(pool_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO proxy_entries (pool_id, scheme, host, port, username, \
                 tunnel_nonce, tunnel_ciphertext, source, subscription_id, position) \
                 VALUES (?, ?, ?, ?, '', ?, ?, ?, ?, ?)",
            )
            .bind(pool_id)
            .bind(&node.scheme)
            .bind(&node.host)
            .bind(node.port)
            .bind(nonce)
            .bind(ciphertext)
            .bind(if subscription_id.is_some() {
                "subscription"
            } else {
                "static"
            })
            .bind(subscription_id)
            .bind(position),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.ensure_tunnel_port(id).await?;
        self.proxy_entry(pool_id, id).await
    }

    /// Import pasted share links (vmess/vless/trojan/ss and plain proxy URIs)
    /// into a pool as static entries. The body is parsed exactly like a
    /// subscription feed; nodes already present in the pool (same merge
    /// identity) are skipped, so re-pasting the same links is idempotent.
    pub async fn import_proxy_nodes(
        &self,
        pool_id: i64,
        body: &str,
        keys: &crate::KeyStore,
    ) -> Result<(usize, usize), String> {
        self.ensure_pool(pool_id).await?;
        let feed = crate::proxy_feed::parse_feed("auto", body)?;
        let existing = self.proxy_entries(pool_id).await?;
        let mut identities: std::collections::HashSet<(String, String, i64, String)> = existing
            .iter()
            .map(|entry| {
                let account = match entry.tunnel_spec(keys) {
                    Ok(Some(spec)) => fingerprint(&spec.to_string()),
                    _ => entry.username.clone(),
                };
                (
                    entry.scheme.clone(),
                    entry.host.clone(),
                    entry.port,
                    account,
                )
            })
            .collect();
        let mut imported = 0usize;
        for node in &feed.nodes {
            if !identities.insert(node.identity()) {
                continue;
            }
            if node.tunnel.is_some() {
                self.add_tunnel_entry(pool_id, None, node, keys).await?;
            } else {
                self.add_proxy_entry(
                    pool_id,
                    &node.scheme,
                    &node.host,
                    node.port,
                    &node.username,
                    Some(node.password.as_str()).filter(|value| !value.is_empty()),
                    keys,
                )
                .await?;
            }
            imported += 1;
        }
        Ok((imported, feed.skipped))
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

    /// Load enabled entries outside cooldown in pool order. Imported entries
    /// also require an enabled subscription belonging to this pool.
    pub async fn candidates(
        &self,
        pool_id: i64,
        keys: &crate::KeyStore,
        tunnel_ready: &ReadyInlets,
    ) -> Result<Vec<Candidate>, String> {
        let pool = self
            .proxy_pool(pool_id)
            .await?
            .ok_or_else(|| String::from("proxy pool not found"))?;
        if !pool.enabled {
            return Ok(Vec::new());
        }
        let health = self.proxy_health(pool_id).await?;
        let entries = sqlx::query(
            "SELECT e.* FROM proxy_entries e WHERE e.pool_id = ? AND e.enabled = 1 \
             AND (e.subscription_id IS NULL OR EXISTS (\
                 SELECT 1 FROM proxy_subscriptions s WHERE s.id = e.subscription_id \
                 AND s.pool_id = e.pool_id AND s.enabled = 1\
             )) ORDER BY e.position, e.id",
        )
        .bind(pool_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let now = Utc::now();
        let mut candidates = Vec::new();
        for entry in entries.into_iter().map(proxy_entry_from_row) {
            if let Some(state) = health.get(&entry.id)
                && let Some(until) = &state.cooldown_until
                && let Ok(until) = DateTime::parse_from_rfc3339(until)
                && until.with_timezone(&Utc) > now
            {
                continue;
            }
            // Tunnel nodes route through their sing-box inlet; an inlet that
            // is not up yet is simply not a candidate (direct fallback).
            // socks5h: the target hostname must be resolved by the tunnel
            // exit, never on the gateway host (leak/pollution/unreachable).
            let url = if entry.is_tunnel {
                let Some(port) = entry
                    .local_port
                    .filter(|&port| tunnel_ready.contains(&(entry.id, port)))
                else {
                    continue;
                };
                format!("socks5h://127.0.0.1:{port}")
            } else {
                entry.url(keys)?
            };
            candidates.push(Candidate {
                entry_id: entry.id,
                url,
                fail_threshold: pool.fail_threshold,
                cooldown_seconds: pool.cooldown_seconds,
            });
        }
        Ok(candidates)
    }

    pub async fn proxy_subscriptions(
        &self,
        pool_id: i64,
    ) -> Result<Vec<ProxySubscription>, String> {
        let rows = sqlx::query(
            "SELECT id, pool_id, url, format, refresh_seconds, enabled, last_refreshed_at, \
             last_error, last_imported, last_skipped, generation FROM proxy_subscriptions \
             WHERE pool_id = ? ORDER BY id",
        )
        .bind(pool_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(subscription_from_row).collect())
    }

    pub async fn proxy_subscription(
        &self,
        pool_id: i64,
        subscription_id: i64,
    ) -> Result<ProxySubscription, String> {
        self.proxy_subscriptions(pool_id)
            .await?
            .into_iter()
            .find(|subscription| subscription.id == subscription_id)
            .ok_or_else(|| "proxy subscription not found".into())
    }

    pub async fn create_proxy_subscription(
        &self,
        pool_id: i64,
        url: &str,
        format: &str,
        refresh_seconds: i64,
        enabled: bool,
    ) -> Result<ProxySubscription, String> {
        self.ensure_pool(pool_id).await?;
        let url = url.trim();
        validate_subscription_url(url)?;
        crate::proxy_feed::validate_format(format)?;
        validate_refresh_seconds(refresh_seconds)?;
        let id = crate::database::insert_id(
            &self.pool,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO proxy_subscriptions (pool_id, url, format, refresh_seconds, enabled, generation) \
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(pool_id)
            .bind(url)
            .bind(format)
            .bind(refresh_seconds)
            .bind(enabled)
            .bind(uuid::Uuid::new_v4().to_string()),
        )
        .await
        .map_err(|e| e.to_string())?;
        self.proxy_subscription(pool_id, id).await
    }

    /// Edit one subscription. `url` is optional: `None` keeps the stored link
    /// (the console never sees the full URL, only the mask).
    pub async fn update_proxy_subscription(
        &self,
        pool_id: i64,
        subscription_id: i64,
        url: Option<&str>,
        format: &str,
        refresh_seconds: i64,
        enabled: bool,
    ) -> Result<(), String> {
        let existing = self.proxy_subscription(pool_id, subscription_id).await?;
        let url = match url.map(str::trim).filter(|url| !url.is_empty()) {
            Some(url) => {
                validate_subscription_url(url)?;
                url.to_string()
            }
            None => existing.url,
        };
        crate::proxy_feed::validate_format(format)?;
        validate_refresh_seconds(refresh_seconds)?;
        sqlx::query(
            "UPDATE proxy_subscriptions SET url = ?, format = ?, refresh_seconds = ?, \
             enabled = ?, generation = ? WHERE id = ? AND pool_id = ?",
        )
        .bind(url)
        .bind(format)
        .bind(refresh_seconds)
        .bind(enabled)
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(subscription_id)
        .bind(pool_id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Deleting a subscription removes only its own imported entries; static
    /// entries and other subscriptions' entries survive. Health rows cascade.
    pub async fn delete_proxy_subscription(
        &self,
        pool_id: i64,
        subscription_id: i64,
    ) -> Result<(), String> {
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM proxy_entries WHERE subscription_id = ? AND pool_id = ?")
            .bind(subscription_id)
            .bind(pool_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let result = sqlx::query("DELETE FROM proxy_subscriptions WHERE id = ? AND pool_id = ?")
            .bind(subscription_id)
            .bind(pool_id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("proxy subscription not found".into());
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// All enabled subscriptions across pools, for the refresh sweep.
    pub async fn due_proxy_subscriptions(&self) -> Result<Vec<ProxySubscription>, String> {
        let rows = sqlx::query(
            "SELECT id, pool_id, url, format, refresh_seconds, enabled, last_refreshed_at, \
             last_error, last_imported, last_skipped, generation FROM proxy_subscriptions \
             WHERE enabled = 1 ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let now = Utc::now();
        Ok(rows
            .into_iter()
            .map(subscription_from_row)
            .filter(|subscription| match &subscription.last_refreshed_at {
                None => true,
                Some(stamp) => DateTime::parse_from_rfc3339(stamp)
                    .map(|last| {
                        now - last.with_timezone(&Utc)
                            >= chrono::Duration::seconds(subscription.refresh_seconds)
                    })
                    // An unparseable stamp must not wedge the feed forever.
                    .unwrap_or(true),
            })
            .collect())
    }

    /// Fetch one subscription and merge its nodes into the pool. Entries are
    /// matched by (scheme, host, port, username) identity so a refresh keeps
    /// entry ids and health state; vanished nodes are removed, new nodes are
    /// appended. A failed fetch records `last_error`, leaves entries alone,
    /// and returns Err so callers report failure instead of a false success.
    ///
    /// A console job (`Some`) is told the download bytes and the phases as
    /// they pass, and may be cancelled before the merge: a cancelled refresh
    /// ends at once with [`crate::proxy_refresh::CANCELLED`], stores nothing
    /// and leaves the entries untouched. The merge itself is never
    /// interrupted.
    pub async fn refresh_proxy_subscription(
        &self,
        subscription_id: i64,
        client: &reqwest::Client,
        keys: &crate::KeyStore,
        job: Option<&crate::proxy_refresh::ProxyRefreshJob>,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<ProxySubscription, String> {
        self.refresh_proxy_subscription_inner(subscription_id, client, keys, job, traffic)
            .await?;
        self.subscription_by_id(subscription_id)
            .await?
            .ok_or_else(|| "proxy subscription not found".into())
    }

    /// Returns whether the committed merge changed this subscription's nodes.
    pub(crate) async fn refresh_proxy_subscription_inner(
        &self,
        subscription_id: i64,
        client: &reqwest::Client,
        keys: &crate::KeyStore,
        job: Option<&crate::proxy_refresh::ProxyRefreshJob>,
        traffic: &crate::traffic::TrafficMeter,
    ) -> Result<bool, String> {
        let subscription = self
            .subscription_by_id(subscription_id)
            .await?
            .ok_or_else(|| String::from("proxy subscription not found"))?;
        let download = async {
            // reqwest's Display embeds the full request URL (with the account
            // token). Only URL-free classifications may reach logs/last_error.
            let response = client.get(&subscription.url).send().await.map_err(|e| {
                format!(
                    "subscription fetch failed: {}",
                    if e.is_timeout() {
                        "timeout"
                    } else if e.is_connect() {
                        "connection failed"
                    } else if e.is_redirect() {
                        "too many redirects"
                    } else {
                        "request error"
                    }
                )
            })?;
            if !response.status().is_success() {
                return Err(format!(
                    "subscription fetch failed: HTTP {}",
                    response.status().as_u16()
                ));
            }
            // Feeds are small node lists; cap the body WHILE streaming so a
            // misconfigured URL can never buffer unbounded data into memory.
            if response
                .content_length()
                .is_some_and(|length| length > 4 * 1024 * 1024)
            {
                return Err("subscription body exceeds 4 MiB".into());
            }
            if let Some(job) = job {
                job.set_bytes_total(response.content_length().unwrap_or(0));
            }
            let mut response = response;
            let mut bytes: Vec<u8> = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| "subscription fetch failed: body read error".to_string())?
            {
                traffic.record_system(crate::traffic::Direction::FromUpstream, chunk.len() as u64);
                if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
                    return Err("subscription body exceeds 4 MiB".into());
                }
                bytes.extend_from_slice(&chunk);
                if let Some(job) = job {
                    job.add_bytes(chunk.len() as u64);
                }
            }
            String::from_utf8(bytes).map_err(|_| "subscription body is not UTF-8".to_string())
        };
        // A cancelled job stops waiting for the download at once: the fetch
        // is dropped and nothing has been written.
        let body = match job {
            Some(job) => tokio::select! {
                body = download => body,
                _ = job.wait_for_cancel() => return Err(crate::proxy_refresh::CANCELLED.to_string()),
            },
            None => download.await,
        };
        let outcome = match body {
            Err(message) => Err(message),
            Ok(body) => {
                if let Some(job) = job {
                    job.set_parsing();
                }
                crate::proxy_feed::parse_feed(&subscription.format, &body)
            }
        };
        let feed = match outcome {
            Ok(feed) if feed.nodes.is_empty() => {
                // A parsed-but-empty feed (airport outage, unsupported types)
                // must not wipe every existing node through the vanished-node
                // delete: treat it as a failed refresh.
                Err("subscription returned no usable nodes".to_string())
            }
            outcome => outcome,
        };
        // Even a failed download or parse writes the subscription's last_error.
        // An accepted cancellation must precede and prevent either kind of write.
        if let Some(job) = job {
            #[cfg(test)]
            job.before_merge.wait().await;
            if !job.try_begin_merge() {
                return Err(crate::proxy_refresh::CANCELLED.to_string());
            }
            #[cfg(test)]
            job.merging.wait().await;
        }
        match feed {
            Ok(feed) => {
                let result = self
                    .merge_subscription_nodes(&subscription, &feed.nodes, feed.skipped as i64, keys)
                    .await;
                if let Err(message) = &result {
                    self.finish_subscription_refresh(&subscription, message, 0, 0)
                        .await?;
                }
                result
            }
            Err(message) => {
                eprintln!(
                    "proxy subscription {} ({}) refresh failed: {message}",
                    subscription_id,
                    crate::proxy_feed::mask_url(&subscription.url)
                );
                self.finish_subscription_refresh(&subscription, &message, 0, 0)
                    .await?;
                Err(message)
            }
        }
    }

    async fn subscription_by_id(&self, id: i64) -> Result<Option<ProxySubscription>, String> {
        let row = sqlx::query(
            "SELECT id, pool_id, url, format, refresh_seconds, enabled, last_refreshed_at, \
             last_error, last_imported, last_skipped, generation FROM proxy_subscriptions WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(subscription_from_row))
    }

    async fn finish_subscription_refresh(
        &self,
        subscription: &ProxySubscription,
        error: &str,
        imported: i64,
        skipped: i64,
    ) -> Result<(), String> {
        sqlx::query(
            "UPDATE proxy_subscriptions SET last_refreshed_at = ?, last_error = ?, \
             last_imported = ?, last_skipped = ? WHERE id = ? AND generation = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(error)
        .bind(imported)
        .bind(skipped)
        .bind(subscription.id)
        .bind(&subscription.generation)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn merge_subscription_nodes(
        &self,
        subscription: &ProxySubscription,
        nodes: &[crate::proxy_feed::FeedNode],
        skipped: i64,
        keys: &crate::KeyStore,
    ) -> Result<bool, String> {
        use std::collections::HashMap;
        // The whole merge is one transaction: concurrent refreshes of the same
        // subscription serialize (SQLite write lock) instead of double-inserting
        // nodes, and a deletion racing the commit can never leave orphans.
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        // Acquire the writer before establishing any WAL read snapshot.
        sqlx::query("UPDATE proxy_subscriptions SET enabled = enabled WHERE id = ?")
            .bind(subscription.id)
            .execute(&mut tx)
            .await
            .map_err(|e| e.to_string())?;
        let exists: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM proxy_subscriptions WHERE id = ? AND generation = ?",
        )
        .bind(subscription.id)
        .bind(&subscription.generation)
        .fetch_optional(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        if exists.is_none() {
            return Err("proxy subscription not found".into());
        }
        // Keep the rows we compare locked through the merge.
        let lock = self.proxy_entry_lock_clause();
        let rows = sqlx::query(&format!(
            "SELECT id, pool_id, scheme, host, port, username, secret_nonce, secret_ciphertext, \
             enabled, source, subscription_id, position, tunnel_nonce, tunnel_ciphertext, local_port \
             FROM proxy_entries WHERE pool_id = ? AND subscription_id = ? ORDER BY position, id{lock}",
        ))
        .bind(subscription.pool_id)
        .bind(subscription.id)
        .fetch_all(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        let mut owned: HashMap<(String, String, i64, String), ProxyEntry> = rows
            .into_iter()
            .map(proxy_entry_from_row)
            .map(|entry| {
                // Tunnel credentials live inside the encrypted spec, so the
                // merge identity must use the same spec hash the feed uses.
                let account = match entry.tunnel_spec(keys) {
                    Ok(Some(spec)) => fingerprint(&spec.to_string()),
                    _ => entry.username.clone(),
                };
                (
                    (
                        entry.scheme.clone(),
                        entry.host.clone(),
                        entry.port,
                        account,
                    ),
                    entry,
                )
            })
            .collect();
        let mut position: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM proxy_entries WHERE pool_id = ?",
        )
        .bind(subscription.pool_id)
        .fetch_one(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        let mut changed = false;
        let mut imported = 0usize;
        for node in nodes {
            imported += 1;
            if let Some(spec) = &node.tunnel {
                // Tunnel node: the whole outbound spec is the credential.
                let (nonce, ciphertext) = keys.encrypt(&spec.to_string())?;
                if let Some(entry) = owned.remove(&node.identity()) {
                    sqlx::query(
                        "UPDATE proxy_entries SET tunnel_nonce = ?, tunnel_ciphertext = ? \
                         WHERE id = ?",
                    )
                    .bind(nonce)
                    .bind(ciphertext)
                    .bind(entry.id)
                    .execute(&mut tx)
                    .await
                    .map_err(|e| e.to_string())?;
                } else {
                    changed = true;
                    let id = crate::database::insert_id(
                        &mut tx,
                        self.pool.kind(),
                        sqlx::query(
                            "INSERT INTO proxy_entries (pool_id, scheme, host, port, username, \
                             tunnel_nonce, tunnel_ciphertext, source, subscription_id, position) \
                             VALUES (?, ?, ?, ?, '', ?, ?, 'subscription', ?, ?)",
                        )
                        .bind(subscription.pool_id)
                        .bind(&node.scheme)
                        .bind(&node.host)
                        .bind(node.port)
                        .bind(nonce)
                        .bind(ciphertext)
                        .bind(subscription.id)
                        .bind(position),
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    position += 1;
                    assign_tunnel_port(&mut tx, id).await?;
                }
                continue;
            }
            let (nonce, ciphertext) = if node.password.is_empty() {
                (None, None)
            } else {
                let (n, c) = keys.encrypt(&node.password)?;
                (Some(n), Some(c))
            };
            if let Some(entry) = owned.remove(&node.identity()) {
                changed |= !entry.plain_secret_matches(keys, &node.password);
                sqlx::query(
                    "UPDATE proxy_entries SET secret_nonce = ?, secret_ciphertext = ? \
                     WHERE id = ?",
                )
                .bind(nonce)
                .bind(ciphertext)
                .bind(entry.id)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
            } else {
                changed = true;
                sqlx::query(
                    "INSERT INTO proxy_entries (pool_id, scheme, host, port, username, \
                     secret_nonce, secret_ciphertext, source, subscription_id, position) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, 'subscription', ?, ?)",
                )
                .bind(subscription.pool_id)
                .bind(&node.scheme)
                .bind(&node.host)
                .bind(node.port)
                .bind(&node.username)
                .bind(nonce)
                .bind(ciphertext)
                .bind(subscription.id)
                .bind(position)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
                position += 1;
            }
        }
        // Nodes that vanished from the feed lose their entries (and health).
        changed |= !owned.is_empty();
        for entry in owned.values() {
            sqlx::query("DELETE FROM proxy_entries WHERE id = ?")
                .bind(entry.id)
                .execute(&mut tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        sqlx::query(
            "UPDATE proxy_subscriptions SET last_refreshed_at = ?, last_error = '', \
             last_imported = ?, last_skipped = ? WHERE id = ? AND generation = ?",
        )
        .bind(Utc::now().to_rfc3339())
        .bind(imported as i64)
        .bind(skipped)
        .bind(subscription.id)
        .bind(&subscription.generation)
        .execute(&mut tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(changed)
    }
}

impl ProxyEntry {
    // Compare effective values before replacing the encrypted columns. A partial
    // or unreadable old value can still be repaired by the normal merge.
    fn plain_secret_matches(&self, keys: &crate::KeyStore, incoming: &str) -> bool {
        match (&self.secret_nonce, &self.secret_ciphertext) {
            (None, None) => incoming.is_empty(),
            (Some(nonce), Some(ciphertext)) if !incoming.is_empty() => keys
                .decrypt(nonce, ciphertext)
                .is_ok_and(|current| *current == incoming),
            _ => false,
        }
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

    /// Snapshot which tunnel entries have a live inlet right now.
    pub fn tunnel_ready(&self) -> ReadyInlets {
        self.inner.lock().unwrap().ready.clone()
    }

    /// Supervisor-only: publish the set of live tunnel inlets.
    pub fn set_ready(&self, ready: ReadyInlets) {
        self.inner.lock().unwrap().ready = ready;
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
        self.select_with_client(store, keys, pool_id, enabled, direct, |candidate| {
            self.client_for(candidate, connect_seconds, false)
        })
        .await
    }

    pub(crate) async fn select_with_client(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        pool_id: Option<i64>,
        enabled: bool,
        direct: reqwest::Client,
        make_client: impl FnOnce(&Candidate) -> Result<reqwest::Client, String>,
    ) -> Selection {
        let Ok(Some(candidate)) = self.pick_candidate(store, keys, pool_id, enabled).await else {
            return Selection::direct(direct);
        };
        match make_client(&candidate) {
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

    // None is an intentional direct connection. Only HTTP may also fall back
    // to direct on Err, when the configured pool could not supply a node.
    pub(crate) async fn pick_candidate(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        pool_id: Option<i64>,
        enabled: bool,
    ) -> Result<Option<Candidate>, ()> {
        let Some(pool_id) = pool_id.filter(|_| enabled) else {
            return Ok(None);
        };
        let ready = self.tunnel_ready();
        let mut candidates = store
            .candidates(pool_id, keys, &ready)
            .await
            .map_err(|_| ())?;
        if candidates.is_empty() {
            return Err(());
        }
        let mut inner = self.inner.lock().unwrap();
        let cursor = inner.cursors.entry(pool_id).or_insert(0);
        let index = *cursor % candidates.len();
        *cursor = cursor.wrapping_add(1);
        Ok(Some(candidates.swap_remove(index)))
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
        let client = candidate
            .client_builder(connect_seconds, follow_redirects)?
            .build()
            .map_err(|e| e.to_string())?;
        let mut inner = self.inner.lock().unwrap();
        // Bound the cache: drop only the stale-fingerprint variants of this
        // entry (credential edits), keeping its other redirect/budget variants
        // so inference and self-update never rebuild each other's clients.
        let stale = format!("{}:", fingerprint(&candidate.url));
        inner
            .clients
            .retain(|(id, variant, _), _| *id != candidate.entry_id || variant.starts_with(&stale));
        inner.clients.insert(key, client.clone());
        Ok(client)
    }

    /// Gateway-level default selection for callers with no provider binding
    /// (self-update, generic plugin hooks): the first enabled pool with a
    /// healthy entry, falling back to the direct client. `follow_redirects`
    /// matches the caller's contract — self-update follows release-asset
    /// redirects, plugin host HTTP never follows redirects. Returns a
    /// Selection so callers can record health against the entry that served.
    pub async fn select_default(
        &self,
        store: &Store,
        keys: &crate::KeyStore,
        enabled: bool,
        connect_seconds: u64,
        follow_redirects: bool,
        direct: reqwest::Client,
    ) -> Selection {
        if !enabled {
            return Selection::direct(direct);
        }
        let pools = match store.proxy_pools().await {
            Ok(pools) => pools,
            Err(_) => return Selection::direct(direct),
        };
        for pool in pools.into_iter().filter(|pool| pool.enabled) {
            let ready = self.tunnel_ready();
            let candidates = match store.candidates(pool.id, keys, &ready).await {
                Ok(candidates) if !candidates.is_empty() => candidates,
                _ => continue,
            };
            let index = {
                let mut inner = self.inner.lock().unwrap();
                let cursor = inner.default_cursors.entry(pool.id).or_insert(0);
                let index = *cursor % candidates.len();
                *cursor = cursor.wrapping_add(1);
                index
            };
            let candidate = &candidates[index];
            if let Ok(client) = self.client_for(candidate, connect_seconds, follow_redirects) {
                return Selection {
                    client,
                    entry_id: Some(candidate.entry_id),
                    fail_threshold: candidate.fail_threshold,
                    cooldown_seconds: candidate.cooldown_seconds,
                };
            }
        }
        Selection::direct(direct)
    }

    /// Drop cached clients for entries that no longer exist (deleted nodes,
    /// vanished subscription entries) so their connection pools are released.
    pub fn prune_clients(&self, live_entry_ids: &std::collections::HashSet<i64>) {
        self.inner
            .lock()
            .unwrap()
            .clients
            .retain(|(id, _, _), _| live_entry_ids.contains(id));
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

#[derive(Debug, Deserialize)]
pub struct ImportInput {
    /// Pasted share links / subscription body, parsed like a feed (`auto`).
    pub body: String,
}

#[derive(Debug, Deserialize)]
pub struct SubscriptionInput {
    /// Create: required. Update: optional — omitted keeps the stored link.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_format")]
    pub format: String,
    #[serde(default = "default_refresh_seconds")]
    pub refresh_seconds: i64,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}
fn default_format() -> String {
    "auto".into()
}
fn default_refresh_seconds() -> i64 {
    3600
}

fn validate_subscription_url(url: &str) -> Result<(), String> {
    let parsed =
        url::Url::parse(url).map_err(|_| "subscription url must be a valid http(s) URL")?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none_or(str::is_empty) {
        return Err("subscription url must be a valid http(s) URL".into());
    }
    Ok(())
}

fn validate_refresh_seconds(refresh_seconds: i64) -> Result<(), String> {
    if (60..=86400).contains(&refresh_seconds) {
        Ok(())
    } else {
        Err("refresh_seconds must be between 60 and 86400".into())
    }
}

fn subscription_from_row(row: sqlx::any::AnyRow) -> ProxySubscription {
    let url: String = row.get("url");
    ProxySubscription {
        id: row.get("id"),
        pool_id: row.get("pool_id"),
        url_masked: crate::proxy_feed::mask_url(&url),
        format: row.get("format"),
        refresh_seconds: row.get("refresh_seconds"),
        enabled: row.get("enabled"),
        last_refreshed_at: row.get("last_refreshed_at"),
        last_error: row.get("last_error"),
        last_imported: row.get("last_imported"),
        last_skipped: row.get("last_skipped"),
        url,
        generation: row.get("generation"),
    }
}

fn proxy_entry_from_row(row: sqlx::any::AnyRow) -> ProxyEntry {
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
        subscription_id: row.get("subscription_id"),
        position: row.get("position"),
        is_tunnel: crate::proxy_feed::TUNNEL_SCHEMES
            .contains(&row.get::<String, _>("scheme").as_str()),
        local_port: row.get("local_port"),
        tunnel_nonce: row.get("tunnel_nonce"),
        tunnel_ciphertext: row.get("tunnel_ciphertext"),
        secret_nonce: nonce,
        secret_ciphertext: ciphertext,
    }
}

#[cfg(test)]
mod subscription_merge_tests {
    use crate::{Store, proxy_feed::FeedNode, server::AppState};

    #[tokio::test]
    async fn matched_plain_entry_uses_the_new_value_after_commit() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::connect(&directory.path().join("merge.db"))
            .await
            .unwrap();
        let state = AppState::for_testing(store.clone()).await;
        let pool = store.create_proxy_pool("Merge", 3, 60).await.unwrap();
        let sub = store
            .create_proxy_subscription(pool.id, "http://127.0.0.1/feed", "raw", 3600, true)
            .await
            .unwrap();
        let mut node = FeedNode {
            scheme: "http".into(),
            host: "127.0.0.1".into(),
            port: 8001,
            username: format!("column{}", sub.id),
            password: String::new(),
            tunnel: None,
        };
        for revision in 1..=2 {
            node.password = format!("row{revision}");
            assert!(
                store
                    .merge_subscription_nodes(&sub, std::slice::from_ref(&node), 0, &state.keys)
                    .await
                    .unwrap()
            );
            let mut entries = store.proxy_entries(pool.id).await.unwrap();
            assert_eq!(entries.len(), 1);
            let mut entry = entries.remove(0);
            assert!(entry.plain_secret_matches(&state.keys, &node.password));
            let nonce = entry.secret_nonce.take();
            assert!(!entry.plain_secret_matches(&state.keys, ""));
            entry.secret_nonce = nonce;
            entry.secret_ciphertext = None;
            assert!(!entry.plain_secret_matches(&state.keys, &node.password));
        }
    }
}
