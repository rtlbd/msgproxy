-- Duplicate suppression for requests without an Idempotency-Key (`limits.dedupe_window_secs`).
-- The latest accepted message per tenant and request hash; a second identical request inside
-- the window gets that message back instead of a new one.
CREATE TABLE recent_requests (
    tenant_id    uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    request_hash bytea       NOT NULL,
    message_id   uuid        NOT NULL REFERENCES messages (id) ON DELETE CASCADE,
    created_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, request_hash)
);
CREATE INDEX recent_requests_created ON recent_requests (created_at);
