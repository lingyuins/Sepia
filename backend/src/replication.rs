//! Primary and replica site roles.
//!
//! A gateway is a PRIMARY — the source of truth for its configuration — or a
//! REPLICA that mirrors one primary. The replica pulls: every
//! [`SYNC_INTERVAL`] it reads the primary's manifest (the configuration
//! version and the row counts of the synced tables) and, when either changed
//! or a full sync is due, downloads the configuration snapshot and replaces
//! its synced tables with it in one transaction. Only configuration mirrors:
//! channels, routes, groups, client keys, proxy pools, plugins, the AI pool,
//! workspace settings and the model Plaza reference data. Request history,
//! quotas, audit, console accounts and runtime state stay on each site.
//!
//! The two sites keep their own master keys. The primary decrypts secrets for
//! the snapshot and the replica re-encrypts them under its own key, so pairing
//! needs no key adoption and no restart; the snapshot travels only inside the
//! channel authenticated by the pairing token.

use std::{collections::BTreeMap, sync::LazyLock, time::Duration};

use axum::response::IntoResponse;
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Column, Executor, Row};
use sqlx_core::any::AnyTypeInfoKind;

use crate::{
    KeyStore,
    database::{DatabaseKind, DatabasePool, DatabaseTransaction},
    server::AppState,
    store::Store,
};

/// How often a replica checks its primary for a newer configuration.
pub const SYNC_INTERVAL: Duration = Duration::from_secs(15);
/// A replica re-downloads the whole configuration at least this often, so a
/// version bump lost to a crash between a write and its announcement heals.
const FULL_SYNC_AFTER: chrono::Duration = chrono::Duration::minutes(10);
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(20);
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(300);
/// Manifest metadata is small and should never approach a typical sync payload.
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// Leaves ample room for JSON/base64 overhead around 16 MiB plugin WASM files.
const MAX_SNAPSHOT_BYTES: usize = 128 * 1024 * 1024;
const MAX_BACKFILL_ACK_BYTES: usize = 64 * 1024;
const MAX_URL_LENGTH: usize = 2048;
const MAX_PAIRING_NAME: usize = 64;

/// One mirrored table and the columns that identify its rows.
pub struct TableSpec {
    pub name: &'static str,
    /// Primary-key columns: rows are matched on them, so a sync only
    /// rewrites rows the primary changed and removes rows it deleted — the
    /// replica's request history, quotas and conversations keep pointing at
    /// the keys, channels and routes they used.
    pub key: &'static [&'static str],
}

/// Configuration tables a replica mirrors, in parent-before-child order
/// (the order of `IMPORT_TABLE_ORDER`). Runtime and per-site tables — request
/// history, quotas, sessions, console users, proxy health, monitor history —
/// are deliberately absent.
pub const SYNCED_TABLES: &[TableSpec] = &[
    TableSpec {
        name: "catalog_meta",
        key: &["key"],
    },
    TableSpec {
        name: "channel_groups",
        key: &["id"],
    },
    TableSpec {
        name: "model_metadata",
        key: &["model"],
    },
    TableSpec {
        name: "model_source_metadata",
        key: &["model", "source"],
    },
    TableSpec {
        name: "model_groups",
        key: &["id"],
    },
    TableSpec {
        name: "proxy_pools",
        key: &["id"],
    },
    TableSpec {
        name: "proxy_subscriptions",
        key: &["id"],
    },
    TableSpec {
        name: "proxy_entries",
        key: &["id"],
    },
    TableSpec {
        name: "providers",
        key: &["id"],
    },
    TableSpec {
        name: "provider_endpoints",
        key: &["id"],
    },
    TableSpec {
        name: "provider_keys",
        key: &["id"],
    },
    TableSpec {
        name: "provider_models",
        key: &["provider_id", "model"],
    },
    TableSpec {
        name: "provider_model_sync",
        key: &["provider_id"],
    },
    TableSpec {
        name: "provider_monitor",
        key: &["provider_id"],
    },
    TableSpec {
        name: "routes",
        key: &["id"],
    },
    TableSpec {
        name: "route_candidates",
        key: &["id"],
    },
    TableSpec {
        name: "client_keys",
        key: &["id"],
    },
    TableSpec {
        name: "client_key_policies",
        key: &["client_key_id"],
    },
    TableSpec {
        name: "plugins",
        key: &["id"],
    },
    TableSpec {
        name: "plugin_secrets",
        key: &["plugin_id", "key"],
    },
    TableSpec {
        name: "ai_pool_services",
        key: &["id"],
    },
];

/// Local rows that reference a mirrored row the primary deleted without a
/// cascading foreign key. The console's own delete paths detach them the
/// same way before removing the row.
const DETACH_BEFORE_DELETE: &[(&str, &str)] = &[
    (
        "client_keys",
        "DELETE FROM quota_reservations WHERE client_key_id = ?",
    ),
    (
        "client_keys",
        "UPDATE requests SET client_key_id = NULL WHERE client_key_id = ?",
    ),
    (
        "providers",
        "UPDATE attempts SET provider_id = NULL WHERE provider_id = ?",
    ),
];

/// `(table, nonce column, ciphertext column)`: an encrypted secret the
/// primary decrypts for the snapshot and the replica re-encrypts.
const SECRET_COLUMNS: &[(&str, &str, &str)] = &[
    ("provider_keys", "nonce", "ciphertext"),
    ("client_keys", "client_key_nonce", "client_key_ciphertext"),
    ("proxy_entries", "secret_nonce", "secret_ciphertext"),
    ("proxy_entries", "tunnel_nonce", "tunnel_ciphertext"),
    ("plugin_secrets", "nonce", "ciphertext"),
    ("ai_pool_services", "nonce", "ciphertext"),
];

/// Workspace settings that describe THIS site and never mirror.
pub const LOCAL_SETTINGS: &[&str] = &[
    "workspace_name",
    "gateway_deployment",
    "gateway_protocol",
    "gateway_host",
    "gateway_port",
    "sing_box_path",
    // The download route to GitHub is this host's network path, not the
    // primary's.
    "update_mirrors",
];

const REPLICA_READONLY: &str = "replica_readonly";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SiteRole {
    #[default]
    Primary,
    Replica,
}

impl SiteRole {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "primary" => Some(Self::Primary),
            "replica" => Some(Self::Replica),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Replica => "replica",
        }
    }
}

/// Why a replica could not refresh from its primary. Stored and returned as a
/// code the console translates; the technical detail only reaches the log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncFailure {
    TokenRejected,
    NotAPrimary,
    Unreachable,
    TimedOut,
    HttpStatus(u16),
    InvalidResponse,
    Apply,
}

impl SyncFailure {
    pub fn code(&self) -> String {
        match self {
            Self::TokenRejected => "token_rejected".into(),
            Self::NotAPrimary => "not_a_primary".into(),
            Self::Unreachable => "unreachable".into(),
            Self::TimedOut => "timed_out".into(),
            Self::HttpStatus(status) => format!("http_status:{status}"),
            Self::InvalidResponse => "invalid_response".into(),
            Self::Apply => "apply_failed".into(),
        }
    }

    fn from_status(status: u16) -> Self {
        match status {
            401 => Self::TokenRejected,
            409 => Self::NotAPrimary,
            other => Self::HttpStatus(other),
        }
    }

    fn from_transport(error: &reqwest::Error) -> Self {
        if error.is_timeout() {
            Self::TimedOut
        } else {
            Self::Unreachable
        }
    }
}

/// This site's link to its primary (a replica only). The pairing token itself
/// is never exposed; it is decrypted only when a request to the primary is
/// built.
#[derive(Clone, Debug, Serialize)]
pub struct ReplicaLink {
    pub primary_url: String,
    pub primary_name: Option<String>,
    pub pairing_id: i64,
    pub last_sync_at: Option<String>,
    pub last_sync_version: i64,
    pub last_sync_error: Option<String>,
    pub sync_count: i64,
    /// Requests this replica handed to its primary so far, and the creation
    /// time of the last one (`None` until the first batch).
    pub backfill_count: i64,
    pub backfill_through: Option<String>,
    /// When the primary last answered this replica (`None` until the first
    /// contact), and the build that primary runs as it announced it.
    pub last_contact_at: Option<String>,
    pub primary_version: Option<String>,
}

/// A pairing token this primary issued. The token is shown once when it is
/// created; only its hash is stored. The replica's own build and applied
/// configuration version are whatever it last reported; an older replica
/// reports neither.
#[derive(Clone, Debug, Serialize)]
pub struct Pairing {
    pub id: i64,
    pub name: String,
    pub created_at: String,
    pub last_seen_at: Option<String>,
    pub last_ip: Option<String>,
    pub replica_version: Option<String>,
    pub sync_version: Option<i64>,
}

/// How long after its last request a replica counts as connected; the sync
/// loop calls every [`SYNC_INTERVAL`], so three missed cycles mean offline.
pub const PRESENCE_WINDOW: chrono::Duration = chrono::Duration::seconds(60);

/// `never` without a timestamp, `online` inside [`PRESENCE_WINDOW`], else
/// `offline`.
pub fn presence(last_seen: Option<&str>, now: DateTime<Utc>) -> &'static str {
    let Some(at) = last_seen.and_then(|value| DateTime::parse_from_rfc3339(value).ok()) else {
        return "never";
    };
    if now - at.with_timezone(&Utc) <= PRESENCE_WINDOW {
        "online"
    } else {
        "offline"
    }
}

/// What stays on this site versus what the paired primary holds, shown before
/// an existing primary is converted into a replica.
#[derive(Clone, Debug, Serialize)]
pub struct Comparison {
    pub local_providers: i64,
    pub primary_providers: i64,
    pub local_routes: i64,
    pub primary_routes: i64,
    pub local_keys: i64,
    pub primary_keys: i64,
}

impl Comparison {
    /// A primary that holds far fewer channels than this site is probably not
    /// the more complete configuration; converting asks for an explicit
    /// confirmation first.
    pub fn primary_has_far_fewer_channels(&self) -> bool {
        self.local_providers >= 3 && self.local_providers >= 2 * self.primary_providers
    }
}

#[derive(Debug, Serialize)]
pub struct PairOutcome {
    pub status: &'static str,
    pub comparison: Comparison,
    pub link: Option<ReplicaLink>,
    pub sync_error: Option<String>,
}

#[derive(Debug)]
pub enum PairError {
    InvalidUrl,
    InvalidToken,
    Primary(SyncFailure),
    Storage(String),
}

