-- Backups (docs/operations.md, "Backups and restore"): what the backup service
-- (ops/backup/msgproxy-backup) reports, for the Console's Backups page and /metrics. The
-- service writes these rows itself, best effort; msgproxy only reads them. Both tables are
-- new.

-- Each job of the backup service: the daily backup (a base backup, a dump and the retention)
-- and the test restore. Rows older than 90 days are deleted by the service.
CREATE TABLE backup_runs (
    id          bigserial   PRIMARY KEY,
    kind        text        NOT NULL CHECK (kind IN ('backup', 'verify')),
    started_at  timestamptz NOT NULL,
    finished_at timestamptz NOT NULL,
    ok          boolean     NOT NULL,
    -- The PostgreSQL cluster backed up (its system identifier): a restored dump starts a new one.
    cluster     text,
    -- The base backup's and the dump's names in the bucket.
    base_name   text,
    dump_name   text,
    -- The dump's size, in bytes.
    dump_bytes  bigint,
    -- What failed, or what the test restore found.
    detail      text
);
CREATE INDEX backup_runs_kind ON backup_runs (kind, finished_at DESC);

-- The backup service as it last described itself: one row. `started_at` is written when the
-- service starts; `check_*` when the result of its check (every 5 minutes) changes.
CREATE TABLE backup_service (
    id              boolean     PRIMARY KEY DEFAULT true CHECK (id),
    started_at      timestamptz NOT NULL,
    -- Empty when the service runs without a bucket (backups are off).
    bucket          text        NOT NULL,
    keep_days       integer     NOT NULL,
    -- The daily backup's time, HH:MM in UTC.
    backup_at       text        NOT NULL,
    -- The weekday of the test restore, 1 = Monday ... 7 = Sunday.
    verify_day      integer     NOT NULL,
    -- Whether the service holds the private key and so restores a test copy itself.
    verify_possible boolean     NOT NULL,
    heartbeat       boolean     NOT NULL,
    check_ok        boolean,
    check_detail    text,
    check_at        timestamptz
);
