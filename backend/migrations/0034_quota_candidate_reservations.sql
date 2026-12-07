ALTER TABLE quota_reservations ADD COLUMN input_estimate INTEGER NOT NULL DEFAULT 0;
ALTER TABLE quota_reservations ADD COLUMN output_estimate INTEGER NOT NULL DEFAULT 0;
ALTER TABLE quota_reservations ADD COLUMN model_bound INTEGER NOT NULL DEFAULT 1;

UPDATE quota_reservations
SET input_estimate = token_estimate / 2,
    output_estimate = token_estimate - token_estimate / 2;
