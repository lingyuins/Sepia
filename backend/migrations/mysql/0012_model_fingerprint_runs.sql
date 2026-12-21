-- One row per model fingerprint test of a provider model, failed tests
-- included. The gateway keeps the latest 20 tests of each provider model and
-- prunes older rows when the next test is recorded.
CREATE TABLE `model_fingerprint_runs` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `provider_id` BIGINT NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `decision` VARCHAR(32) NOT NULL,
  `prediction` TEXT NOT NULL,
  `prediction_name` TEXT NOT NULL,
  `probability_bps` BIGINT NULL,
  `error` TEXT NULL,
  `response` MEDIUMTEXT NOT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `model_fingerprint_runs_provider_model_id` (`provider_id`, `model`, `id`),
  CONSTRAINT `fk_model_fingerprint_runs_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