#[derive(Serialize, Deserialize)]
pub struct SnapshotTable {
    pub name: String,
    pub columns: Vec<String>,
    pub kinds: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// The whole mirrored configuration at one instant. Secret columns carry the
/// plaintext in place of the nonce column; the ciphertext column is omitted.
#[derive(Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub version: i64,
    pub site_name: String,
    pub generated_at: String,
    pub tables: Vec<SnapshotTable>,
    pub settings: BTreeMap<String, Value>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SyncStats {
    pub tables: usize,
    pub rows: u64,
    pub settings: usize,
}

struct SiteRow {
    site_role: String,
    config_version: i64,
    primary_url: Option<String>,
    primary_name: Option<String>,
    pairing_id: Option<i64>,
    pairing_nonce: Option<String>,
    pairing_ciphertext: Option<String>,
    last_sync_at: Option<String>,
    last_sync_version: i64,
    last_sync_error: Option<String>,
    sync_count: i64,
    backfill_count: i64,
    /// RFC3339 creation time of the last uploaded request; empty until the
    /// first batch.
    backfill_through: String,
    last_contact_at: Option<String>,
    primary_version: Option<String>,
}

const SITE_COLUMNS: &str = "site_role, config_version, primary_url, primary_name, pairing_id, pairing_nonce, pairing_ciphertext, last_sync_at, last_sync_version, last_sync_error, sync_count, backfill_count, backfill_through, last_contact_at, primary_version";

impl Store {
    async fn site_row(&self) -> Result<Option<SiteRow>, String> {
        let row = sqlx::query(&format!(
            "SELECT {SITE_COLUMNS} FROM site_replication WHERE id = 1"
        ))
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|row| SiteRow {
            site_role: row.get("site_role"),
            config_version: row.get("config_version"),
            primary_url: row.get("primary_url"),
            primary_name: row.get("primary_name"),
            pairing_id: row.get("pairing_id"),
            pairing_nonce: row.get("pairing_nonce"),
            pairing_ciphertext: row.get("pairing_ciphertext"),
            last_sync_at: row.get("last_sync_at"),
            last_sync_version: row.get("last_sync_version"),
            last_sync_error: row.get("last_sync_error"),
            sync_count: row.get("sync_count"),
            backfill_count: row.get("backfill_count"),
            backfill_through: row.get("backfill_through"),
            last_contact_at: row.get("last_contact_at"),
            primary_version: row.get("primary_version"),
        }))
    }

    /// This gateway's role; a gateway that never wrote the row is a primary.
    pub async fn site_role(&self) -> SiteRole {
        match self.site_row().await {
            Ok(Some(row)) => SiteRole::parse(&row.site_role).unwrap_or_default(),
            Ok(None) => SiteRole::Primary,
            Err(error) => {
                eprintln!("site role read failed, assuming primary: {error}");
                SiteRole::Primary
            }
        }
    }

    pub async fn config_version(&self) -> Result<i64, String> {
        Ok(self
            .site_row()
            .await?
            .map(|row| row.config_version)
            .unwrap_or(0))
    }

    /// Records the role chosen at initialization. Bootstrap already holds the
    /// write transaction, so this runs inside it.
    pub(crate) async fn set_site_role_in(
        transaction: &mut DatabaseTransaction<'_>,
        role: SiteRole,
    ) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO site_replication (id, site_role, config_version, updated_at) VALUES (1, ?, 0, ?) \
             ON CONFLICT(id) DO UPDATE SET site_role = excluded.site_role, updated_at = excluded.updated_at",
        )
        .bind(role.as_str())
        .bind(&now)
        .execute(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Advances the configuration version a primary announces to its replicas.
    /// Called after every committed configuration write.
    pub async fn bump_config_version(&self) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT INTO site_replication (id, site_role, config_version, updated_at) VALUES (1, 'primary', 1, ?) \
             ON CONFLICT(id) DO UPDATE SET config_version = site_replication.config_version + 1, updated_at = excluded.updated_at",
        )
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Best-effort invalidation after a committed write. A notification failure
    /// must not make callers retry a change that was already persisted.
    pub(crate) async fn notify_replicas(&self) {
        if let Err(error) = self.bump_config_version().await {
            eprintln!("config version bump failed: {error}");
        }
    }

    /// Turns this gateway into a replica of `primary_url` and revokes every
    /// pairing it issued while it was a primary (a replica is never a source).
    pub async fn link_replica(
        &self,
        primary_url: &str,
        primary_name: Option<&str>,
        pairing_id: i64,
        token: &str,
        keys: &KeyStore,
    ) -> Result<(), String> {
        let (nonce, ciphertext) = keys.encrypt(token)?;
        let now = Utc::now().to_rfc3339();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            // The backfill cursor starts at pairing: only requests served as a
            // replica of THIS primary are handed to it.
            "INSERT INTO site_replication (id, site_role, config_version, primary_url, primary_name, pairing_id, pairing_nonce, pairing_ciphertext, \
                    last_sync_at, last_sync_version, last_sync_error, sync_count, backfill_through, backfill_count, updated_at, \
                    last_contact_at, primary_version) \
             VALUES (1, 'replica', 0, ?, ?, ?, ?, ?, NULL, 0, NULL, 0, ?, 0, ?, NULL, NULL) \
             ON CONFLICT(id) DO UPDATE SET site_role = 'replica', primary_url = excluded.primary_url, \
                    primary_name = excluded.primary_name, pairing_id = excluded.pairing_id, \
                    pairing_nonce = excluded.pairing_nonce, pairing_ciphertext = excluded.pairing_ciphertext, \
                    last_sync_at = NULL, last_sync_version = 0, last_sync_error = NULL, sync_count = 0, \
                    backfill_through = excluded.backfill_through, backfill_count = 0, \
                    last_contact_at = NULL, primary_version = NULL, updated_at = excluded.updated_at",
        )
        .bind(primary_url)
        .bind(primary_name)
        .bind(pairing_id)
        .bind(&nonce)
        .bind(&ciphertext)
        .bind(&now)
        .bind(&now)
        .execute(&mut transaction)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query("DELETE FROM replica_pairings")
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())
    }

    /// Stops mirroring and makes this gateway a primary again, keeping the
    /// configuration it last synced.
    pub async fn promote_to_primary(&self) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE site_replication SET site_role = 'primary', primary_url = NULL, primary_name = NULL, \
                    pairing_id = NULL, pairing_nonce = NULL, pairing_ciphertext = NULL, \
                    last_sync_at = NULL, last_sync_version = 0, last_sync_error = NULL, sync_count = 0, \
                    backfill_through = '', backfill_count = 0, \
                    last_contact_at = NULL, primary_version = NULL, updated_at = ? WHERE id = 1",
        )
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The replica's link plus the decrypted pairing token, or `None` on a
    /// primary.
    pub async fn replica_link(
        &self,
        keys: &KeyStore,
    ) -> Result<Option<(ReplicaLink, String)>, String> {
        let Some(row) = self.site_row().await? else {
            return Ok(None);
        };
        if SiteRole::parse(&row.site_role) != Some(SiteRole::Replica) {
            return Ok(None);
        }
        let (Some(url), Some(pairing_id), Some(nonce), Some(ciphertext)) = (
            row.primary_url,
            row.pairing_id,
            row.pairing_nonce,
            row.pairing_ciphertext,
        ) else {
            return Ok(None);
        };
        let token = keys.decrypt(&nonce, &ciphertext)?.to_string();
        Ok(Some((
            ReplicaLink {
                primary_url: url,
                primary_name: row.primary_name,
                pairing_id,
                last_sync_at: row.last_sync_at,
                last_sync_version: row.last_sync_version,
                last_sync_error: row.last_sync_error,
                sync_count: row.sync_count,
                backfill_count: row.backfill_count,
                backfill_through: (!row.backfill_through.is_empty())
                    .then_some(row.backfill_through.clone()),
                last_contact_at: row.last_contact_at,
                primary_version: row.primary_version,
            },
            token,
        )))
    }

    pub async fn record_replica_sync_success(&self, version: i64) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE site_replication SET last_sync_at = ?, last_sync_version = ?, last_sync_error = NULL, \
                    sync_count = sync_count + 1, updated_at = ? WHERE id = 1",
        )
        .bind(&now)
        .bind(version)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The primary answered this replica's manifest read: the link is alive
    /// and a sync problem recorded earlier is over. `primary_version` is the
    /// build the primary announced.
    pub async fn record_replica_contact(
        &self,
        primary_version: Option<&str>,
    ) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE site_replication SET last_contact_at = ?, primary_version = ?, last_sync_error = NULL, \
                    updated_at = ? WHERE id = 1",
        )
        .bind(&now)
        .bind(primary_version)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn record_replica_sync_failure(&self, code: &str) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE site_replication SET last_sync_error = ?, updated_at = ? WHERE id = 1")
            .bind(code)
            .bind(&now)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The name under which a primary labels the requests a pairing uploaded.
    pub async fn pairing_name(&self, id: i64) -> Result<Option<String>, String> {
        sqlx::query_scalar("SELECT name FROM replica_pairings WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())
    }

    /// The next finished requests a replica has not uploaded yet (created
    /// after `through`), with their attempts and the newest `created_at`.
    /// A request still running that began no later than that newest one is
    /// remembered (`backfill_hold`) in the same transaction: the cursor moves
    /// past it and [`Self::backfill_held_batch`] uploads it once it ends, so
    /// one long request never holds back the requests behind it.
    pub async fn backfill_batch(
        &self,
        through: &str,
        limit: i64,
    ) -> Result<Option<(BackfillBatch, String)>, String> {
        let rows = sqlx::query(&format!(
            "SELECT {BACKFILL_COLUMNS} FROM requests \
             WHERE status NOT IN ('pending', 'routing') AND created_at > ? \
             ORDER BY created_at, id LIMIT {limit}"
        ))
        .bind(through)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            return Ok(None);
        }
        let requests: Vec<BackfillRequest> = rows.iter().map(backfill_request).collect();
        let attempts = self.backfill_attempts(&requests).await?;
        let (requests, attempts) = fit_backfill_batch(requests, attempts);
        let newest = requests
            .last()
            .map(|row| row.created_at.clone())
            .expect("fitted batch keeps the first request");
        // Every row the cursor passes that is not in this batch is
        // remembered, whatever its status by now: one still running, one
        // that ended between the read and this write, or one the batch
        // limit cut off. Judging by status here would lose the second.
        let placeholders = vec!["?"; requests.len()].join(", ");
        let hold_sql = format!(
            "UPDATE requests SET backfill_hold = 1 \
             WHERE backfill_hold = 0 AND created_at <= ? AND id NOT IN ({placeholders})"
        );
        let mut hold = sqlx::query(&hold_sql).bind(&newest);
        for request in &requests {
            hold = hold.bind(&request.id);
        }
        hold.execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(Some((BackfillBatch { requests, attempts }, newest)))
    }

    /// Remembered requests ([`Self::backfill_batch`]) that have ended since,
    /// oldest first.
    pub async fn backfill_held_batch(&self, limit: i64) -> Result<Option<BackfillBatch>, String> {
        let rows = sqlx::query(&format!(
            "SELECT {BACKFILL_COLUMNS} FROM requests \
             WHERE backfill_hold = 1 AND status NOT IN ('pending', 'routing') \
             ORDER BY created_at, id LIMIT {limit}"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if rows.is_empty() {
            return Ok(None);
        }
        let requests: Vec<BackfillRequest> = rows.iter().map(backfill_request).collect();
        let attempts = self.backfill_attempts(&requests).await?;
        // The rows left out stay remembered and go with a later batch.
        let (requests, attempts) = fit_backfill_batch(requests, attempts);
        Ok(Some(BackfillBatch { requests, attempts }))
    }

    /// Forgets the remembered requests the primary took and counts them.
    pub async fn release_backfill_holds(
        &self,
        ids: &[String],
        accepted: i64,
    ) -> Result<(), String> {
        let placeholders = vec!["?"; ids.len()].join(", ");
        let sql = format!(
            "UPDATE requests SET backfill_hold = 0 WHERE backfill_hold = 1 AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(&sql);
        for id in ids {
            query = query.bind(id);
        }
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        query
            .execute(&mut transaction)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE site_replication SET backfill_count = backfill_count + ?, updated_at = ? \
             WHERE id = 1",
        )
        .bind(accepted)
        .bind(Utc::now().to_rfc3339())
        .execute(&mut transaction)
        .await
        .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The attempts of `requests`, in attempt order.
    async fn backfill_attempts(
        &self,
        requests: &[BackfillRequest],
    ) -> Result<Vec<BackfillAttempt>, String> {
        let placeholders = vec!["?"; requests.len()].join(", ");
        let attempt_sql = format!(
            "SELECT request_id, provider_id, provider_key_id, model, protocol, status, error, input_tokens, \
             output_tokens, latency_ms, bytes_to_upstream, bytes_from_upstream, created_at FROM attempts WHERE request_id IN ({placeholders}) \
             ORDER BY id"
        );
        let mut attempt_query = sqlx::query(&attempt_sql);
        for request in requests {
            attempt_query = attempt_query.bind(&request.id);
        }
        Ok(attempt_query
            .fetch_all(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .iter()
            .map(|row| BackfillAttempt {
                request_id: row.get("request_id"),
                provider_id: row.get("provider_id"),
                provider_key_id: row.get("provider_key_id"),
                model: row.get("model"),
                protocol: row.get("protocol"),
                status: row.get("status"),
                error: row.get("error"),
                input_tokens: row.get("input_tokens"),
                output_tokens: row.get("output_tokens"),
                latency_ms: row.get("latency_ms"),
                bytes_to_upstream: row.get("bytes_to_upstream"),
                bytes_from_upstream: row.get("bytes_from_upstream"),
                created_at: row.get("created_at"),
            })
            .collect())
    }

    /// Moves the backfill cursor and counts the requests the primary took.
    pub async fn advance_backfill(&self, through: &str, accepted: i64) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE site_replication SET backfill_through = ?, backfill_count = backfill_count + ?, \
                    updated_at = ? WHERE id = 1",
        )
        .bind(through)
        .bind(accepted)
        .bind(&now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Stores a replica's requests on the primary, in one transaction. Rows
    /// the primary already has (a retried batch, or a history restored from
    /// its own backup) are skipped together with their attempts and quota,
    /// so a repeated upload changes nothing. Returns `(stored, known)`.
    pub async fn accept_backfill(
        &self,
        batch: &BackfillBatch,
        origin_site: &str,
    ) -> Result<(u64, u64), String> {
        let kind = self.pool.kind();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|error| format!("cannot start the backfill: {error}"))?;
        let result = async {
            let known_sql = format!(
                "SELECT id FROM requests WHERE id IN ({})",
                vec!["?"; batch.requests.len()].join(", ")
            );
            let mut known_query = sqlx::query(&known_sql);
            for request in &batch.requests {
                known_query = known_query.bind(&request.id);
            }
            let known: std::collections::HashSet<String> = known_query
                .fetch_all(&mut transaction)
                .await
                .map_err(|error| format!("cannot read the known requests: {error}"))?
                .into_iter()
                .map(|row| row.get::<String, _>("id"))
                .collect();
            // Keys and channels are mirrored with their ids; one deleted on
            // the primary meanwhile leaves the row detached, like a local
            // request whose key or channel was removed later.
            let keys = existing_ids(&mut transaction, "client_keys", batch.requests.iter().filter_map(|request| request.client_key_id)).await?;
            let providers = existing_ids(&mut transaction, "providers", batch.attempts.iter().filter_map(|attempt| attempt.provider_id)).await?;
            let mut stored = Vec::with_capacity(batch.requests.len());
            let mut hours = std::collections::BTreeSet::new();
            // A failure that never reached an upstream attempt was refused
            // before the replica reserved quota for it.
            let attempted: std::collections::HashSet<&str> = batch
                .attempts
                .iter()
                .map(|attempt| attempt.request_id.as_str())
                .collect();
            for request in &batch.requests {
                if known.contains(&request.id) {
                    continue;
                }
                let client_key_id = request.client_key_id.filter(|id| keys.contains(id));
                sqlx::query(
                    "INSERT INTO requests (id, client_key_id, protocol, model, route, status, input_tokens, \
                     output_tokens, cost_micros, latency_ms, first_byte_ms, created_at, client_ip, \
                     cached_tokens, cache_write_tokens, reasoning_tokens, user_agent, priced, privacy, \
                     reasoning_effort, bytes_from_client, bytes_to_client, origin_site) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&request.id)
                .bind(client_key_id)
                .bind(&request.protocol)
                .bind(&request.model)
                .bind(&request.route)
                .bind(&request.status)
                .bind(request.input_tokens)
                .bind(request.output_tokens)
                .bind(request.cost_micros)
                .bind(request.latency_ms)
                .bind(request.first_byte_ms)
                .bind(&request.created_at)
                .bind(&request.client_ip)
                .bind(request.cached_tokens)
                .bind(request.cache_write_tokens)
                .bind(request.reasoning_tokens)
                .bind(&request.user_agent)
                .bind(request.priced)
                .bind(&request.privacy)
                .bind(&request.reasoning_effort)
                .bind(request.bytes_from_client)
                .bind(request.bytes_to_client)
                .bind(origin_site)
                .execute(&mut transaction)
                .await
                .map_err(|error| format!("cannot store request {}: {error}", request.id))?;
                let created = DateTime::parse_from_rfc3339(&request.created_at)
                    .map_err(|_| format!("request {} has an unreadable created_at", request.id))?
                    .with_timezone(&Utc);
                hours.insert(crate::rollup::hour_key(created));
                // The quota the replica charged for this request moves to
                // the primary's counters the way the replica recorded it
                // (`quota.rs` reserve/settle): tokens per minute, amount per
                // day and the per-model bucket.
                if let Some(key_id) = client_key_id
                    && QUOTA_STATUSES.contains(&request.status.as_str())
                    && (request.status != "failed" || attempted.contains(request.id.as_str()))
                {
                    merge_backfill_quota(&mut transaction, request, key_id, &created).await?;
                }
                stored.push(request.id.as_str());
            }
            let stored_set: std::collections::HashSet<&str> = stored.iter().copied().collect();
            for attempt in &batch.attempts {
                if !stored_set.contains(attempt.request_id.as_str()) {
                    continue;
                }
                sqlx::query(
                    "INSERT INTO attempts (request_id, provider_id, provider_key_id, model, protocol, status, error, \
                     input_tokens, output_tokens, latency_ms, bytes_to_upstream, bytes_from_upstream, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(&attempt.request_id)
                .bind(attempt.provider_id.filter(|id| providers.contains(id)))
                .bind(attempt.provider_key_id)
                .bind(&attempt.model)
                .bind(&attempt.protocol)
                .bind(&attempt.status)
                .bind(&attempt.error)
                .bind(attempt.input_tokens)
                .bind(attempt.output_tokens)
                .bind(attempt.latency_ms)
                .bind(attempt.bytes_to_upstream)
                .bind(attempt.bytes_from_upstream)
                .bind(&attempt.created_at)
                .execute(&mut transaction)
                .await
                .map_err(|error| {
                    format!("cannot store an attempt of {}: {error}", attempt.request_id)
                })?;
            }
            // Rows that arrived after their hour was rolled must be
            // re-aggregated before a rollup-backed read answers with them.
            crate::rollup::remember_dirty_hours(&mut transaction, kind, hours.iter().cloned()).await?;
            crate::traffic_rollup::remember_dirty(&mut transaction, kind, hours).await?;
            Ok((stored.len() as u64, known.len() as u64))
        }
        .await;
        match result {
            Ok(counts) => {
                transaction
                    .commit()
                    .await
                    .map_err(|error| format!("cannot commit the backfill: {error}"))?;
                Ok(counts)
            }
            Err(message) => {
                let _ = transaction.rollback().await;
                Err(message)
            }
        }
    }

    /// Row counts of the mirrored tables, for the manifest a primary
    /// announces and the drift check a replica runs.
    pub async fn synced_counts(&self) -> Result<BTreeMap<&'static str, i64>, String> {
        let mut counts = BTreeMap::new();
        for spec in SYNCED_TABLES {
            let count: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM {}", spec.name))
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            counts.insert(spec.name, count);
        }
        Ok(counts)
    }

    /// The three counts the pairing comparison shows.
    pub async fn comparison_counts(&self) -> Result<(i64, i64, i64), String> {
        let count = |table: &'static str| async move {
            sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())
        };
        Ok((
            count("providers").await?,
            count("routes").await?,
            count("client_keys").await?,
        ))
    }

    pub async fn pairings(&self) -> Result<Vec<Pairing>, String> {
        let rows = sqlx::query(
            "SELECT id, name, created_at, last_seen_at, last_ip, replica_version, sync_version \
             FROM replica_pairings ORDER BY id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        rows.into_iter()
            .map(|row| {
                Ok(Pairing {
                    id: row.get("id"),
                    name: row.get("name"),
                    created_at: row.get("created_at"),
                    last_seen_at: row.get("last_seen_at"),
                    last_ip: row.get("last_ip"),
                    replica_version: row.get("replica_version"),
                    sync_version: row.get("sync_version"),
                })
            })
            .collect()
    }

    pub async fn create_pairing(&self, name: &str, token_hash: &str) -> Result<i64, String> {
        let created_at = Utc::now().to_rfc3339();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let id = crate::database::insert_id(
            &mut transaction,
            self.pool.kind(),
            sqlx::query(
                "INSERT INTO replica_pairings (name, token_hash, created_at) VALUES (?, ?, ?)",
            )
            .bind(name)
            .bind(token_hash)
            .bind(&created_at),
        )
        .await
        .map_err(|e| e.to_string())?;
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// Removes one pairing; `false` when no such id exists.
    pub async fn delete_pairing(&self, id: i64) -> Result<bool, String> {
        let result = sqlx::query("DELETE FROM replica_pairings WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() > 0)
    }

    pub async fn pairing_id_for_token_hash(&self, token_hash: &str) -> Result<Option<i64>, String> {
        sqlx::query_scalar("SELECT id FROM replica_pairings WHERE token_hash = ?")
            .bind(token_hash)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())
    }

    pub async fn touch_pairing(
        &self,
        id: i64,
        ip: &str,
        replica_version: Option<&str>,
        sync_version: Option<i64>,
    ) -> Result<(), String> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "UPDATE replica_pairings SET last_seen_at = ?, last_ip = ?, replica_version = ?, sync_version = ? \
             WHERE id = ?",
        )
            .bind(&now)
            .bind(ip)
            .bind(replica_version)
            .bind(sync_version)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Builds the configuration snapshot a primary hands to its replicas.
    pub async fn config_snapshot(&self, keys: &KeyStore) -> Result<ConfigSnapshot, String> {
        // One consistent read snapshot on a session that holds no write lock:
        // every table below is read as of one instant, and a configuration
        // write committed while the export runs does not half-appear.
        let mut connection = self
            .pool
            .read_connection()
            .await
            .map_err(|error| error.to_string())?;
        let mut transaction = connection
            .begin_read()
            .await
            .map_err(|error| error.to_string())?;
        let mut tables = Vec::with_capacity(SYNCED_TABLES.len());
        for spec in SYNCED_TABLES {
            tables.push(read_table(&mut transaction, spec.name, keys).await?);
        }
        let settings = {
            let rows = sqlx::query("SELECT key, value FROM workspace_settings")
                .fetch_all(&mut transaction)
                .await
                .map_err(|e| e.to_string())?;
            let mut settings = BTreeMap::new();
            for row in rows {
                let key: String = row.get("key");
                if LOCAL_SETTINGS.contains(&key.as_str()) {
                    continue;
                }
                let value: String = row.get("value");
                settings.insert(
                    key,
                    serde_json::from_str(&value).unwrap_or(Value::String(value)),
                );
            }
            settings
        };
        let stored_name: Option<String> =
            sqlx::query_scalar("SELECT value FROM workspace_settings WHERE key = 'workspace_name'")
                .fetch_optional(&mut transaction)
                .await
                .map_err(|e| e.to_string())?;
        let site_name = stored_name
            .and_then(|value| serde_json::from_str::<String>(&value).ok())
            .unwrap_or_default();
        // Read with the rows: a version read after the commit could already
        // name a change this snapshot does not carry.
        let version: i64 =
            sqlx::query_scalar("SELECT config_version FROM site_replication WHERE id = 1")
                .fetch_optional(&mut transaction)
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or(0);
        transaction.commit().await.map_err(|e| e.to_string())?;
        Ok(ConfigSnapshot {
            version,
            site_name,
            generated_at: Utc::now().to_rfc3339(),
            tables,
            settings,
        })
    }

    /// Converges every mirrored table and the mirrored workspace settings on the
    /// snapshot inside one transaction: rows the primary added or changed are
    /// upserted by key, rows it deleted are removed, and a failed apply leaves
    /// the previous configuration untouched.
    pub async fn apply_config_snapshot(
        &self,
        snapshot: &ConfigSnapshot,
        keys: &KeyStore,
    ) -> Result<SyncStats, String> {
        let kind = self.pool.kind();
        let mut transaction = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| format!("cannot start the replica sync: {e}"))?;
        let mut stats = SyncStats::default();
        let result = async {
            // Children before parents, so removing a row never leaves its own
            // mirrored children dangling.
            for spec in SYNCED_TABLES.iter().rev() {
                let source = snapshot.tables.iter().find(|entry| entry.name == spec.name);
                let removed = remove_vanished_rows(&mut transaction, spec, source).await?;
                stats.rows += removed;
                if removed > 0 {
                    stats.tables += 1;
                }
            }
            for spec in SYNCED_TABLES {
                let Some(source) = snapshot.tables.iter().find(|entry| entry.name == spec.name)
                else {
                    continue;
                };
                if source.rows.is_empty() {
                    continue;
                }
                stats.rows +=
                    upsert_snapshot_table(&mut transaction, &self.pool, spec, source, keys).await?;
                stats.tables += 1;
            }
            for (key, value) in &snapshot.settings {
                sqlx::query(
                    "INSERT INTO workspace_settings (key, value) VALUES (?, ?) \
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )
                .bind(key)
                .bind(value.to_string())
                .execute(&mut transaction)
                .await
                .map_err(|error| format!("cannot store setting \"{key}\": {error}"))?;
                stats.settings += 1;
            }
            if kind == DatabaseKind::Postgres {
                crate::database_migration::reset_identity_sequences(&mut transaction).await?;
            }
            Ok(stats)
        }
        .await;
        match result {
            Ok(stats) => {
                transaction
                    .commit()
                    .await
                    .map_err(|error| format!("cannot commit the replica sync: {error}"))?;
                Ok(stats)
            }
            Err(message) => {
                let _ = transaction.rollback().await;
                Err(message)
            }
        }
    }
}

/// A key value as read from the replica's own table and bound back into it.
#[derive(Clone)]
enum KeyValue {
    Int(i64),
    Text(String),
}

/// The key of one snapshot row, in the table's key-column order.
fn snapshot_key(
    spec: &TableSpec,
    source: &SnapshotTable,
    row: &[Value],
) -> Result<Vec<String>, String> {
    spec.key
        .iter()
        .map(|column| {
            let index = source
                .columns
                .iter()
                .position(|name| name == column)
                .ok_or_else(|| {
                    format!("snapshot table \"{}\" lacks key column {column}", spec.name)
                })?;
            Ok(key_text(&row[index]))
        })
        .collect()
}

/// A comparable form of a key cell: integers and their text are distinct.
fn key_text(value: &Value) -> String {
    match value {
        Value::Null => "\u{0}".into(),
        Value::Number(number) => format!("n{number}"),
        Value::String(text) => format!("s{text}"),
        other => format!("o{other}"),
    }
}

fn bind_key<'q>(
    query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>>,
    key: KeyValue,
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>> {
    match key {
        KeyValue::Int(value) => query.bind(value),
        KeyValue::Text(value) => query.bind(value),
    }
}

/// Removes the rows of one table whose key the snapshot no longer carries.
/// Local rows referencing a deleted channel or client key are detached
/// first, exactly as the console does when it deletes one itself.
async fn remove_vanished_rows(
    transaction: &mut DatabaseTransaction<'_>,
    spec: &TableSpec,
    source: Option<&SnapshotTable>,
) -> Result<u64, String> {
    // A primary that predates the table says nothing about it: leave it.
    let Some(source) = source else {
        return Ok(0);
    };
    let present: std::collections::HashSet<Vec<String>> = source
        .rows
        .iter()
        .map(|row| snapshot_key(spec, source, row))
        .collect::<Result<_, _>>()?;
    let select = format!("SELECT {} FROM {}", spec.key.join(", "), spec.name);
    let rows = sqlx::query(&select)
        .fetch_all(&mut *transaction)
        .await
        .map_err(|error| format!("cannot read keys of \"{}\": {error}", spec.name))?;
    let mut removed = 0u64;
    for row in rows {
        let mut keys = Vec::with_capacity(spec.key.len());
        for (index, _) in spec.key.iter().enumerate() {
            let kind = row.columns()[index].type_info().kind();
            keys.push(match kind {
                AnyTypeInfoKind::SmallInt | AnyTypeInfoKind::Integer | AnyTypeInfoKind::BigInt => {
                    KeyValue::Int(
                        row.try_get::<Option<i64>, _>(index)
                            .map_err(|error| {
                                format!("cannot read a key of \"{}\": {error}", spec.name)
                            })?
                            .unwrap_or_default(),
                    )
                }
                _ => KeyValue::Text(
                    row.try_get::<Option<String>, _>(index)
                        .map_err(|error| {
                            format!("cannot read a key of \"{}\": {error}", spec.name)
                        })?
                        .unwrap_or_default(),
                ),
            });
        }
        let identity: Vec<String> = keys
            .iter()
            .map(|key| match key {
                KeyValue::Int(value) => format!("n{value}"),
                KeyValue::Text(value) => format!("s{value}"),
            })
            .collect();
        if present.contains(&identity) {
            continue;
        }
        for (table, sql) in DETACH_BEFORE_DELETE
            .iter()
            .filter(|(table, _)| *table == spec.name)
        {
            let mut query = sqlx::query(sql);
            for key in &keys {
                query = bind_key(query, key.clone());
            }
            query
                .execute(&mut *transaction)
                .await
                .map_err(|error| format!("cannot detach rows of \"{table}\": {error}"))?;
        }
        let delete_sql = format!(
            "DELETE FROM {} WHERE {}",
            spec.name,
            spec.key
                .iter()
                .map(|column| format!("{column} = ?"))
                .collect::<Vec<_>>()
                .join(" AND ")
        );
        let mut query = sqlx::query(&delete_sql);
        for key in &keys {
            query = bind_key(query, key.clone());
        }
        query
            .execute(&mut *transaction)
            .await
            .map_err(|error| format!("cannot remove a row of \"{}\": {error}", spec.name))?;
        removed += 1;
    }
    Ok(removed)
}

fn kind_name(kind: AnyTypeInfoKind) -> &'static str {
    match kind {
        AnyTypeInfoKind::Bool => "bool",
        AnyTypeInfoKind::SmallInt | AnyTypeInfoKind::Integer | AnyTypeInfoKind::BigInt => "int",
        AnyTypeInfoKind::Real | AnyTypeInfoKind::Double => "real",
        AnyTypeInfoKind::Blob => "blob",
        AnyTypeInfoKind::Text | AnyTypeInfoKind::Null => "text",
    }
}

/// Reads one table: plain columns by their engine kind, and each secret
/// column pair decrypted into the plaintext at the nonce column's position.
async fn read_table(
    transaction: &mut DatabaseTransaction<'_>,
    table: &str,
    keys: &KeyStore,
) -> Result<SnapshotTable, String> {
    let rows = sqlx::query(&format!("SELECT * FROM {table}"))
        .fetch_all(&mut *transaction)
        .await
        .map_err(|error| format!("cannot read table \"{table}\": {error}"))?;
    let mut output = SnapshotTable {
        name: table.to_string(),
        columns: Vec::new(),
        kinds: Vec::new(),
        rows: Vec::with_capacity(rows.len()),
    };
    let Some(first) = rows.first() else {
        return Ok(output);
    };
    // Per source column: keep it as is, or treat it as a secret's nonce and
    // write the plaintext there (the ciphertext column is then dropped).
    #[derive(Clone)]
    enum Plan {
        Plain,
        Secret(usize),
        Skip,
    }
    let mut plans = vec![Plan::Plain; first.columns().len()];
    for (secret_table, nonce, ciphertext) in SECRET_COLUMNS {
        if *secret_table != table {
            continue;
        }
        let position = |name: &str| {
            first
                .columns()
                .iter()
                .position(|column| column.name() == name)
        };
        if let (Some(nonce_at), Some(ciphertext_at)) = (position(nonce), position(ciphertext)) {
            plans[nonce_at] = Plan::Secret(ciphertext_at);
            plans[ciphertext_at] = Plan::Skip;
        }
    }
    let kinds: Vec<AnyTypeInfoKind> = first
        .columns()
        .iter()
        .map(|column| column.type_info().kind())
        .collect();
    for (index, plan) in plans.iter().enumerate() {
        if matches!(plan, Plan::Skip) {
            continue;
        }
        output
            .columns
            .push(first.columns()[index].name().to_string());
        output.kinds.push(kind_name(kinds[index]).to_string());
    }
    for row in &rows {
        let mut values = Vec::with_capacity(output.columns.len());
        for (index, plan) in plans.iter().enumerate() {
            match plan {
                Plan::Skip => {}
                Plan::Secret(ciphertext_at) => {
                    let nonce: Option<String> = row.try_get(index).map_err(|error| {
                        format!(
                            "cannot read {table}.{}: {error}",
                            row.columns()[index].name()
                        )
                    })?;
                    let ciphertext: Option<String> =
                        row.try_get(*ciphertext_at).map_err(|error| {
                            format!(
                                "cannot read {table}.{}: {error}",
                                row.columns()[*ciphertext_at].name()
                            )
                        })?;
                    match (nonce, ciphertext) {
                        (Some(nonce), Some(ciphertext)) => {
                            let plaintext = keys.decrypt(&nonce, &ciphertext).map_err(|error| {
                                format!("cannot decrypt a secret in table \"{table}\": {error}")
                            })?;
                            values.push(json!(plaintext.as_str()));
                        }
                        _ => values.push(Value::Null),
                    }
                }
                Plan::Plain => values.push(read_cell(row, index, kinds[index], table)?),
            }
        }
        output.rows.push(values);
    }
    Ok(output)
}

fn read_cell(
    row: &sqlx::any::AnyRow,
    index: usize,
    kind: AnyTypeInfoKind,
    table: &str,
) -> Result<Value, String> {
    let name = row.columns()[index].name().to_string();
    let read = |error: sqlx::Error| format!("cannot read {table}.{name}: {error}");
    Ok(match kind {
        AnyTypeInfoKind::Bool => json!(row.try_get::<Option<bool>, _>(index).map_err(read)?),
        AnyTypeInfoKind::SmallInt | AnyTypeInfoKind::Integer | AnyTypeInfoKind::BigInt => {
            json!(row.try_get::<Option<i64>, _>(index).map_err(read)?)
        }
        AnyTypeInfoKind::Real | AnyTypeInfoKind::Double => {
            json!(row.try_get::<Option<f64>, _>(index).map_err(read)?)
        }
        AnyTypeInfoKind::Blob => match row.try_get::<Option<Vec<u8>>, _>(index).map_err(read)? {
            Some(bytes) => json!({ "$blob": BASE64.encode(bytes) }),
            None => Value::Null,
        },
        AnyTypeInfoKind::Text | AnyTypeInfoKind::Null => {
            json!(row.try_get::<Option<String>, _>(index).map_err(read)?)
        }
    })
}

/// A column of the snapshot's row as the replica binds it.
enum Cell {
    Null(&'static str),
    Int(i64),
    Bool(bool),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

fn cell(value: &Value, kind: &str) -> Result<Cell, String> {
    Ok(match value {
        Value::Null => Cell::Null(match kind {
            "int" => "int",
            "bool" => "bool",
            "real" => "real",
            "blob" => "blob",
            _ => "text",
        }),
        Value::Bool(flag) => Cell::Bool(*flag),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Cell::Int(integer)
            } else if let Some(real) = number.as_f64() {
                Cell::Real(real)
            } else {
                return Err("snapshot holds a number this gateway cannot store".into());
            }
        }
        Value::String(text) => Cell::Text(text.clone()),
        Value::Object(object) if object.len() == 1 && object.contains_key("$blob") => Cell::Blob(
            BASE64
                .decode(
                    object
                        .get("$blob")
                        .and_then(Value::as_str)
                        .ok_or("snapshot holds an unreadable binary value")?,
                )
                .map_err(|_| "snapshot holds an unreadable binary value".to_string())?,
        ),
        _ => return Err("snapshot holds an unreadable value".into()),
    })
}

fn bind_cell<'q>(
    query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>>,
    cell: Cell,
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments<'q>> {
    match cell {
        Cell::Int(value) => query.bind(value),
        Cell::Bool(value) => query.bind(value),
        Cell::Real(value) => query.bind(value),
        Cell::Text(value) => query.bind(value),
        Cell::Blob(value) => query.bind(value),
        Cell::Null("int") => query.bind(Option::<i64>::None),
        Cell::Null("bool") => query.bind(Option::<bool>::None),
        Cell::Null("real") => query.bind(Option::<f64>::None),
        Cell::Null("blob") => query.bind(Option::<Vec<u8>>::None),
        Cell::Null(_) => query.bind(Option::<String>::None),
    }
}

