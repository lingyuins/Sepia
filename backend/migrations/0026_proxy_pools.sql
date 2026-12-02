-- Outbound proxy pool: gateway-level pools referenced by providers.
-- providers.proxy_pool_id NULL = direct connection (every pre-existing provider
-- keeps its current behavior). The binding carries no foreign key — SQLite
-- cannot add an FK through ALTER TABLE — so pool deletion detaches bound
-- providers explicitly in the same transaction (store.delete_proxy_pool).
-- Entries and their health rows cascade from the pool.
ALTER TABLE providers ADD COLUMN proxy_pool_id INTEGER;

CREATE TABLE proxy_pools (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    strategy TEXT NOT NULL DEFAULT 'round-robin',
    fail_threshold INTEGER NOT NULL DEFAULT 3,
    cooldown_seconds INTEGER NOT NULL DEFAULT 60,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE proxy_entries (
    id INTEGER PRIMARY KEY,
    pool_id INTEGER NOT NULL REFERENCES proxy_pools(id) ON DELETE CASCADE,
    scheme TEXT NOT NULL,
    host TEXT NOT NULL,
    port INTEGER NOT NULL,
    username TEXT NOT NULL DEFAULT '',
    secret_nonce TEXT,
    secret_ciphertext TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    source TEXT NOT NULL DEFAULT 'static',
    subscription_id INTEGER,
    position INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL DEFAULT (datetime('now'))
);
CREATE INDEX proxy_entries_pool ON proxy_entries(pool_id, position);

CREATE TABLE proxy_health (
    entry_id INTEGER PRIMARY KEY REFERENCES proxy_entries(id) ON DELETE CASCADE,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    cooldown_until TEXT,
    last_error TEXT NOT NULL DEFAULT '',
    last_latency_ms INTEGER,
    updated_at TEXT NOT NULL DEFAULT (datetime('now'))
);

CREATE TABLE proxy_subscriptions (
    id INTEGER PRIMARY KEY,
    pool_id INTEGER NOT NULL REFERENCES proxy_pools(id) ON DELETE CASCADE,
    url TEXT NOT NULL,
    format TEXT NOT NULL DEFAULT 'auto',
    refresh_seconds INTEGER NOT NULL DEFAULT 3600,
    last_refreshed_at TEXT,
    last_error TEXT NOT NULL DEFAULT '',
    enabled INTEGER NOT NULL DEFAULT 1
);