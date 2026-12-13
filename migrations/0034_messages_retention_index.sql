-- no-transaction
-- A tenant's finished messages whose text is still there, oldest first: what the retention
-- job reads. It holds only messages the job has still to look at, so a run reads what it
-- clears and nothing it cleared before. See 0007 about interrupted builds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS messages_retention
    ON messages (tenant_id, created_at)
    WHERE redacted_at IS NULL AND status IN ('sent', 'delivered', 'read', 'failed', 'unknown');