/// Column names of a table on this database, read from the engine itself so
/// a snapshot written by a newer or older gateway still applies: unknown
/// columns are skipped, missing ones take the schema default.
async fn local_columns(pool: &DatabasePool, table: &str) -> Result<Vec<String>, String> {
    use sqlx::Column;
    let described = pool
        .raw()
        .describe(&format!("SELECT * FROM {table} WHERE 1 = 0"))
        .await
        .map_err(|error| format!("cannot read the columns of \"{table}\": {error}"))?;
    Ok(described
        .columns
        .iter()
        .map(|column| column.name().to_string())
        .collect())
}

/// Upserts every row of one snapshot table by key. A secret column is
/// re-encrypted under this gateway's key and lands in both the nonce and the
/// ciphertext column. Returns the number of rows written.
async fn upsert_snapshot_table(
    transaction: &mut DatabaseTransaction<'_>,
    pool: &DatabasePool,
    spec: &TableSpec,
    source: &SnapshotTable,
    keys: &KeyStore,
) -> Result<u64, String> {
    let table = spec.name;
    let local = local_columns(pool, table).await?;
    // (snapshot column index, column kind, secret's ciphertext column)
    let mut selected: Vec<(usize, &str, Option<String>)> = Vec::new();
    for ((index, column), kind) in source.columns.iter().enumerate().zip(&source.kinds) {
        if !local.iter().any(|name| name == column) {
            continue;
        }
        let ciphertext = SECRET_COLUMNS
            .iter()
            .filter(|(secret_table, _, _)| *secret_table == table)
            .find(|(_, nonce, _)| nonce == column)
            .map(|(_, _, ciphertext)| ciphertext.to_string())
            .filter(|ciphertext| local.contains(ciphertext));
        selected.push((index, kind, ciphertext));
    }
    if selected.is_empty() {
        return Ok(0);
    }
    let mut names = Vec::with_capacity(selected.len());
    let mut placeholders = Vec::with_capacity(selected.len());
    let mut updates = Vec::with_capacity(selected.len());
    for (index, _, ciphertext) in &selected {
        let name = source.columns[*index].as_str();
        names.push(name);
        placeholders.push("?");
        updates.push(format!("{name} = excluded.{name}"));
        if let Some(ciphertext) = ciphertext {
            names.push(ciphertext.as_str());
            placeholders.push("?");
            updates.push(format!("{ciphertext} = excluded.{ciphertext}"));
        }
    }
    let sql = format!(
        "INSERT INTO {table} ({}) VALUES ({}) ON CONFLICT({}) DO UPDATE SET {}",
        names.join(", "),
        placeholders.join(", "),
        spec.key.join(", "),
        updates.join(", ")
    );
    let mut written = 0u64;
    for row in &source.rows {
        let mut query = sqlx::query(&sql);
        for (index, kind, ciphertext) in &selected {
            let value = row
                .get(*index)
                .ok_or_else(|| format!("snapshot row of \"{table}\" is too short"))?;
            if ciphertext.is_some() {
                // The plaintext travels at the nonce column's position; the
                // local key seals it into the nonce/ciphertext pair.
                match value {
                    Value::Null => {
                        query = bind_cell(query, Cell::Null("text"));
                        query = bind_cell(query, Cell::Null("text"));
                    }
                    Value::String(plaintext) => {
                        let (nonce, sealed) = keys.encrypt(plaintext).map_err(|error| {
                            format!("cannot encrypt a secret for \"{table}\": {error}")
                        })?;
                        query = bind_cell(query, Cell::Text(nonce));
                        query = bind_cell(query, Cell::Text(sealed));
                    }
                    _ => {
                        return Err(format!(
                            "snapshot holds an unreadable secret in \"{table}\""
                        ));
                    }
                }
                continue;
            }
            query = bind_cell(query, cell(value, kind)?);
        }
        query.execute(&mut *transaction).await.map_err(|error| {
            format!("cannot write row {} into \"{table}\": {error}", written + 1)
        })?;
        written += 1;
    }
    Ok(written)
}

