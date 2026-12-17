-- A backup asked for in the Console ("Back up now"). msgproxy cannot run the backup itself
-- (the backup service holds the bucket's keys and the data directory): it writes the request,
-- and the backup service, which looks every 30 seconds, takes it, runs a backup and writes how
-- it went. One request is open at a time. New table; rows older than 90 days are deleted by
-- the backup service.
CREATE TABLE backup_requests (
    id                bigserial   PRIMARY KEY,
    requested_at      timestamptz NOT NULL,
    -- The operator, as the audit log names actors.
    requested_by_id   text,
    requested_by_name text,
    -- When the backup service took it, and when the backup ended.
    started_at        timestamptz,
    finished_at       timestamptz,
    ok                boolean,
    run_id            bigint      REFERENCES backup_runs (id) ON DELETE SET NULL,
    -- Why it ended without a backup (never taken, the service restarted).
    detail            text
);
CREATE UNIQUE INDEX backup_requests_one_open ON backup_requests ((true)) WHERE finished_at IS NULL;
