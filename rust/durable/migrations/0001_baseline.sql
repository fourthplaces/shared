SELECT pg_advisory_xact_lock(hashtextextended('durable.migrate', 0));
CREATE SCHEMA IF NOT EXISTS durable;
CREATE TABLE IF NOT EXISTS durable.deployment (
    id text PRIMARY KEY CHECK (length(id) > 0),
    routes jsonb NOT NULL
);
CREATE TABLE IF NOT EXISTS durable.root (
    key uuid PRIMARY KEY,
    event uuid NOT NULL UNIQUE,
    event_name text NOT NULL,
    payload jsonb NOT NULL
);
CREATE TABLE IF NOT EXISTS durable.event (
    id uuid PRIMARY KEY,
    root_key uuid NOT NULL REFERENCES durable.root(key),
    deployment text NOT NULL REFERENCES durable.deployment(id),
    name text NOT NULL,
    payload jsonb NOT NULL,
    parent uuid,
    ordinary_pending bigint NOT NULL CHECK (ordinary_pending >= 0),
    completion_pending bigint NOT NULL CHECK (completion_pending >= 0),
    prerequisite_failed boolean,
    failed boolean NOT NULL DEFAULT false,
    settled boolean NOT NULL DEFAULT false
);
CREATE TABLE IF NOT EXISTS durable.delivery (
    id uuid PRIMARY KEY,
    queue_order bigserial NOT NULL,
    event uuid NOT NULL REFERENCES durable.event(id),
    handler text NOT NULL,
    completion boolean NOT NULL,
    max_attempts bigint NOT NULL CHECK (max_attempts BETWEEN 1 AND 4294967295),
    attempts bigint NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4294967295),
    state text NOT NULL CHECK (state IN ('waiting', 'ready', 'running', 'body_done', 'finished')),
    token uuid,
    lease_until timestamptz,
    failure jsonb,
    children bigint NOT NULL DEFAULT 0 CHECK (children >= 0),
    child_failed boolean NOT NULL DEFAULT false,
    body_failed boolean NOT NULL DEFAULT false,
    journal_length bigint NOT NULL DEFAULT 0 CHECK (journal_length >= 0),
    UNIQUE(event, handler, completion),
    CHECK ((state = 'running') = (token IS NOT NULL AND lease_until IS NOT NULL)),
    CHECK (state <> 'finished' OR children = 0)
);
CREATE INDEX IF NOT EXISTS delivery_queue ON durable.delivery(queue_order) WHERE state = 'ready';
CREATE INDEX IF NOT EXISTS delivery_expiry ON durable.delivery(lease_until) WHERE state = 'running';
CREATE INDEX IF NOT EXISTS event_deployment ON durable.event(deployment);
CREATE INDEX IF NOT EXISTS event_parent ON durable.event(parent);
CREATE TABLE IF NOT EXISTS durable.journal (
    delivery uuid NOT NULL REFERENCES durable.delivery(id),
    position bigint NOT NULL CHECK (position >= 0),
    value jsonb NOT NULL,
    PRIMARY KEY(delivery, position)
);
CREATE TABLE IF NOT EXISTS durable.attempt (
    sequence bigserial PRIMARY KEY,
    delivery uuid NOT NULL REFERENCES durable.delivery(id),
    root_key uuid NOT NULL REFERENCES durable.root(key),
    token uuid NOT NULL UNIQUE,
    number bigint NOT NULL CHECK (number BETWEEN 1 AND 4294967295),
    outcome jsonb NOT NULL,
    started_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    ended_at timestamptz,
    UNIQUE(delivery, number)
);
CREATE INDEX IF NOT EXISTS attempt_history ON durable.attempt(root_key, sequence);
