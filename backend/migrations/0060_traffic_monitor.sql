-- Application-layer traffic monitoring (流量监控). Four byte directions are
-- recorded per relayed request/attempt: client→gateway and gateway→client on
-- the request row, gateway→upstream and upstream→gateway on each attempt row
-- (failed legs included — bytes that moved are bytes that moved).
ALTER TABLE requests ADD COLUMN bytes_from_client INTEGER NOT NULL DEFAULT 0;
ALTER TABLE requests ADD COLUMN bytes_to_client INTEGER NOT NULL DEFAULT 0;
ALTER TABLE attempts ADD COLUMN bytes_to_upstream INTEGER NOT NULL DEFAULT 0;
ALTER TABLE attempts ADD COLUMN bytes_from_upstream INTEGER NOT NULL DEFAULT 0;

-- Hourly traffic rollup (backend/src/traffic.rs), mirroring usage_hourly:
-- `total`/`key` aggregate request rows (client bytes) plus a per-request sum
-- of all attempt bytes (upstream bytes); `provider` aggregates attempt rows.
-- `system` is flushed from the process-memory meter (all HTTP at the gateway
-- entry plus all outbound HTTP), not derived from request rows.
CREATE TABLE traffic_hourly (
  hour TEXT NOT NULL,
  dimension TEXT NOT NULL,
  group_value TEXT NOT NULL,
  bytes_from_client INTEGER NOT NULL DEFAULT 0,
  bytes_to_client INTEGER NOT NULL DEFAULT 0,
  bytes_to_upstream INTEGER NOT NULL DEFAULT 0,
  bytes_from_upstream INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (dimension, hour, group_value)
);
CREATE INDEX traffic_hourly_hour ON traffic_hourly (hour);

-- Closed hours that still held in-flight requests when rolled; recomputed
-- once no in-flight request remains inside them.
CREATE TABLE traffic_hourly_dirty (hour TEXT PRIMARY KEY);
