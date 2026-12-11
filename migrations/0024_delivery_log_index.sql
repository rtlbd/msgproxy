-- no-transaction
-- The delivery log of one tenant, newest first.
CREATE INDEX CONCURRENTLY IF NOT EXISTS tenant_event_deliveries_tenant
    ON tenant_event_deliveries (tenant_id, id DESC) WHERE tenant_id IS NOT NULL;