/// Whether a management write path stays available on a replica. Everything
/// else is owned by the primary and answers `replica_readonly`.
pub fn replica_allows(method: &axum::http::Method, path: &str) -> bool {
    if path.starts_with("/auth/") || path == "/passkeys" || path.starts_with("/passkeys/") {
        return true;
    }
    if path == "/users" || path.starts_with("/users/") {
        return true;
    }
    if path == "/site" || path.starts_with("/site/") {
        return true;
    }
    if path.starts_with("/backups")
        || path == "/database"
        || path.starts_with("/database/")
        || path == "/update"
        || path.starts_with("/update/")
    {
        return true;
    }
    if path == "/settings" || path == "/privacy/dry-run" {
        return true;
    }
    if path == "/requests" && *method == axum::http::Method::DELETE {
        return true;
    }
    // Probes change no mirrored configuration: they only call upstreams and
    // record local health, fingerprint or attempt history.
    if path.ends_with("/test") || path.ends_with("/probe") || path.ends_with("/fingerprint") {
        return true;
    }
    path.starts_with("/keys/") && path.ends_with("/copy")
}

/// The error code the management API answers when a write targets
/// configuration a replica only mirrors.
pub const REPLICA_READONLY_CODE: &str = REPLICA_READONLY;

pub fn replica_readonly_response() -> axum::response::Response {
    (
        axum::http::StatusCode::CONFLICT,
        axum::Json(json!({"error": {
            "message": "this gateway is a replica; its configuration is managed by the primary",
            "code": REPLICA_READONLY
        }})),
    )
        .into_response()
}

