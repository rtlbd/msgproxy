-- no-transaction
-- Sends of the last minutes across every tenant, by outcome: the Console's overview. See 0007
-- about interrupted builds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS message_attempts_started
    ON message_attempts (started_at);
