-- Messages per tenant, UTC day of acceptance and current status, for the dashboard's charts
-- and counts, so that they never scan `messages`. Kept up to date by a periodic job
-- (`src/stats.rs`) that recounts the most recent days; nothing on the send path writes it.

CREATE TABLE message_stats_daily (
    tenant_id  uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    day        date        NOT NULL,
    status     text        NOT NULL
        CHECK (status IN ('queued', 'sending', 'sent', 'delivered', 'read', 'failed', 'unknown')),
    messages   bigint      NOT NULL CHECK (messages >= 0),
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, day, status)
);