/// Normalizes and validates a primary address: `http`/`https`, a host, no
/// embedded credentials, no query or fragment.
pub fn normalize_primary_url(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > MAX_URL_LENGTH {
        return Err("primary address must be 1 to 2048 characters".into());
    }
    let mut url =
        url::Url::parse(raw).map_err(|_| "primary address is not a valid URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("primary address must use http or https".into());
    }
    if url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err("primary address must name a host without credentials".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("primary address must not contain a query or fragment".into());
    }
    url.set_path("");
    Ok(url.as_str().trim_end_matches('/').to_string())
}

pub fn validate_pairing_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_PAIRING_NAME {
        return Err("pairing name must be 1 to 64 characters".into());
    }
    Ok(name.to_string())
}

/// The replica's own outbound client: redirects are refused so the pairing
/// token can never follow a redirect to another host.
static PRIMARY_CLIENT: LazyLock<reqwest::Client> =
    LazyLock::new(|| crate::relay::protected_http_client(10).unwrap_or_default());

/// Headers a replica sends on every request to its primary: the build it
/// runs and the configuration version it last applied. The primary stores
/// them beside the pairing, so its console can show each replica's state.
const REPLICA_VERSION_HEADER: &str = "x-sepia-replica-version";
const REPLICA_SYNC_VERSION_HEADER: &str = "x-sepia-replica-sync-version";
const MAX_VERSION_LENGTH: usize = 64;

fn replica_headers(
    request: reqwest::RequestBuilder,
    link: &ReplicaLink,
) -> reqwest::RequestBuilder {
    request
        .header(REPLICA_VERSION_HEADER, crate::self_update::CURRENT_VERSION)
        .header(
            REPLICA_SYNC_VERSION_HEADER,
            link.last_sync_version.to_string(),
        )
}

fn authorized(url: &str, token: &str, link: Option<&ReplicaLink>) -> reqwest::RequestBuilder {
    let request = PRIMARY_CLIENT
        .get(url)
        .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"));
    match link {
        Some(link) => replica_headers(request, link),
        None => request,
    }
}

/// What a replica announced in its request headers, if anything: a build
/// name of at most [`MAX_VERSION_LENGTH`] characters and an applied
/// configuration version. Both come from a paired replica.
fn replica_announcement(headers: &axum::http::HeaderMap) -> (Option<String>, Option<i64>) {
    let version = headers
        .get(REPLICA_VERSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(MAX_VERSION_LENGTH).collect::<String>());
    let sync_version = headers
        .get(REPLICA_SYNC_VERSION_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok());
    (version, sync_version)
}

