-- Quota retention sweeps read by `period`; see the SQLite migration of the
-- same name.
CREATE INDEX `quota_usage_period` ON `quota_usage` (`period`);
CREATE INDEX `quota_model_usage_period` ON `quota_model_usage` (`period`);
