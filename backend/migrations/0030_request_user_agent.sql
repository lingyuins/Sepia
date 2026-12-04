-- Client User-Agent for the usage "client" dimension. Only the User-Agent
-- header is stored (capped at 256 bytes); no other headers are persisted.
ALTER TABLE requests ADD COLUMN user_agent TEXT;