-- NULL means the request predates pricing snapshots or has not settled.
ALTER TABLE requests ADD COLUMN priced BIGINT CHECK (priced IN (0, 1));
