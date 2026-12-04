-- Masked display hint for client keys: first 10 + … + last 4 characters of
-- the plaintext, written once at creation. Old rows stay NULL (the plaintext
-- is gone); the full token is never stored or reversible from this hint.
ALTER TABLE client_keys ADD COLUMN token_hint TEXT;