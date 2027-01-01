-- Application-layer traffic monitoring; see the SQLite migration of the same
-- name. Hour keys are 20 characters (VARCHAR(32), like usage_hourly after 0019).
ALTER TABLE requests ADD COLUMN bytes_from_client BIGINT NOT NULL DEFAULT 0;
ALTER TABLE requests ADD COLUMN bytes_to_client BIGINT NOT NULL DEFAULT 0;
ALTER TABLE attempts ADD COLUMN bytes_to_upstream BIGINT NOT NULL DEFAULT 0;
ALTER TABLE attempts ADD COLUMN bytes_from_upstream BIGINT NOT NULL DEFAULT 0;

CREATE TABLE `traffic_hourly` (
  `hour` VARCHAR(32) NOT NULL,
  `dimension` VARCHAR(16) NOT NULL,
  `group_value` VARCHAR(255) NOT NULL,
  `bytes_from_client` BIGINT NOT NULL DEFAULT 0,
  `bytes_to_client` BIGINT NOT NULL DEFAULT 0,
  `bytes_to_upstream` BIGINT NOT NULL DEFAULT 0,
  `bytes_from_upstream` BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (`dimension`, `hour`, `group_value`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
CREATE INDEX `traffic_hourly_hour` ON `traffic_hourly` (`hour`);
CREATE TABLE `traffic_hourly_dirty` (
  `hour` VARCHAR(32) NOT NULL,
  PRIMARY KEY (`hour`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
