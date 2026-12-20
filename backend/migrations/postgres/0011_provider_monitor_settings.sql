-- Provider monitor thresholds became gateway-wide settings. Preserve the
-- legacy values when upgrading an existing database. The lowest provider id
-- is the deterministic source when old per-provider values differ.
INSERT INTO workspace_settings (key, value)
SELECT 'provider_monitor_interval_seconds', interval_seconds::text
FROM provider_monitor
ORDER BY provider_id
LIMIT 1
ON CONFLICT (key) DO NOTHING;
INSERT INTO workspace_settings (key, value)
SELECT 'provider_monitor_timeout_seconds', timeout_seconds::text
FROM provider_monitor
ORDER BY provider_id
LIMIT 1
ON CONFLICT (key) DO NOTHING;
INSERT INTO workspace_settings (key, value)
SELECT 'provider_monitor_failure_threshold', failure_threshold::text
FROM provider_monitor
ORDER BY provider_id
LIMIT 1
ON CONFLICT (key) DO NOTHING;
INSERT INTO workspace_settings (key, value)
SELECT 'provider_monitor_recovery_threshold', recovery_threshold::text
FROM provider_monitor
ORDER BY provider_id
LIMIT 1
ON CONFLICT (key) DO NOTHING;
