CREATE TABLE quota_model_usage (
  client_key_id INTEGER NOT NULL REFERENCES client_keys(id) ON DELETE CASCADE,
  model TEXT NOT NULL,
  period TEXT NOT NULL,
  requests INTEGER NOT NULL DEFAULT 0,
  tokens INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (client_key_id, model, period)
);
