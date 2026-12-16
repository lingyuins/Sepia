-- NULL means the request predates pricing snapshots or has not settled.
ALTER TABLE requests ADD COLUMN priced INTEGER CHECK (priced IN (0, 1));
