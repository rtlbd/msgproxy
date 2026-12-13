-- no-transaction
-- A tenant's inbound messages whose text is still there, oldest first: what the retention job
-- reads. See 0007 about interrupted builds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS tenant_events_retention
    ON tenant_events (tenant_id, created_at)
    WHERE type = 'message.received' AND redacted_at IS NULL;
