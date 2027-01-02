-- Quota retention sweeps read by `period`; see the SQLite migration of the
-- same name.
CREATE INDEX IF NOT EXISTS quota_usage_period ON quota_usage(period);
CREATE INDEX IF NOT EXISTS quota_model_usage_period ON quota_model_usage(period);
