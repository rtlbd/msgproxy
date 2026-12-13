-- no-transaction
-- A tenant's messages newest first: the dashboard's message log and its date filters, and the
-- per-day recount of message_stats_daily. See 0007 about interrupted builds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS messages_tenant_created
    ON messages (tenant_id, created_at DESC, id DESC);
