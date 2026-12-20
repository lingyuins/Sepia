CREATE TABLE provider_monitor (
  provider_id BIGINT PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
  enabled BOOLEAN NOT NULL DEFAULT FALSE,
  interval_seconds BIGINT NOT NULL DEFAULT 60,
  timeout_seconds BIGINT NOT NULL DEFAULT 10,
  failure_threshold BIGINT NOT NULL DEFAULT 1,
  recovery_threshold BIGINT NOT NULL DEFAULT 1,
  status VARCHAR(16) NOT NULL DEFAULT 'unknown',
  consecutive_failures BIGINT NOT NULL DEFAULT 0,
  consecutive_successes BIGINT NOT NULL DEFAULT 0,
  last_checked_at VARCHAR(64),
  last_success_at VARCHAR(64),
  last_error TEXT NOT NULL DEFAULT '',
  last_latency_ms BIGINT
);
