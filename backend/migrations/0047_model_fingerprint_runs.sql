-- One row per model fingerprint test of a provider model, failed tests
-- included. The gateway keeps the latest 20 tests of each provider model and
-- prunes older rows when the next test is recorded.
CREATE TABLE model_fingerprint_runs (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  provider_id INTEGER NOT NULL REFERENCES providers(id) ON DELETE CASCADE,
  model TEXT NOT NULL,
  decision TEXT NOT NULL,
  prediction TEXT NOT NULL DEFAULT '',
  prediction_name TEXT NOT NULL DEFAULT '',
  probability_bps INTEGER,
  error TEXT,
  response TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE INDEX model_fingerprint_runs_provider_model_id
  ON model_fingerprint_runs(provider_id, model, id);
