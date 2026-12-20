CREATE TABLE `provider_monitor` (
  `provider_id` BIGINT NOT NULL,
  `enabled` SMALLINT NOT NULL DEFAULT 0,
  `interval_seconds` BIGINT NOT NULL DEFAULT 60,
  `timeout_seconds` BIGINT NOT NULL DEFAULT 10,
  `failure_threshold` BIGINT NOT NULL DEFAULT 1,
  `recovery_threshold` BIGINT NOT NULL DEFAULT 1,
  `status` VARCHAR(16) NOT NULL DEFAULT 'unknown',
  `consecutive_failures` BIGINT NOT NULL DEFAULT 0,
  `consecutive_successes` BIGINT NOT NULL DEFAULT 0,
  `last_checked_at` VARCHAR(64) NULL,
  `last_success_at` VARCHAR(64) NULL,
  `last_error` TEXT NOT NULL,
  `last_latency_ms` BIGINT NULL,
  PRIMARY KEY (`provider_id`),
  CONSTRAINT `fk_provider_monitor_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
