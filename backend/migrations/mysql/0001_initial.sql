-- Sepia gateway: complete current schema for MySQL 8.0.13+ (InnoDB, DYNAMIC
-- row format, utf8mb4 binary collation). Consolidated from the SQLite
-- migration series 0001-0037. Generated ID columns are BIGINT AUTO_INCREMENT
-- so explicit historical IDs can be carried over. Deliberately binary
-- collation preserves SQLite's case-sensitive UNIQUE comparisons, and TEXT
-- defaults use MySQL 8.0.13 expression-default syntax.

CREATE TABLE `meta` (
  `key` VARCHAR(255) NOT NULL,
  `value` TEXT NOT NULL,
  PRIMARY KEY (`key`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `admins` (
  `id` BIGINT NOT NULL,
  `username` VARCHAR(255) NOT NULL,
  `password_hash` TEXT NOT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `admins_username` (`username`),
  CONSTRAINT `admins_singleton` CHECK (`id` = 1)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `sessions` (
  `token_hash` VARCHAR(255) NOT NULL,
  `username` TEXT NOT NULL,
  `expires_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`token_hash`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `keystore_metadata` (
  `id` BIGINT NOT NULL,
  `nonce` TEXT NOT NULL,
  `ciphertext` TEXT NOT NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `keystore_metadata_singleton` CHECK (`id` = 1)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `channel_groups` (
  `id` VARCHAR(255) NOT NULL,
  `name` VARCHAR(255) NOT NULL,
  `description` TEXT NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `channel_groups_name` (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `workspace_settings` (
  `key` VARCHAR(255) NOT NULL,
  `value` TEXT NOT NULL,
  PRIMARY KEY (`key`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `providers` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `name` VARCHAR(255) NOT NULL,
  `protocol` VARCHAR(64) NOT NULL,
  `endpoint` TEXT NOT NULL,
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `group_id` VARCHAR(255) NOT NULL DEFAULT 'official',
  `mode` VARCHAR(32) NOT NULL DEFAULT 'single',
  `plugin_id` VARCHAR(255) NULL,
  `headers` LONGTEXT NOT NULL DEFAULT ('[]'),
  `param_replace` LONGTEXT NOT NULL DEFAULT ('[]'),
  `prompt_replace` LONGTEXT NOT NULL DEFAULT ('[]'),
  `param_defaults` LONGTEXT NOT NULL DEFAULT ('[]'),
  `proxy_pool_id` BIGINT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `providers_name` (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `provider_endpoints` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `provider_id` BIGINT NOT NULL,
  `endpoint` TEXT NOT NULL,
  `position` BIGINT NOT NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_provider_endpoints_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `provider_keys` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `provider_id` BIGINT NOT NULL,
  `nonce` TEXT NOT NULL,
  `ciphertext` TEXT NOT NULL,
  `disabled` SMALLINT NOT NULL DEFAULT 0,
  `models` LONGTEXT NULL,
  `endpoint_id` BIGINT NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_provider_keys_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE,
  CONSTRAINT `fk_provider_keys_endpoint` FOREIGN KEY (`endpoint_id`) REFERENCES `provider_endpoints` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `provider_models` (
  `provider_id` BIGINT NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `input_price_micros` BIGINT NOT NULL DEFAULT 0,
  `output_price_micros` BIGINT NOT NULL DEFAULT 0,
  `cache_read_price_micros` BIGINT NOT NULL DEFAULT 0,
  `cache_write_price_micros` BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (`provider_id`, `model`),
  CONSTRAINT `fk_provider_models_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `routes` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `slug` VARCHAR(255) NOT NULL,
  `patterns` LONGTEXT NOT NULL,
  `is_default` SMALLINT NOT NULL DEFAULT 0,
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `position` BIGINT NOT NULL,
  `list_members` SMALLINT NOT NULL DEFAULT 1,
  `name` TEXT NOT NULL DEFAULT (''),
  `description` TEXT NOT NULL DEFAULT (''),
  `strategy` VARCHAR(32) NOT NULL DEFAULT 'priority',
  `headers` LONGTEXT NOT NULL DEFAULT ('[]'),
  `param_replace` LONGTEXT NOT NULL DEFAULT ('[]'),
  `prompt_replace` LONGTEXT NOT NULL DEFAULT ('[]'),
  `param_defaults` LONGTEXT NOT NULL DEFAULT ('[]'),
  `max_attempts` BIGINT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `routes_slug` (`slug`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `route_candidates` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `route_id` BIGINT NOT NULL,
  `provider_id` BIGINT NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `position` BIGINT NOT NULL,
  `weight` BIGINT NOT NULL DEFAULT 1,
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_route_candidates_route` FOREIGN KEY (`route_id`) REFERENCES `routes` (`id`) ON DELETE CASCADE,
  CONSTRAINT `fk_route_candidates_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `client_keys` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `token_hash` VARCHAR(255) NOT NULL,
  `name` TEXT NOT NULL,
  `models` LONGTEXT NOT NULL,
  `token_limit` BIGINT NOT NULL,
  `max_amount_micros` BIGINT NOT NULL,
  `rpm` BIGINT NOT NULL,
  `tpm` BIGINT NOT NULL,
  `expires_at` VARCHAR(64) NULL,
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `mcp_enabled` SMALLINT NOT NULL DEFAULT 0,
  `mcp_write` SMALLINT NOT NULL DEFAULT 0,
  `token_hint` VARCHAR(64) NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `client_keys_token_hash` (`token_hash`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `client_key_policies` (
  `client_key_id` BIGINT NOT NULL,
  `ip_whitelist` LONGTEXT NOT NULL DEFAULT ('[]'),
  `model_quotas` LONGTEXT NOT NULL DEFAULT ('{}'),
  `allowed_groups` LONGTEXT NOT NULL DEFAULT ('[]'),
  `excluded_providers` LONGTEXT NOT NULL DEFAULT ('[]'),
  `model_groups` LONGTEXT NOT NULL DEFAULT ('[]'),
  PRIMARY KEY (`client_key_id`),
  CONSTRAINT `fk_client_key_policies_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `requests` (
  `id` VARCHAR(255) NOT NULL,
  `client_key_id` BIGINT NULL,
  `protocol` VARCHAR(64) NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `status` VARCHAR(64) NOT NULL,
  `input_tokens` BIGINT NOT NULL DEFAULT 0,
  `output_tokens` BIGINT NOT NULL DEFAULT 0,
  `cost_micros` BIGINT NOT NULL DEFAULT 0,
  `latency_ms` BIGINT NOT NULL DEFAULT 0,
  `created_at` VARCHAR(64) NOT NULL,
  `route` VARCHAR(255) NULL,
  `client_ip` VARCHAR(64) NULL,
  `first_byte_ms` BIGINT NULL,
  `cached_tokens` BIGINT NOT NULL DEFAULT 0,
  `reasoning_tokens` BIGINT NOT NULL DEFAULT 0,
  `cache_write_tokens` BIGINT NOT NULL DEFAULT 0,
  `user_agent` TEXT NULL,
  PRIMARY KEY (`id`),
  KEY `requests_created` (`created_at`),
  CONSTRAINT `fk_requests_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `attempts` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `request_id` VARCHAR(255) NOT NULL,
  `provider_id` BIGINT NULL,
  `provider_key_id` BIGINT NULL,
  `model` VARCHAR(255) NOT NULL,
  `status` VARCHAR(64) NOT NULL,
  `error` TEXT NULL,
  `input_tokens` BIGINT NOT NULL DEFAULT 0,
  `output_tokens` BIGINT NOT NULL DEFAULT 0,
  `latency_ms` BIGINT NOT NULL DEFAULT 0,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `attempts_request` (`request_id`),
  CONSTRAINT `fk_attempts_request` FOREIGN KEY (`request_id`) REFERENCES `requests` (`id`) ON DELETE CASCADE,
  CONSTRAINT `fk_attempts_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `request_bodies` (
  `request_id` VARCHAR(255) NOT NULL,
  `request_body` LONGTEXT NOT NULL,
  `response_body` LONGTEXT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`request_id`),
  CONSTRAINT `fk_request_bodies_request` FOREIGN KEY (`request_id`) REFERENCES `requests` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `quota_usage` (
  `client_key_id` BIGINT NOT NULL,
  `period` VARCHAR(32) NOT NULL,
  `requests` BIGINT NOT NULL DEFAULT 0,
  `tokens` BIGINT NOT NULL DEFAULT 0,
  `amount_micros` BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (`client_key_id`, `period`),
  CONSTRAINT `fk_quota_usage_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `quota_reservations` (
  `id` VARCHAR(255) NOT NULL,
  `client_key_id` BIGINT NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `token_estimate` BIGINT NOT NULL,
  `amount_micros` BIGINT NOT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  `input_estimate` BIGINT NOT NULL DEFAULT 0,
  `output_estimate` BIGINT NOT NULL DEFAULT 0,
  `model_bound` SMALLINT NOT NULL DEFAULT 1,
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_quota_reservations_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `quota_model_usage` (
  `client_key_id` BIGINT NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `period` VARCHAR(32) NOT NULL,
  `requests` BIGINT NOT NULL DEFAULT 0,
  `tokens` BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (`client_key_id`, `model`, `period`),
  CONSTRAINT `fk_quota_model_usage_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `api_responses` (
  `id` VARCHAR(255) NOT NULL,
  `client_key_id` BIGINT NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `status` VARCHAR(64) NOT NULL,
  `background` SMALLINT NOT NULL DEFAULT 0,
  `conversation_id` VARCHAR(255) NULL,
  `previous_response_id` VARCHAR(255) NULL,
  `request_json` LONGTEXT NOT NULL,
  `response_json` LONGTEXT NULL,
  `input_items_json` LONGTEXT NOT NULL,
  `output_items_json` LONGTEXT NOT NULL DEFAULT ('[]'),
  `stream_events_json` LONGTEXT NOT NULL DEFAULT ('[]'),
  `cancel_requested` SMALLINT NOT NULL DEFAULT 0,
  `created_at` VARCHAR(64) NOT NULL,
  `updated_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `api_responses_client` (`client_key_id`, `created_at`),
  CONSTRAINT `fk_api_responses_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `conversations` (
  `id` VARCHAR(255) NOT NULL,
  `client_key_id` BIGINT NOT NULL,
  `metadata_json` LONGTEXT NOT NULL DEFAULT ('{}'),
  `created_at` VARCHAR(64) NOT NULL,
  `updated_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_conversations_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `conversation_items` (
  `conversation_id` VARCHAR(255) NOT NULL,
  `position` BIGINT NOT NULL,
  `item_id` VARCHAR(255) NULL,
  `item_json` LONGTEXT NOT NULL,
  PRIMARY KEY (`conversation_id`, `position`),
  KEY `conversation_items_id` (`conversation_id`, `item_id`),
  CONSTRAINT `fk_conversation_items_conversation` FOREIGN KEY (`conversation_id`) REFERENCES `conversations` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `auxiliary_tasks` (
  `task_id` VARCHAR(255) NOT NULL,
  `client_key_id` BIGINT NOT NULL,
  `provider_id` BIGINT NOT NULL,
  `provider_key_id` BIGINT NULL,
  `kind` VARCHAR(16) NOT NULL,
  `model` VARCHAR(255) NOT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  `upstream_task_id` VARCHAR(255) NULL,
  `endpoint` TEXT NULL,
  PRIMARY KEY (`task_id`),
  KEY `auxiliary_tasks_client` (`client_key_id`, `created_at`),
  CONSTRAINT `fk_auxiliary_tasks_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE CASCADE,
  CONSTRAINT `fk_auxiliary_tasks_provider` FOREIGN KEY (`provider_id`) REFERENCES `providers` (`id`) ON DELETE CASCADE,
  CONSTRAINT `fk_auxiliary_tasks_provider_key` FOREIGN KEY (`provider_key_id`) REFERENCES `provider_keys` (`id`) ON DELETE SET NULL,
  CONSTRAINT `auxiliary_tasks_kind` CHECK (`kind` IN ('video', 'suno'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `model_metadata` (
  `model` VARCHAR(255) NOT NULL,
  `source` TEXT NOT NULL,
  `source_id` TEXT NOT NULL,
  `base_model` TEXT NOT NULL,
  `display_name` TEXT NOT NULL,
  `description` TEXT NOT NULL DEFAULT (''),
  `context_length` BIGINT NOT NULL DEFAULT 0,
  `input_modalities` LONGTEXT NOT NULL DEFAULT ('[]'),
  `output_modalities` LONGTEXT NOT NULL DEFAULT ('[]'),
  `capabilities` LONGTEXT NOT NULL DEFAULT ('[]'),
  `input_price_nanos` BIGINT NULL,
  `output_price_nanos` BIGINT NULL,
  `fetched_at` VARCHAR(64) NOT NULL,
  `cache_read_price_nanos` BIGINT NULL,
  `cache_write_price_nanos` BIGINT NULL,
  PRIMARY KEY (`model`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `catalog_meta` (
  `key` VARCHAR(255) NOT NULL,
  `value` TEXT NOT NULL,
  PRIMARY KEY (`key`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `plugins` (
  `id` VARCHAR(255) NOT NULL,
  `name` TEXT NOT NULL,
  `version` VARCHAR(64) NOT NULL,
  `enabled` SMALLINT NOT NULL DEFAULT 0,
  `status` VARCHAR(32) NOT NULL DEFAULT 'disabled',
  `manifest` LONGTEXT NOT NULL,
  `config` LONGTEXT NOT NULL DEFAULT ('{}'),
  `wasm` LONGBLOB NOT NULL,
  `ui_bundle` LONGTEXT NOT NULL DEFAULT ('{}'),
  `sha256` VARCHAR(64) NOT NULL,
  `installed_at` VARCHAR(64) NOT NULL,
  `updated_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `plugin_kv` (
  `plugin_id` VARCHAR(255) NOT NULL,
  `key` VARCHAR(255) NOT NULL,
  `value` LONGTEXT NOT NULL,
  PRIMARY KEY (`plugin_id`, `key`),
  CONSTRAINT `fk_plugin_kv_plugin` FOREIGN KEY (`plugin_id`) REFERENCES `plugins` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `plugin_secrets` (
  `plugin_id` VARCHAR(255) NOT NULL,
  `key` VARCHAR(255) NOT NULL,
  `nonce` TEXT NOT NULL,
  `ciphertext` TEXT NOT NULL,
  PRIMARY KEY (`plugin_id`, `key`),
  CONSTRAINT `fk_plugin_secrets_plugin` FOREIGN KEY (`plugin_id`) REFERENCES `plugins` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `users` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `username` VARCHAR(255) NOT NULL,
  `password_hash` TEXT NOT NULL,
  `role` VARCHAR(16) NOT NULL,
  `webauthn_user_id` VARCHAR(255) NOT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  UNIQUE KEY `users_username` (`username`),
  UNIQUE KEY `users_webauthn_user_id` (`webauthn_user_id`),
  CONSTRAINT `users_role` CHECK (`role` IN ('admin', 'editor', 'viewer'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `webauthn_credentials` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `user_id` BIGINT NOT NULL,
  `name` TEXT NOT NULL,
  `credential` TEXT NOT NULL,
  `created_at` VARCHAR(64) NOT NULL,
  `last_used_at` VARCHAR(64) NULL,
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_webauthn_credentials_user` FOREIGN KEY (`user_id`) REFERENCES `users` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `webauthn_challenges` (
  `token_hash` VARCHAR(255) NOT NULL,
  `kind` VARCHAR(16) NOT NULL,
  `user_id` BIGINT NULL,
  `state` LONGTEXT NOT NULL,
  `expires_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`token_hash`),
  CONSTRAINT `fk_webauthn_challenges_user` FOREIGN KEY (`user_id`) REFERENCES `users` (`id`) ON DELETE CASCADE,
  CONSTRAINT `webauthn_challenges_kind` CHECK (`kind` IN ('register', 'login'))
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `ai_pool_services` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `name` TEXT NOT NULL,
  `endpoint` TEXT NOT NULL,
  `nonce` TEXT NOT NULL,
  `ciphertext` TEXT NOT NULL,
  `model` VARCHAR(255) NOT NULL DEFAULT '',
  `models` LONGTEXT NOT NULL DEFAULT ('[]'),
  `timeout_seconds` BIGINT NOT NULL DEFAULT 60,
  `concurrency` BIGINT NOT NULL DEFAULT 2,
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `position` BIGINT NOT NULL DEFAULT 0,
  `created_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  `updated_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  `provider_id` BIGINT NULL,
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `model_groups` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `name` VARCHAR(255) NOT NULL,
  `description` TEXT NOT NULL DEFAULT (''),
  `members` LONGTEXT NOT NULL DEFAULT ('[]'),
  `created_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  `updated_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  PRIMARY KEY (`id`),
  UNIQUE KEY `model_groups_name` (`name`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `mcp_audit` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `client_key_id` BIGINT NULL,
  `key_name` TEXT NOT NULL,
  `tool` VARCHAR(255) NOT NULL,
  `write` SMALLINT NOT NULL DEFAULT 0,
  `ok` SMALLINT NOT NULL,
  `error` TEXT NULL,
  `args_summary` TEXT NOT NULL DEFAULT (''),
  `client_ip` VARCHAR(64) NULL,
  `created_at` VARCHAR(64) NOT NULL,
  PRIMARY KEY (`id`),
  KEY `mcp_audit_created` (`created_at`),
  CONSTRAINT `fk_mcp_audit_key` FOREIGN KEY (`client_key_id`) REFERENCES `client_keys` (`id`) ON DELETE SET NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `proxy_pools` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `name` TEXT NOT NULL,
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `strategy` VARCHAR(32) NOT NULL DEFAULT 'round-robin',
  `fail_threshold` BIGINT NOT NULL DEFAULT 3,
  `cooldown_seconds` BIGINT NOT NULL DEFAULT 60,
  `created_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  `updated_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  PRIMARY KEY (`id`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `proxy_entries` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `pool_id` BIGINT NOT NULL,
  `scheme` VARCHAR(32) NOT NULL,
  `host` VARCHAR(255) NOT NULL,
  `port` BIGINT NOT NULL,
  `username` VARCHAR(255) NOT NULL DEFAULT '',
  `secret_nonce` TEXT NULL,
  `secret_ciphertext` TEXT NULL,
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `source` VARCHAR(32) NOT NULL DEFAULT 'static',
  `subscription_id` BIGINT NULL,
  `position` BIGINT NOT NULL DEFAULT 0,
  `created_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  `tunnel_nonce` TEXT NULL,
  `tunnel_ciphertext` TEXT NULL,
  `local_port` BIGINT NULL,
  PRIMARY KEY (`id`),
  KEY `proxy_entries_pool` (`pool_id`, `position`),
  KEY `proxy_entries_subscription` (`subscription_id`),
  CONSTRAINT `fk_proxy_entries_pool` FOREIGN KEY (`pool_id`) REFERENCES `proxy_pools` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `proxy_health` (
  `entry_id` BIGINT NOT NULL,
  `consecutive_failures` BIGINT NOT NULL DEFAULT 0,
  `cooldown_until` VARCHAR(64) NULL,
  `last_error` TEXT NOT NULL DEFAULT (''),
  `last_latency_ms` BIGINT NULL,
  `updated_at` VARCHAR(64) NOT NULL DEFAULT (DATE_FORMAT(NOW(), '%Y-%m-%d %H:%i:%s')),
  PRIMARY KEY (`entry_id`),
  CONSTRAINT `fk_proxy_health_entry` FOREIGN KEY (`entry_id`) REFERENCES `proxy_entries` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE `proxy_subscriptions` (
  `id` BIGINT NOT NULL AUTO_INCREMENT,
  `pool_id` BIGINT NOT NULL,
  `url` TEXT NOT NULL,
  `format` VARCHAR(32) NOT NULL DEFAULT 'auto',
  `refresh_seconds` BIGINT NOT NULL DEFAULT 3600,
  `last_refreshed_at` VARCHAR(64) NULL,
  `last_error` TEXT NOT NULL DEFAULT (''),
  `enabled` SMALLINT NOT NULL DEFAULT 1,
  `last_imported` BIGINT NOT NULL DEFAULT 0,
  `last_skipped` BIGINT NOT NULL DEFAULT 0,
  `generation` VARCHAR(64) NOT NULL DEFAULT '',
  PRIMARY KEY (`id`),
  CONSTRAINT `fk_proxy_subscriptions_pool` FOREIGN KEY (`pool_id`) REFERENCES `proxy_pools` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
