-- Outcome of the local privacy policy for one request: the decision and the
-- accepted finding counts per category as JSON. Matched plaintext is never
-- stored; NULL when protection was off or nothing was found.
ALTER TABLE requests ADD COLUMN privacy TEXT NULL;
