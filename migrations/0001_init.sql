-- msgproxy initial schema. Every row that carries data belongs to a tenant.

CREATE TABLE tenants (
    id         uuid        PRIMARY KEY,
    name       text        NOT NULL UNIQUE CHECK (name ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Client API keys. Only the SHA-256 of the full key is stored; `prefix` identifies it to humans.
CREATE TABLE api_keys (
    id         uuid        PRIMARY KEY,
    tenant_id  uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    name       text        NOT NULL,
    prefix     text        NOT NULL,
    key_hash   bytea       NOT NULL UNIQUE,
    created_at timestamptz NOT NULL DEFAULT now(),
    revoked_at timestamptz
);
CREATE INDEX api_keys_tenant ON api_keys (tenant_id);

-- One row per OpenWA session on a node. Synced by the poller; unassigned (tenant_id NULL) rows are
-- never used for sending.
CREATE TABLE sessions (
    id                     uuid        PRIMARY KEY,
    node                   text        NOT NULL,
    remote_id              text        NOT NULL,
    tenant_id              uuid        REFERENCES tenants (id) ON DELETE SET NULL,
    pool                   text        NOT NULL DEFAULT 'default' CHECK (pool ~ '^[a-z0-9][a-z0-9-]{0,62}$'),
    name                   text,
    phone                  text,
    status                 text        NOT NULL DEFAULT 'unknown',
    engine_loaded          boolean     NOT NULL DEFAULT false,
    restriction_kind       text,
    restriction_expires_at timestamptz,
    last_active_at         timestamptz,
    last_seen_at           timestamptz,
    last_success_at        timestamptz,
    last_failure_at        timestamptz,
    last_used_at           timestamptz,
    consecutive_failures   integer     NOT NULL DEFAULT 0 CHECK (consecutive_failures >= 0),
    cooldown_until         timestamptz,
    created_at             timestamptz NOT NULL DEFAULT now(),
    updated_at             timestamptz NOT NULL DEFAULT now(),
    UNIQUE (node, remote_id)
);
CREATE INDEX sessions_tenant_pool ON sessions (tenant_id, pool) WHERE tenant_id IS NOT NULL;

-- Sticky routing: the session that last sent to a recipient, per tenant.
CREATE TABLE contacts (
    tenant_id  uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    recipient  text        NOT NULL,
    session_id uuid        NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, recipient)
);

-- The queue and the record of every message.
CREATE TABLE messages (
    id                   uuid        PRIMARY KEY,
    tenant_id            uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    api_key_id           uuid        REFERENCES api_keys (id) ON DELETE SET NULL,
    idempotency_key      text,
    request_hash         bytea       NOT NULL,
    recipient            text        NOT NULL,
    body                 text        NOT NULL,
    pool                 text        NOT NULL DEFAULT 'default',
    requested_session_id uuid        REFERENCES sessions (id) ON DELETE SET NULL,
    status               text        NOT NULL
        CHECK (status IN ('queued', 'sending', 'sent', 'delivered', 'read', 'failed', 'unknown')),
    -- The session of the latest attempt. With `pinned`, the only session a retry may use.
    session_id           uuid        REFERENCES sessions (id) ON DELETE SET NULL,
    pinned               boolean     NOT NULL DEFAULT false,
    attempts             integer     NOT NULL DEFAULT 0,
    next_attempt_at      timestamptz NOT NULL DEFAULT now(),
    -- Set while a dispatcher worker holds the message. `lease_id` fences every write of that
    -- worker, so a worker whose lease expired cannot overwrite the next holder's work.
    locked_until         timestamptz,
    lease_id             uuid,
    provider_message_id  text,
    last_error           text,
    created_at           timestamptz NOT NULL DEFAULT now(),
    updated_at           timestamptz NOT NULL DEFAULT now(),
    sent_at              timestamptz,
    expires_at           timestamptz NOT NULL,
    UNIQUE (tenant_id, idempotency_key)
);
CREATE INDEX messages_due      ON messages (next_attempt_at) WHERE status = 'queued';
CREATE INDEX messages_leased   ON messages (locked_until)    WHERE status = 'sending';
CREATE INDEX messages_provider ON messages (session_id, provider_message_id)
    WHERE provider_message_id IS NOT NULL;

-- One row per call to a node's send endpoint. Outcomes that may have reached WhatsApp count
-- against the session's send budget.
CREATE TABLE message_attempts (
    id          bigserial   PRIMARY KEY,
    message_id  uuid        NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    session_id  uuid        NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    started_at  timestamptz NOT NULL,
    finished_at timestamptz NOT NULL,
    outcome     text        NOT NULL
        CHECK (outcome IN ('sent', 'not_sent', 'rejected', 'ambiguous', 'unknown')),
    http_status integer,
    detail      text
);
CREATE INDEX message_attempts_message ON message_attempts (message_id);
CREATE INDEX message_attempts_budget  ON message_attempts (session_id, started_at)
    WHERE outcome IN ('sent', 'ambiguous', 'unknown');

-- OpenWA webhook deliveries already applied (X-OpenWA-Idempotency-Key), for de-duplication.
CREATE TABLE webhook_events (
    node            text        NOT NULL,
    idempotency_key text        NOT NULL,
    event           text        NOT NULL,
    received_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (node, idempotency_key)
);
CREATE INDEX webhook_events_received ON webhook_events (received_at);
