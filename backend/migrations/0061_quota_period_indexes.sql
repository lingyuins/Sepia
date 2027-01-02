-- Retention for the quota detail rows (#369): the sweeps read both tables by
-- `period` (a UTC minute or its UTC day as YYYYMMDD[HHMM]), which the primary
-- keys — leading with client_key_id — cannot serve. An index per table keeps
-- the batches from re-scanning the whole table on every pass.
CREATE INDEX IF NOT EXISTS quota_usage_period ON quota_usage(period);
CREATE INDEX IF NOT EXISTS quota_model_usage_period ON quota_model_usage(period);
