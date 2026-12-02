-- Phase 2 of the proxy pool: subscription refresh outcomes. The
-- proxy_subscriptions table itself shipped with 0026; these columns record
-- what the last refresh imported and how many nodes were skipped (tunnel
-- protocols the gateway cannot consume directly).
ALTER TABLE proxy_subscriptions ADD COLUMN last_imported INTEGER NOT NULL DEFAULT 0;
ALTER TABLE proxy_subscriptions ADD COLUMN last_skipped INTEGER NOT NULL DEFAULT 0;

CREATE INDEX proxy_entries_subscription ON proxy_entries(subscription_id);