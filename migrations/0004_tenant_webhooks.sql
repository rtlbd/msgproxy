-- Tenant webhooks: one endpoint per tenant, an event outbox, and the delivery log.

CREATE TABLE webhook_endpoints (
    tenant_id            uuid        PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    url                  text        NOT NULL,
    -- HMAC-SHA256 key for X-Msgproxy-Signature. Stored as given: it is needed to sign.
    secret               text        NOT NULL,
    -- Event types to send; empty means all.
    events               text[]      NOT NULL DEFAULT '{}',
    enabled              boolean     NOT NULL DEFAULT true,
    -- Failed deliveries in a row, and the pause they cause (no delivery before `paused_until`).
    consecutive_failures integer     NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    paused_until         timestamptz,
    last_success_at      timestamptz,
    last_failure_at      timestamptz,
    last_error           text,
    created_at           timestamptz NOT NULL,
    updated_at           timestamptz NOT NULL
);

-- The outbox. A row is written in the transaction that changes the message, so no status
-- change is lost; rows are kept (`webhooks.retention_days`) so they can be sent again.
CREATE TABLE tenant_events (
    id               uuid        PRIMARY KEY,
    tenant_id        uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    type             text        NOT NULL,
    message_id       uuid        REFERENCES messages (id) ON DELETE CASCADE,
    -- The request body sent to the endpoint.
    payload          jsonb       NOT NULL,
    status           text        NOT NULL
        CHECK (status IN ('pending', 'delivering', 'delivered', 'failed', 'skipped')),
    -- Deliveries tried since the event was created or last replayed.
    attempts         integer     NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    replays          integer     NOT NULL DEFAULT 0 CHECK (replays >= 0),
    next_attempt_at  timestamptz NOT NULL,
    -- Set while a delivery worker holds the event; `lease_id` fences that worker's writes.
    locked_until     timestamptz,
    lease_id         uuid,
    last_http_status integer,
    last_error       text,
    delivered_at     timestamptz,
    created_at       timestamptz NOT NULL,
    updated_at       timestamptz NOT NULL
);
CREATE INDEX tenant_events_listing ON tenant_events (tenant_id, created_at DESC, id DESC);
CREATE INDEX tenant_events_due     ON tenant_events (tenant_id, next_attempt_at, id)
    WHERE status = 'pending';
CREATE INDEX tenant_events_leased  ON tenant_events (tenant_id, locked_until)
    WHERE status = 'delivering';
CREATE INDEX tenant_events_message ON tenant_events (message_id) WHERE message_id IS NOT NULL;
CREATE INDEX tenant_events_created ON tenant_events (created_at);

-- One row per HTTP request to a tenant's endpoint.
CREATE TABLE tenant_event_deliveries (
    id          bigserial   PRIMARY KEY,
    event_id    uuid        NOT NULL REFERENCES tenant_events (id) ON DELETE CASCADE,
    attempt     integer     NOT NULL,
    -- 0 for the original delivery, n for the n-th replay.
    replay      integer     NOT NULL DEFAULT 0,
    started_at  timestamptz NOT NULL,
    finished_at timestamptz NOT NULL,
    success     boolean     NOT NULL,
    http_status integer,
    error       text
);
CREATE INDEX tenant_event_deliveries_event ON tenant_event_deliveries (event_id, id);
