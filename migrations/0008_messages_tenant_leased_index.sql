-- no-transaction
-- Per-tenant leases, for the fair claim and the queue cap. See 0007 about interrupted builds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS messages_tenant_leased
    ON messages (tenant_id, locked_until) WHERE status = 'sending';
