-- no-transaction
-- A tenant's messages to one recipient, newest first: the message log's recipient filter.
CREATE INDEX CONCURRENTLY IF NOT EXISTS messages_tenant_recipient
    ON messages (tenant_id, recipient, created_at DESC, id DESC);
