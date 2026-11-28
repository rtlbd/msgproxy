-- no-transaction
-- Per-tenant queue order, for the fair claim and the queue cap. Built without blocking writes;
-- one statement per file, because CONCURRENTLY cannot run inside a transaction. If the build is
-- interrupted it leaves an INVALID index: drop it (DROP INDEX CONCURRENTLY messages_tenant_due)
-- and start msgproxy again. `msgproxy serve` warns about invalid indexes at start.
CREATE INDEX CONCURRENTLY IF NOT EXISTS messages_tenant_due
    ON messages (tenant_id, next_attempt_at, id) WHERE status = 'queued';
