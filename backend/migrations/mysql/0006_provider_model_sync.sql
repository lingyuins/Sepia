CREATE TABLE `provider_model_sync` (
    `provider_id` BIGINT PRIMARY KEY,
    `enabled` BOOLEAN NOT NULL DEFAULT FALSE,
    `last_attempt_at` VARCHAR(40),
    `last_error` VARCHAR(2048) NOT NULL DEFAULT '',
    FOREIGN KEY (`provider_id`) REFERENCES `providers`(`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
