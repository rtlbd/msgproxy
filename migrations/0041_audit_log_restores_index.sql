-- no-transaction
-- The newest restore (`database.after_restore`) and its review (`database.restore_reviewed`):
-- read by the Console's Overview and Backups page and by /metrics on every request. Without it
-- they would read the whole audit log, backwards, when there was none. See 0007 about
-- interrupted builds.
CREATE INDEX CONCURRENTLY IF NOT EXISTS audit_log_restores
    ON audit_log (id DESC)
    WHERE action IN ('database.after_restore', 'database.restore_reviewed');
