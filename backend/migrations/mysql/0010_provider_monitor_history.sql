CREATE TABLE `provider_monitor_checks` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `provider_id` BIGINT NOT NULL,
  `checked_at` VARCHAR(64) NOT NULL,
  `status` VARCHAR(16) NOT NULL,
  `latency_ms` BIGINT NULL,
  `error` TEXT NOT NULL,
  PRIMARY KEY (`id`),
  KEY `provider_monitor_checks_provider_id_id` (`provider_id`, `id`),
  CONSTRAINT `fk_provider_monitor_checks_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
