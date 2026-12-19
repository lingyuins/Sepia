CREATE TABLE `realtime_sessions` (
  `id` VARCHAR(255) NOT NULL,
  `request_id` VARCHAR(255) NOT NULL,
  `transport` VARCHAR(32) NOT NULL,
  `protocol` VARCHAR(64) NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `provider_id` BIGINT NULL,
  `status` VARCHAR(64) NOT NULL,
  `close_reason` TEXT NULL,
  `started_at` VARCHAR(64) NOT NULL,
  `ended_at` VARCHAR(64) NULL,
  `client_to_upstream_frames` BIGINT NOT NULL DEFAULT 0,
  `upstream_to_client_frames` BIGINT NOT NULL DEFAULT 0,
  `client_to_upstream_bytes` BIGINT NOT NULL DEFAULT 0,
  `upstream_to_client_bytes` BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (`id`),
  KEY `realtime_sessions_request` (`request_id`),
  CONSTRAINT `fk_realtime_sessions_request` FOREIGN KEY (`request_id`) REFERENCES `requests` (`id`) ON DELETE CASCADE,
  CONSTRAINT `fk_realtime_sessions_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `realtime_events` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `session_id` VARCHAR(255) NOT NULL,
  `sequence` BIGINT NOT NULL,
  `direction` VARCHAR(32) NOT NULL,
  `frame_type` VARCHAR(32) NOT NULL,
  `event_type` VARCHAR(255) NULL,
  `byte_count` BIGINT NOT NULL DEFAULT 0,
  `payload_preview` TEXT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `realtime_events_sequence` (`session_id`, `sequence`),
  CONSTRAINT `fk_realtime_events_session` FOREIGN KEY (`session_id`) REFERENCES `realtime_sessions` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
