pub mod admin;
pub mod ai;
pub mod analytics_cache;
pub mod attempts;
pub mod auxiliary;
pub mod backup;
pub mod backup_import;
pub mod bootstrap;
pub(crate) mod client_ip;
pub mod context_probe;
pub mod controls;
pub mod crypto;
pub mod database;
pub mod database_admin;
pub mod database_migration;
pub mod db_settings;
pub mod deletion;
pub mod discovery;
pub mod events;
pub mod fingerprint;
#[cfg(test)]
mod job_test;
pub mod key_login;
pub mod lifecycle;
pub mod live;
pub mod maintenance;
pub mod mcp;
pub mod metadata;
pub mod metadata_sync;
pub mod model_sync;
pub mod normalize;
pub mod observability;
pub mod plugin;
pub mod plugin_install;
mod plugin_session;
pub mod policy;
pub mod privacy;
mod private_file;
pub mod probe;
pub mod protocol;
pub mod provider_monitor;
pub mod proxy;
pub mod proxy_feed;
pub mod proxy_refresh;
pub mod quota;
pub mod realtime;
pub mod relay;
pub mod replication;
pub mod request_clear;
pub mod response_api;
pub mod response_store;
pub mod responses;
pub mod restore;
pub mod rewrite;
pub mod rollup;
pub mod self_update;
pub mod server;
pub mod settings;
pub mod site_sync;
pub mod snapshot;
pub mod store;
pub mod strategy;
pub(crate) mod stream_capture;
pub(crate) mod totp;
pub mod traffic;
pub mod traffic_rollup;
pub mod tunnel;
pub mod updates;
pub mod webauthn;

pub static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
pub static POSTGRES_MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/postgres");
pub static MYSQL_MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("./migrations/mysql");

pub use crypto::{KeyStore, default_data_directory};
pub use store::{
    NewProvider, NewRoute, Provider, ProviderKeyInfo, ProviderProtocol, Route, Store,
    UpsertClientKey,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientKey {
    pub id: i64,
    /// Masked display hint (first 10 + … + last 4 characters), written once
    /// at creation for hash-only keys; NULL for copyable keys (revealed in
    /// full instead) and for keys created before the hint existed. Never the
    /// full plaintext and not reversible.
    pub token_hint: Option<String>,
    pub name: String,
    pub models: Vec<String>,
    pub token_limit: i64,
    pub max_amount_micros: i64,
    pub rpm: i64,
    pub tpm: i64,
    pub expires_at: Option<String>,
    pub enabled: bool,
    /// Explicit MCP read grant; never implied by the inference model scope.
    pub mcp_enabled: bool,
    /// MCP write grant; requires `mcp_enabled`.
    pub mcp_write: bool,
    /// Whether the plaintext is retained (encrypted at rest) so an admin can
    /// reveal it again after a second factor. False for legacy hash-only keys
    /// and for rows whose copy columns are missing.
    pub copyable: bool,
}
