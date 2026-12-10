SELECT pg_advisory_xact_lock(hashtextextended('durable.migrate', 0));
ALTER TABLE durable.delivery
    ADD COLUMN IF NOT EXISTS available_at timestamptz;
