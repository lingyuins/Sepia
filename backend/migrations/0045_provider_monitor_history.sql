CREATE TABLE provider_monitor_checks (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  provider_id INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  checked_at TEXT NOT NULL,
  status TEXT NOT NULL,
  latency_ms INTEGER,
  error TEXT NOT NULL DEFAULT ''
);

CREATE INDEX provider_monitor_checks_provider_id_id
  ON provider_monitor_checks(provider_id, id);
