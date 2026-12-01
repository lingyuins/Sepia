-- Per-route attempt-budget override. NULL inherits the gateway `max_attempts`
-- setting; 0 retries all candidates in rounds until one succeeds; 1-16 is a
-- fixed budget for this route only.
ALTER TABLE routes ADD COLUMN max_attempts INTEGER;