-- Cache-write pricing: cache-creation input tokens (Anthropic
-- cache_creation_input_tokens) bill at a separate per-token price.
-- 0 = unset (falls back to the normal input price).
ALTER TABLE provider_models ADD COLUMN cache_write_price_micros INTEGER NOT NULL DEFAULT 0;
ALTER TABLE model_metadata ADD COLUMN cache_write_price_nanos INTEGER;