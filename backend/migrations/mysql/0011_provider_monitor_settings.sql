-- Provider monitor thresholds became gateway-wide settings. Preserve the
-- legacy values when upgrading an existing database. The lowest provider id
-- is the deterministic source when old per-provider values differ.
INSERT IGNORE INTO workspace_settings (`key`, `value`)
SELECT 'provider_monitor_interval_seconds', CAST(interval_seconds AS CHAR)
FROM provider_monitor
ORDER BY provider_id
LIMIT 1;
INSERT IGNORE INTO workspace_settings (`key`, `value`)
SELECT 'provider_monitor_timeout_seconds', CAST(timeout_seconds AS CHAR)
FROM provider_monitor
ORDER BY provider_id
LIMIT 1;
INSERT IGNORE INTO workspace_settings (`key`, `value`)
SELECT 'provider_monitor_failure_threshold', CAST(failure_threshold AS CHAR)
FROM provider_monitor
ORDER BY provider_id
LIMIT 1;
INSERT IGNORE INTO workspace_settings (`key`, `value`)
SELECT 'provider_monitor_recovery_threshold', CAST(recovery_threshold AS CHAR)
FROM provider_monitor
ORDER BY provider_id
LIMIT 1;
