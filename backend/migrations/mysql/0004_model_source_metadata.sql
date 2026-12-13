CREATE TABLE `model_source_metadata` (
    `model` VARCHAR(512) NOT NULL,
    `source` VARCHAR(32) NOT NULL,
    `metadata` LONGTEXT NOT NULL,
    PRIMARY KEY (`model`, `source`)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
