ALTER TABLE proxy_subscriptions ADD COLUMN generation TEXT NOT NULL DEFAULT '';
UPDATE proxy_subscriptions SET generation = lower(hex(randomblob(16)));