/// Reads a primary response incrementally and refuses bodies above the
/// endpoint-specific decoded-byte limit.
async fn read_bounded_response_body(
    mut response: reqwest::Response,
    limit: usize,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<Vec<u8>, SyncFailure> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(SyncFailure::InvalidResponse);
    }

    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| SyncFailure::from_transport(&error))?
    {
        traffic.record_system(crate::traffic::Direction::FromUpstream, chunk.len() as u64);
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(SyncFailure::InvalidResponse);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[derive(Deserialize)]
struct Manifest {
    site_role: String,
    version: i64,
    pairing_id: i64,
    #[serde(default)]
    site_name: Option<String>,
    #[serde(default)]
    counts: BTreeMap<String, i64>,
    /// The build the primary runs, so the replica can show it.
    #[serde(default)]
    gateway_version: Option<String>,
}

async fn fetch_manifest(
    primary_url: &str,
    token: &str,
    link: Option<&ReplicaLink>,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<Manifest, SyncFailure> {
    let response = authorized(
        &format!("{primary_url}/api/v1/replica/manifest"),
        token,
        link,
    )
    .timeout(MANIFEST_TIMEOUT)
    .send()
    .await
    .map_err(|error| SyncFailure::from_transport(&error))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(SyncFailure::from_status(status));
    }
    let body = read_bounded_response_body(response, MAX_MANIFEST_BYTES, traffic).await?;
    serde_json::from_slice::<Manifest>(&body).map_err(|_| SyncFailure::InvalidResponse)
}

async fn fetch_snapshot(
    primary_url: &str,
    token: &str,
    link: Option<&ReplicaLink>,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<ConfigSnapshot, SyncFailure> {
    let response = authorized(
        &format!("{primary_url}/api/v1/replica/snapshot"),
        token,
        link,
    )
    .timeout(SNAPSHOT_TIMEOUT)
    .send()
    .await
    .map_err(|error| SyncFailure::from_transport(&error))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(SyncFailure::from_status(status));
    }
    let body = read_bounded_response_body(response, MAX_SNAPSHOT_BYTES, traffic).await?;
    serde_json::from_slice::<ConfigSnapshot>(&body).map_err(|_| SyncFailure::InvalidResponse)
}

/// Reloads what the runtime derived from the configuration the sync replaced.
pub async fn refresh_after_sync(state: &AppState) {
    let changes = state.plugins.change_guard().await;
    let retired = refresh_after_sync_under_guard(state, &changes).await;
    drop(changes);
    match retired {
        Ok(retired) => crate::plugin::SharedRuntime::close_retired_sessions(retired).await,
        Err(error) => eprintln!("replica runtime refresh failed: {error}"),
    }
}

async fn refresh_after_sync_under_guard(
    state: &AppState,
    changes: &tokio::sync::OwnedMutexGuard<()>,
) -> Result<Vec<std::sync::Arc<crate::plugin_session::Hub>>, String> {
    state
        .snapshots
        .refresh(&state.store)
        .await
        .map_err(|error| format!("replica snapshot refresh failed: {error}"))?;
    let retired = state
        .plugins
        .reload_under_guard(&state.store, changes)
        .await
        .map_err(|error| format!("replica plugin reload failed: {error}"))?;
    if let Ok(ids) = state.store.proxy_entry_ids().await {
        state.proxies.prune_clients(&ids);
    }
    // An empty domain list asks every open console to refresh everything.
    state.events.publish(&[]);
    Ok(retired)
}

/// Checks the primary and, when its configuration changed (or `force`),
/// mirrors it. `Ok(None)` means nothing was due. The manual sync's job
/// (`job`) is told each stage as it begins; the periodic loop and the
/// pairing's first sync pass `None`.
pub async fn sync_once(
    state: &AppState,
    force: bool,
    job: Option<&crate::site_sync::SiteSyncJob>,
) -> Result<Option<SyncStats>, SyncFailure> {
    // One cycle at a time: a manual sync started while the periodic loop is
    // mid-cycle waits for it, never runs beside it.
    let _turn = crate::site_sync::sync_turn().await;
    let Some((link, token)) = state
        .store
        .replica_link(&state.keys)
        .await
        .map_err(|_| SyncFailure::Apply)?
    else {
        return Ok(None);
    };
    // Never replace configuration while a restore or database switch drains.
    let Some(_activity) = state.maintenance().try_activity() else {
        return Ok(None);
    };
    // The requests this replica served since its last cycle go to the primary
    // first: a backlog built while the primary was down drains before the
    // configuration check.
    if let Some(job) = job {
        job.set_phase("backfill");
    }
    backfill_requests(state, &link, &token).await?;
    if let Some(job) = job {
        job.set_phase("manifest");
    }
    let manifest = fetch_manifest(&link.primary_url, &token, Some(&link), &state.traffic).await?;
    if manifest.site_role != SiteRole::Primary.as_str() {
        return Err(SyncFailure::NotAPrimary);
    }
    // The primary answered: the link is alive and an earlier sync problem
    // is over, whether or not anything needed mirroring.
    if let Err(error) = state
        .store
        .record_replica_contact(manifest.gateway_version.as_deref())
        .await
    {
        eprintln!("replica contact could not be recorded: {error}");
    }
    let local_counts = state
        .store
        .synced_counts()
        .await
        .map_err(|_| SyncFailure::Apply)?;
    let counts_match = manifest
        .counts
        .iter()
        .all(|(table, count)| local_counts.get(table.as_str()) == Some(count));
    let last_full = link
        .last_sync_at
        .as_deref()
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|at| Utc::now() - at.with_timezone(&Utc) < FULL_SYNC_AFTER)
        .unwrap_or(false);
    if !force && manifest.version == link.last_sync_version && counts_match && last_full {
        return Ok(None);
    }
    if let Some(job) = job {
        job.set_phase("snapshot");
    }
    let snapshot = fetch_snapshot(&link.primary_url, &token, Some(&link), &state.traffic).await?;
    let changes = state.plugins.change_guard().await;
    if let Some(job) = job {
        job.set_phase("apply");
    }
    let applied = match state
        .store
        .apply_config_snapshot(&snapshot, &state.keys)
        .await
    {
        Ok(applied) => applied,
        Err(error) => {
            drop(changes);
            eprintln!("replica sync failed to apply the snapshot: {error}");
            return Err(SyncFailure::Apply);
        }
    };
    if let Some(job) = job {
        job.set_phase("refresh");
    }
    let retired = refresh_after_sync_under_guard(state, &changes).await;
    drop(changes);
    let retired = retired.map_err(|error| {
        eprintln!("replica runtime refresh failed: {error}");
        SyncFailure::Apply
    })?;
    crate::plugin::SharedRuntime::close_retired_sessions(retired).await;
    if let Err(error) = state
        .store
        .record_replica_sync_success(snapshot.version)
        .await
    {
        eprintln!("replica sync could not record its result: {error}");
    }
    // The primary heard the applied version of the PREVIOUS cycle with the
    // manifest read above; one more read tells it the version just applied,
    // so its console does not show this replica behind until the next cycle.
    if let Ok(Some((link, _))) = state.store.replica_link(&state.keys).await
        && let Ok(announced) =
            fetch_manifest(&link.primary_url, &token, Some(&link), &state.traffic).await
        && let Err(error) = state
            .store
            .record_replica_contact(announced.gateway_version.as_deref())
            .await
    {
        eprintln!("replica contact could not be recorded: {error}");
    }
    Ok(Some(applied))
}

/// Records a failed sync so the console shows why the replica is stale.
pub async fn record_failure(state: &AppState, failure: SyncFailure) {
    if let Err(error) = state
        .store
        .record_replica_sync_failure(&failure.code())
        .await
    {
        eprintln!("replica sync could not record its failure: {error}");
    }
}

/// The background loop of a replica.
pub fn spawn_sync_loop(state: AppState) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(SYNC_INTERVAL).await;
            if let Err(failure) = sync_once(&state, false, None).await {
                eprintln!("replica sync: {}", failure.code());
                record_failure(&state, failure).await;
            }
        }
    });
}

/// Requests that consumed a reservation on the replica and therefore carry
/// quota to the primary.
const QUOTA_STATUSES: &[&str] = &["success", "failed", "cancelled"];

/// Request statuses a replica may upload. `quota` and `observability` are
/// what the realtime path recorded for a refused session before it wrote
/// `quota_denied` and `failed`; rows stored that way are still uploaded.
const BACKFILL_STATUSES: &[&str] = &[
    "success",
    "failed",
    "cancelled",
    "no_route",
    "denied",
    "quota_denied",
    "invalid",
    "quota",
    "observability",
];

/// The request columns a backfill batch carries.
const BACKFILL_COLUMNS: &str = "id, client_key_id, protocol, model, route, status, input_tokens, \
     output_tokens, cost_micros, latency_ms, first_byte_ms, created_at, client_ip, user_agent, \
     reasoning_effort, cached_tokens, cache_write_tokens, reasoning_tokens, priced, privacy, \
     bytes_from_client, bytes_to_client";

fn backfill_request(row: &sqlx::any::AnyRow) -> BackfillRequest {
    BackfillRequest {
        id: row.get("id"),
        client_key_id: row.get("client_key_id"),
        protocol: row.get("protocol"),
        model: row.get("model"),
        route: row.get("route"),
        status: row.get("status"),
        input_tokens: row.get("input_tokens"),
        output_tokens: row.get("output_tokens"),
        cost_micros: row.get("cost_micros"),
        latency_ms: row.get("latency_ms"),
        first_byte_ms: row.get("first_byte_ms"),
        created_at: row.get("created_at"),
        client_ip: row.get("client_ip"),
        user_agent: row.get("user_agent"),
        reasoning_effort: row.get("reasoning_effort"),
        cached_tokens: row.get("cached_tokens"),
        cache_write_tokens: row.get("cache_write_tokens"),
        reasoning_tokens: row.get("reasoning_tokens"),
        priced: row.get("priced"),
        privacy: row.get("privacy"),
        bytes_from_client: row.get("bytes_from_client"),
        bytes_to_client: row.get("bytes_to_client"),
    }
}

const BACKFILL_BATCH: i64 = 200;
const BACKFILL_BATCHES_PER_CYCLE: usize = 10;
pub const BACKFILL_MAX_ATTEMPTS: usize = 5000;
/// Narrows a batch to the requests (in order) whose attempts fit one upload.
/// The primary refuses a batch with more attempts than
/// `BACKFILL_MAX_ATTEMPTS`, and a replica that kept re-sending such a batch
/// never advanced (issue #38); with unlimited retries a single request can
/// hold that many attempts by itself, so one oversized request goes alone
/// with only its newest attempts.
fn fit_backfill_batch(
    requests: Vec<BackfillRequest>,
    attempts: Vec<BackfillAttempt>,
) -> (Vec<BackfillRequest>, Vec<BackfillAttempt>) {
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for attempt in &attempts {
        *counts.entry(attempt.request_id.as_str()).or_default() += 1;
    }
    let mut kept = Vec::new();
    let mut total = 0;
    for request in &requests {
        let count = counts.get(request.id.as_str()).copied().unwrap_or(0);
        if !kept.is_empty() && total + count > BACKFILL_MAX_ATTEMPTS {
            break;
        }
        kept.push(request.id.clone());
        total += count;
        if total >= BACKFILL_MAX_ATTEMPTS {
            break;
        }
    }
    let attempts: Vec<BackfillAttempt> = attempts
        .into_iter()
        .filter(|attempt| kept.contains(&attempt.request_id))
        .collect();
    let requests: Vec<BackfillRequest> = requests
        .into_iter()
        .filter(|request| kept.contains(&request.id))
        .collect();
    let mut attempts = attempts;
    if kept.len() == 1 && attempts.len() > BACKFILL_MAX_ATTEMPTS {
        attempts.drain(..attempts.len() - BACKFILL_MAX_ATTEMPTS);
    }
    (requests, attempts)
}

/// One batch of a replica's request history, as the replica sends it.
#[derive(Serialize, Deserialize)]
pub struct BackfillBatch {
    pub requests: Vec<BackfillRequest>,
    pub attempts: Vec<BackfillAttempt>,
}

#[derive(Serialize, Deserialize)]
pub struct BackfillRequest {
    pub id: String,
    pub client_key_id: Option<i64>,
    pub protocol: String,
    pub model: String,
    pub route: Option<String>,
    pub status: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_micros: i64,
    pub latency_ms: i64,
    pub first_byte_ms: Option<i64>,
    pub created_at: String,
    pub client_ip: Option<String>,
    pub user_agent: Option<String>,
    pub reasoning_effort: Option<String>,
    pub cached_tokens: i64,
    pub cache_write_tokens: i64,
    pub reasoning_tokens: i64,
    pub priced: Option<i64>,
    pub privacy: Option<String>,
    #[serde(default)]
    pub bytes_from_client: i64,
    #[serde(default)]
    pub bytes_to_client: i64,
}

