-- Thinking level the client asked for on one chat request (`low`, `high`,
-- `none` …), read from the request's own thinking control. NULL when the
-- client sent none.
ALTER TABLE requests ADD COLUMN reasoning_effort TEXT NULL;
