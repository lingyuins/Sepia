-- Cache-creation tokens are reported separately from input_tokens by
-- Anthropic; record them per request so they bill at the cache-write price
-- without being double-counted inside the input total.
ALTER TABLE requests ADD COLUMN cache_write_tokens INTEGER NOT NULL DEFAULT 0;