#[derive(Serialize, Deserialize)]
pub struct BackfillAttempt {
    pub request_id: String,
    pub provider_id: Option<i64>,
    pub provider_key_id: Option<i64>,
    pub model: String,
    /// The serving leg's wire protocol (issue #537); absent on batches from
    /// replicas that predate the column, and on rows that never had one.
    #[serde(default)]
    pub protocol: Option<String>,
    pub status: String,
    pub error: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub latency_ms: i64,
    #[serde(default)]
    pub bytes_to_upstream: i64,
    #[serde(default)]
    pub bytes_from_upstream: i64,
    pub created_at: String,
}

impl BackfillBatch {
    /// Shape rules the primary enforces before touching its tables.
    fn validate(&self) -> Result<(), &'static str> {
        if self.requests.len() as i64 > BACKFILL_BATCH
            || self.attempts.len() > BACKFILL_MAX_ATTEMPTS
        {
            return Err("batch too large");
        }
        let mut ids = std::collections::HashSet::with_capacity(self.requests.len());
        for request in &self.requests {
            if request.id.is_empty()
                || request.id.len() > 64
                || !ids.insert(request.id.as_str())
                || !BACKFILL_STATUSES.contains(&request.status.as_str())
                || request.protocol.is_empty()
                || DateTime::parse_from_rfc3339(&request.created_at).is_err()
                || request.input_tokens < 0
                || request.output_tokens < 0
                || request.cost_micros < 0
                || request.latency_ms < 0
                || request
                    .priced
                    .is_some_and(|priced| priced != 0 && priced != 1)
            {
                return Err("invalid request in batch");
            }
        }
        for attempt in &self.attempts {
            if !ids.contains(attempt.request_id.as_str())
                || attempt.model.is_empty()
                || attempt.status.is_empty()
                || attempt.input_tokens < 0
                || attempt.output_tokens < 0
            {
                return Err("invalid attempt in batch");
            }
        }
        Ok(())
    }
}

/// The ids among `ids` that exist in `table`, read in chunks of 200.
async fn existing_ids(
    transaction: &mut DatabaseTransaction<'_>,
    table: &'static str,
    ids: impl Iterator<Item = i64>,
) -> Result<std::collections::HashSet<i64>, String> {
    let mut existing = std::collections::HashSet::new();
    let ids: Vec<i64> = ids
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    for chunk in ids.chunks(200) {
        let sql = format!(
            "SELECT id FROM {table} WHERE id IN ({})",
            vec!["?"; chunk.len()].join(", ")
        );
        let mut query = sqlx::query(&sql);
        for id in chunk {
            query = query.bind(*id);
        }
        for row in query
            .fetch_all(&mut *transaction)
            .await
            .map_err(|error| format!("cannot read {table}: {error}"))?
        {
            existing.insert(row.get::<i64, _>("id"));
        }
    }
    Ok(existing)
}

/// Adds one uploaded request's usage to the primary's counters with the
/// statements `quota.rs` uses to reserve and settle it on the gateway that
/// served it: tokens and request count on the minute bucket, cost on the
/// day bucket (only for amount-limited keys) and the per-model bucket.
async fn merge_backfill_quota(
    transaction: &mut DatabaseTransaction<'_>,
    request: &BackfillRequest,
    key_id: i64,
    created: &DateTime<Utc>,
) -> Result<(), String> {
    let tokens = request.input_tokens.saturating_add(request.output_tokens);
    let minute = created.format("%Y%m%d%H%M").to_string();
    let day = created.format("%Y%m%d").to_string();
    for period in [&minute, &day] {
        sqlx::query(
            "INSERT INTO quota_usage (client_key_id, period) VALUES (?, ?) ON CONFLICT DO NOTHING",
        )
        .bind(key_id)
        .bind(period)
        .execute(&mut *transaction)
        .await
        .map_err(|error| format!("cannot open the quota bucket: {error}"))?;
    }
    sqlx::query(
        "UPDATE quota_usage SET requests = requests + 1, tokens = tokens + ? WHERE client_key_id = ? AND period = ?",
    )
    .bind(tokens)
    .bind(key_id)
    .bind(&minute)
    .execute(&mut *transaction)
    .await
    .map_err(|error| format!("cannot merge the token usage: {error}"))?;
    let amount_limited: Option<i64> = sqlx::query_scalar(
        "SELECT max_amount_micros FROM client_keys WHERE id = ? AND max_amount_micros > 0",
    )
    .bind(key_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|error| error.to_string())?;
    if amount_limited.is_some() {
        sqlx::query(
            "UPDATE quota_usage SET amount_micros = amount_micros + ? WHERE client_key_id = ? AND period = ?",
        )
        .bind(request.cost_micros)
        .bind(key_id)
        .bind(&day)
        .execute(&mut *transaction)
        .await
        .map_err(|error| format!("cannot merge the cost usage: {error}"))?;
    }
    if !request.model.is_empty() {
        sqlx::query(
            "INSERT INTO quota_model_usage (client_key_id, model, period, requests, tokens) VALUES (?, ?, ?, 1, ?) \
             ON CONFLICT(client_key_id, model, period) DO UPDATE SET requests = requests + 1, tokens = tokens + excluded.tokens",
        )
        .bind(key_id)
        .bind(&request.model)
        .bind(&minute)
        .bind(tokens)
        .execute(&mut *transaction)
        .await
        .map_err(|error| format!("cannot merge the model usage: {error}"))?;
    }
    Ok(())
}

/// `POST /api/v1/replica/requests`: a replica hands over the requests it
/// served. Already-known requests are skipped, so a retried batch is safe.
pub async fn replica_requests_handler(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    axum::Json(batch): axum::Json<BackfillBatch>,
) -> axum::response::Response {
    let pairing_id = match replica_access(&state, &headers, peer).await {
        Ok(id) => id,
        Err((status, body)) => return (status, axum::Json(body)).into_response(),
    };
    if let Err(reason) = batch.validate() {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(json!({"error": {"message": reason, "code": "invalid_batch"}})),
        )
            .into_response();
    }
    let origin_site = match state.store.pairing_name(pairing_id).await {
        Ok(Some(name)) => name,
        Ok(None) => String::new(),
        Err(error) => return crate::admin::site_internal_error(error),
    };
    match state.store.accept_backfill(&batch, &origin_site).await {
        Ok((stored, known)) => {
            if stored > 0 {
                state.events.publish(crate::events::REQUESTS_CHANGED);
            }
            axum::Json(json!({"stored": stored, "known": known})).into_response()
        }
        Err(error) => {
            eprintln!("replica backfill could not be stored: {error}");
            crate::admin::site_internal_error("the uploaded requests could not be stored")
        }
    }
}

/// Hands one batch to the primary; `stored` is how many requests it took.
async fn send_backfill(
    link: &ReplicaLink,
    token: &str,
    batch: &BackfillBatch,
    traffic: &crate::traffic::TrafficMeter,
) -> Result<u64, SyncFailure> {
    let payload = serde_json::to_vec(batch).map_err(|_| SyncFailure::Apply)?;
    traffic.record_system(crate::traffic::Direction::ToUpstream, payload.len() as u64);
    let response = replica_headers(
        PRIMARY_CLIENT
            .post(format!("{}/api/v1/replica/requests", link.primary_url))
            .header(reqwest::header::AUTHORIZATION, format!("Bearer {token}"))
            .header(reqwest::header::CONTENT_TYPE, "application/json"),
        link,
    )
    .timeout(SNAPSHOT_TIMEOUT)
    .body(payload)
    .send()
    .await
    .map_err(|error| SyncFailure::from_transport(&error))?;
    let status = response.status().as_u16();
    if status != 200 {
        return Err(SyncFailure::from_status(status));
    }
    let body = read_bounded_response_body(response, MAX_BACKFILL_ACK_BYTES, traffic).await?;
    serde_json::from_slice::<Value>(&body)
        .map_err(|_| SyncFailure::InvalidResponse)?
        .get("stored")
        .and_then(Value::as_u64)
        .ok_or(SyncFailure::InvalidResponse)
}

/// Uploads the replica's finished requests to its primary, batch by batch,
/// and moves the cursor past what the primary took. A request still running
/// when the cursor passes it is remembered and uploaded once it ends, so
/// every request is uploaded and a long one holds nothing back.
pub async fn backfill_requests(
    state: &AppState,
    link: &ReplicaLink,
    token: &str,
) -> Result<u64, SyncFailure> {
    let store = &state.store;
    let mut uploaded = 0u64;
    let mut batches_left = BACKFILL_BATCHES_PER_CYCLE;
    // Requests that were still running when the cursor passed them and have
    // ended since go first.
    while batches_left > 0 {
        let batch = match store.backfill_held_batch(BACKFILL_BATCH).await {
            Ok(Some(batch)) => batch,
            Ok(None) => break,
            Err(error) => {
                eprintln!("replica backfill could not read its held requests: {error}");
                return Err(SyncFailure::Apply);
            }
        };
        let full = batch.requests.len() as i64 == BACKFILL_BATCH;
        let stored = send_backfill(link, token, &batch, &state.traffic).await?;
        let ids: Vec<String> = batch
            .requests
            .iter()
            .map(|request| request.id.clone())
            .collect();
        store
            .release_backfill_holds(&ids, stored as i64)
            .await
            .map_err(|error| {
                eprintln!("replica backfill could not record its progress: {error}");
                SyncFailure::Apply
            })?;
        uploaded += stored;
        batches_left -= 1;
        if !full {
            break;
        }
    }
    // Then the requests created after the cursor.
    let mut through = link.backfill_through.clone().unwrap_or_default();
    while batches_left > 0 {
        let (batch, newest) = match store.backfill_batch(&through, BACKFILL_BATCH).await {
            Ok(Some(found)) => found,
            Ok(None) => break,
            Err(error) => {
                eprintln!("replica backfill could not read its requests: {error}");
                return Err(SyncFailure::Apply);
            }
        };
        let stored = send_backfill(link, token, &batch, &state.traffic).await?;
        store
            .advance_backfill(&newest, stored as i64)
            .await
            .map_err(|error| {
                eprintln!("replica backfill could not record its progress: {error}");
                SyncFailure::Apply
            })?;
        through = newest;
        uploaded += stored;
        batches_left -= 1;
        if (batch.requests.len() as i64) < BACKFILL_BATCH {
            break;
        }
    }
    Ok(uploaded)
}

