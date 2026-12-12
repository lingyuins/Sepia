-- Copyable client keys keep their plaintext encrypted at rest so an
-- administrator can reveal it again after a fresh TOTP check. Legacy rows stay
-- NULL in both columns: their plaintext is gone and they remain hash-only.
ALTER TABLE `client_keys`
  ADD COLUMN `client_key_nonce` TEXT NULL,
  ADD COLUMN `client_key_ciphertext` LONGTEXT NULL;

-- Admin TOTP enrollment, one row per console user; no row means not enrolled.
-- pending_until = 0 marks an active enrollment, while last_step = -1 marks a
-- start ceremony that has not accepted a code yet. pending_session_hash binds a
-- pending start to the session that confirmed it (NULL when nothing is
-- pending); attempts/window_start throttle replay checks.
CREATE TABLE `admin_totp` (
  `user_id` BIGINT NOT NULL,
  `nonce` TEXT NOT NULL,
  `ciphertext` LONGTEXT NOT NULL,
  `pending_until` BIGINT NOT NULL,
  `last_step` BIGINT NOT NULL,
  `attempts` BIGINT NOT NULL,
  `window_start` BIGINT NOT NULL,
  `pending_session_hash` TEXT NULL,
  PRIMARY KEY (`user_id`),
  CONSTRAINT `fk_admin_totp_user` FOREIGN KEY (`user_id`) REFERENCES `users` (`id`) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
