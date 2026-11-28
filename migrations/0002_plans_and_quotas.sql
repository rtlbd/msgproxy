-- Plans (per-tenant rate limit, message quotas, queue cap) and usage counters.

-- NULL means "no limit" in every limit column.
CREATE TABLE plans (
    name                text        PRIMARY KEY CHECK (name ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    -- API rate limit (token bucket): sustained requests per minute and the burst size.
    requests_per_minute integer     CHECK (requests_per_minute > 0),
    burst               integer     CHECK (burst > 0),
    -- Accepted messages per UTC day and per UTC calendar month.
    messages_per_day    bigint      CHECK (messages_per_day >= 0),
    messages_per_month  bigint      CHECK (messages_per_month >= 0),
    -- Messages a tenant may have waiting (queued or sending) at once.
    max_queued          bigint      CHECK (max_queued > 0),
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    CHECK ((requests_per_minute IS NULL) = (burst IS NULL))
);

-- Every tenant starts here. No message quota; a rate limit and a queue cap high enough for
-- normal use, so that one tenant cannot exhaust the API or the queue for the others.
INSERT INTO plans (name, requests_per_minute, burst, max_queued)
VALUES ('default', 3000, 300, 10000);

ALTER TABLE tenants
    ADD COLUMN plan text NOT NULL DEFAULT 'default'
        REFERENCES plans (name) ON UPDATE CASCADE ON DELETE RESTRICT;

-- Accepted messages per tenant and period. `period_start` is the UTC day, or the first day of
-- the UTC month. Incremented in the transaction that inserts the message.
CREATE TABLE tenant_usage (
    tenant_id    uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    period       text        NOT NULL CHECK (period IN ('day', 'month')),
    period_start date        NOT NULL,
    messages     bigint      NOT NULL DEFAULT 0 CHECK (messages >= 0),
    updated_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, period, period_start)
);