/// The pairing token a replica presents, taken from `Authorization: Bearer`.
fn pairing_token(headers: &axum::http::HeaderMap) -> Option<String> {
    let token = headers
        .get(reqwest::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?
        .trim();
    (!token.is_empty()).then(|| token.to_string())
}

/// The refusal a replica endpoint answers: the HTTP status and the error body.
type ReplicaRefusal = (axum::http::StatusCode, Value);

fn replica_refusal(status: u16, code: &str, message: &str) -> ReplicaRefusal {
    (
        axum::http::StatusCode::from_u16(status).expect("known status"),
        json!({"error": {"message": message, "code": code}}),
    )
}

/// Checks the pairing token a replica presents and returns its pairing id.
async fn replica_access(
    state: &AppState,
    headers: &axum::http::HeaderMap,
    peer: std::net::SocketAddr,
) -> Result<i64, ReplicaRefusal> {
    if state.store.site_role().await != SiteRole::Primary {
        return Err(replica_refusal(
            409,
            "not_a_primary",
            "this gateway is not a primary",
        ));
    }
    let Some(token) = pairing_token(headers) else {
        return Err(replica_refusal(
            401,
            "token_rejected",
            "pairing token required",
        ));
    };
    let hash = crate::crypto::token_hash(&token);
    match state.store.pairing_id_for_token_hash(&hash).await {
        Ok(Some(id)) => {
            let ip = crate::client_ip::client_ip(headers, peer.ip(), state.trusted_proxy);
            let (replica_version, sync_version) = replica_announcement(headers);
            if let Err(error) = state
                .store
                .touch_pairing(
                    id,
                    &ip.to_string(),
                    replica_version.as_deref(),
                    sync_version,
                )
                .await
            {
                eprintln!("pairing last-seen update failed: {error}");
            }
            Ok(id)
        }
        Ok(None) => Err(replica_refusal(
            401,
            "token_rejected",
            "invalid pairing token",
        )),
        Err(error) => Err(replica_refusal(500, "storage", &error)),
    }
}

/// `GET /api/v1/replica/manifest`: the configuration version and row counts a
/// replica compares against its own state before downloading a snapshot.
pub async fn replica_manifest_handler(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
) -> axum::response::Response {
    let pairing_id = match replica_access(&state, &headers, peer).await {
        Ok(id) => id,
        Err((status, body)) => return (status, axum::Json(body)).into_response(),
    };
    let counts = match state.store.synced_counts().await {
        Ok(counts) => counts,
        Err(error) => return crate::admin::site_internal_error(error),
    };
    let site_name = match state.store.settings().await {
        Ok(settings) => settings
            .get("workspace_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        Err(_) => String::new(),
    };
    let version = match state.store.config_version().await {
        Ok(version) => version,
        Err(error) => return crate::admin::site_internal_error(error),
    };
    axum::Json(json!({
        "site_role": SiteRole::Primary.as_str(),
        "version": version,
        "pairing_id": pairing_id,
        "site_name": site_name,
        "gateway_version": crate::self_update::CURRENT_VERSION,
        "counts": counts,
    }))
    .into_response()
}

/// `GET /api/v1/replica/snapshot`: the whole mirrored configuration.
pub async fn replica_snapshot_handler(
    axum::extract::State(state): axum::extract::State<AppState>,
    headers: axum::http::HeaderMap,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
) -> axum::response::Response {
    if let Err((status, body)) = replica_access(&state, &headers, peer).await {
        return (status, axum::Json(body)).into_response();
    }
    match state.store.config_snapshot(&state.keys).await {
        Ok(snapshot) => axum::Json(snapshot).into_response(),
        Err(error) => {
            eprintln!("replica snapshot could not be built: {error}");
            crate::admin::site_internal_error("the configuration snapshot could not be built")
        }
    }
}

/// Pairs this gateway with a primary. An existing primary whose channels far
/// outnumber the primary's is only converted after `confirm`.
pub async fn pair_with_primary(
    state: &AppState,
    primary_url: &str,
    token: &str,
    confirm: bool,
) -> Result<PairOutcome, PairError> {
    let primary_url = normalize_primary_url(primary_url).map_err(|_| PairError::InvalidUrl)?;
    let token = token.trim();
    if token.is_empty() || token.len() > 512 || token.contains(char::is_whitespace) {
        return Err(PairError::InvalidToken);
    }
    let manifest = fetch_manifest(&primary_url, token, None, &state.traffic)
        .await
        .map_err(PairError::Primary)?;
    if manifest.site_role != SiteRole::Primary.as_str() {
        return Err(PairError::Primary(SyncFailure::NotAPrimary));
    }
    let (local_providers, local_routes, local_keys) = state
        .store
        .comparison_counts()
        .await
        .map_err(PairError::Storage)?;
    let count = |key: &str| manifest.counts.get(key).copied().unwrap_or(0);
    let comparison = Comparison {
        local_providers,
        primary_providers: count("providers"),
        local_routes,
        primary_routes: count("routes"),
        local_keys,
        primary_keys: count("client_keys"),
    };
    if comparison.primary_has_far_fewer_channels() && !confirm {
        return Ok(PairOutcome {
            status: "confirm",
            comparison,
            link: None,
            sync_error: None,
        });
    }
    let Manifest {
        site_name,
        pairing_id,
        ..
    } = manifest;
    state
        .store
        .link_replica(
            &primary_url,
            site_name.as_deref(),
            pairing_id,
            token,
            &state.keys,
        )
        .await
        .map_err(PairError::Storage)?;
    let sync_error = sync_once(state, true, None)
        .await
        .err()
        .map(|failure| failure.code());
    let link = state
        .store
        .replica_link(&state.keys)
        .await
        .ok()
        .flatten()
        .map(|(link, _)| link);
    Ok(PairOutcome {
        status: "paired",
        comparison,
        link,
        sync_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_allows_local_management_and_probes_only() {
        let post = axum::http::Method::POST;
        let delete = axum::http::Method::DELETE;
        for path in [
            "/auth/login",
            "/users/3/role",
            "/site/pair",
            "/backups",
            "/database/prepare",
            "/update",
            "/settings",
            "/privacy/dry-run",
            "/providers/1/test",
            "/routes/2/test",
            "/providers/1/probe",
            "/providers/1/fingerprint",
            "/keys/4/copy",
        ] {
            assert!(replica_allows(&post, path), "{path} stays local");
        }
        assert!(replica_allows(&delete, "/requests"));
        for path in [
            "/providers",
            "/providers/1",
            "/routes",
            "/keys",
            "/groups",
            "/model-groups",
            "/plugins/install",
            "/proxy-pools",
            "/models/pricing",
            "/models/metadata/sync",
            "/providers/1/models/sync",
            "/ai/pool",
            "/ai/routes/generate",
        ] {
            assert!(!replica_allows(&post, path), "{path} mirrors the primary");
        }
        assert!(!replica_allows(&delete, "/routes"));
        assert!(!replica_allows(&delete, "/keys/4"));
    }

    #[test]
    fn comparison_flags_a_primary_with_far_fewer_channels() {
        let comparison = |local, primary| Comparison {
            local_providers: local,
            primary_providers: primary,
            local_routes: 0,
            primary_routes: 0,
            local_keys: 0,
            primary_keys: 0,
        };
        assert!(comparison(10, 4).primary_has_far_fewer_channels());
        assert!(comparison(3, 0).primary_has_far_fewer_channels());
        assert!(!comparison(3, 2).primary_has_far_fewer_channels());
        assert!(!comparison(2, 0).primary_has_far_fewer_channels());
        assert!(!comparison(4, 6).primary_has_far_fewer_channels());
    }

    #[test]
    fn primary_url_requires_a_bare_http_origin() {
        assert_eq!(
            normalize_primary_url("https://sepia.example.com/").unwrap(),
            "https://sepia.example.com"
        );
        assert_eq!(
            normalize_primary_url("http://127.0.0.1:5000").unwrap(),
            "http://127.0.0.1:5000"
        );
        assert!(normalize_primary_url("https://user:pass@sepia.example.com").is_err());
        assert!(normalize_primary_url("ftp://sepia.example.com").is_err());
        assert!(normalize_primary_url("https://sepia.example.com?token=1").is_err());
        assert!(normalize_primary_url("sepia.example.com").is_err());
        assert!(normalize_primary_url("").is_err());
    }

    #[test]
    fn sync_failures_carry_stable_codes() {
        assert_eq!(SyncFailure::from_status(401).code(), "token_rejected");
        assert_eq!(SyncFailure::from_status(409).code(), "not_a_primary");
        assert_eq!(SyncFailure::from_status(502).code(), "http_status:502");
        assert_eq!(SyncFailure::Apply.code(), "apply_failed");
    }

    #[test]
    fn synced_tables_follow_import_order_and_stay_site_local() {
        let order = crate::database_migration::IMPORT_TABLE_ORDER;
        let positions: Vec<usize> = SYNCED_TABLES
            .iter()
            .map(|spec| {
                order
                    .iter()
                    .position(|known| *known == spec.name)
                    .expect("known table")
            })
            .collect();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        let names: Vec<&str> = SYNCED_TABLES.iter().map(|spec| spec.name).collect();
        for local in [
            "site_replication",
            "replica_pairings",
            "requests",
            "users",
            "quota_usage",
        ] {
            assert!(!names.contains(&local), "{local} stays on each site");
        }
        for (table, _, _) in SECRET_COLUMNS {
            assert!(names.contains(table), "{table} carries a secret");
        }
        // Every mirrored row is matched on its key, so each key column must
        // be one the table really has.
        for spec in SYNCED_TABLES {
            assert!(
                !spec.key.is_empty() && spec.key.iter().all(|column| !column.is_empty()),
                "{} has a key",
                spec.name
            );
        }
    }

    async fn test_response_server(
        body: impl Fn() -> axum::body::Body + Clone + Send + Sync + 'static,
        headers: axum::http::HeaderMap,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use axum::{Router, routing::any};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new().fallback(any(move || {
            let body = body.clone();
            let headers = headers.clone();
            async move {
                let mut response = axum::response::Response::new(body());
                *response.headers_mut() = headers;
                response
            }
        }));
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), server)
    }

    #[tokio::test]
    async fn fetch_manifest_accepts_a_bounded_json_response() {
        use axum::body::Body;

        let body =
            r#"{"site_role":"primary","version":7,"pairing_id":3,"site_name":"test","counts":{}}"#
                .to_string();
        let (base, server) = test_response_server(
            move || Body::from(body.clone()),
            axum::http::HeaderMap::new(),
        )
        .await;

        let manifest = tokio::time::timeout(
            Duration::from_secs(3),
            fetch_manifest(
                &base,
                "test-token",
                None,
                &crate::traffic::TrafficMeter::new(),
            ),
        )
        .await
        .expect("manifest response reader timed out")
        .unwrap_or_else(|error| panic!("manifest sync failed: {error:?}"));
        assert_eq!(manifest.version, 7);
        assert_eq!(manifest.pairing_id, 3);
        server.abort();
    }

    #[tokio::test]
    async fn bounded_replica_body_rejects_oversized_content_length_before_reading() {
        use axum::body::Body;

        let mut headers = axum::http::HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_LENGTH,
            axum::http::HeaderValue::from_static("9"),
        );
        let (base, server) = test_response_server(
            || {
                Body::from_stream(futures_util::stream::pending::<
                    Result<Vec<u8>, std::io::Error>,
                >())
            },
            headers,
        )
        .await;
        let client = crate::relay::protected_http_client(10).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            let response = client.get(&base).send().await.unwrap();
            assert_eq!(response.content_length(), Some(9));
            read_bounded_response_body(response, 8, &crate::traffic::TrafficMeter::new()).await
        })
        .await
        .expect("oversized Content-Length should fail without waiting for the body");

        assert_eq!(result, Err(SyncFailure::InvalidResponse));
        server.abort();
    }

    #[tokio::test]
    async fn bounded_replica_body_stops_on_chunked_overflow_without_waiting_for_eof() {
        use axum::body::Body;

        let (base, server) = test_response_server(
            || {
                let chunks = futures_util::stream::iter(vec![
                    Ok::<Vec<u8>, std::io::Error>(vec![b'a'; 5]),
                    Ok::<Vec<u8>, std::io::Error>(vec![b'b'; 4]),
                ]);
                Body::from_stream(futures_util::StreamExt::chain(
                    chunks,
                    futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>(),
                ))
            },
            axum::http::HeaderMap::new(),
        )
        .await;
        let client = crate::relay::protected_http_client(10).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(3), async {
            let response = client.get(&base).send().await.unwrap();
            assert_eq!(response.content_length(), None);
            read_bounded_response_body(response, 8, &crate::traffic::TrafficMeter::new()).await
        })
        .await
        .expect("chunked response should stop as soon as its byte limit is exceeded");

        assert_eq!(result, Err(SyncFailure::InvalidResponse));
        server.abort();
    }
}
