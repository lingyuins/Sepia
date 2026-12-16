CREATE TABLE provider_model_sync (
    provider_id INTEGER PRIMARY KEY REFERENCES providers(id) ON DELETE CASCADE,
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    last_attempt_at TEXT,
    last_error TEXT NOT NULL DEFAULT ''
);
