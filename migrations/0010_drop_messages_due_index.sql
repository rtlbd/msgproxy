-- no-transaction
-- Superseded by messages_tenant_due (0007). While both existed the planner could pick this one
-- for a per-tenant lookup and walk every tenant's queue to find one tenant's rows.
DROP INDEX CONCURRENTLY IF EXISTS messages_due;
