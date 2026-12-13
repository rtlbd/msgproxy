-- Data (phase 5): a workspace's export of its messages, events and audit log, built in the
-- background (`src/exports.rs`) and downloaded by its owner or an admin. Only a new table.
CREATE TABLE exports (
    id            uuid        PRIMARY KEY,
    tenant_id     uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    -- Who asked for it. No foreign key: a user who is gone only makes it unknown.
    requested_by  uuid,
    requested_email text,
    status        text        NOT NULL
        CHECK (status IN ('queued', 'running', 'ready', 'failed', 'expired')),
    -- The worker building it; `lease_id` fences its writes, as a dispatcher's lease does.
    locked_until  timestamptz,
    lease_id      uuid,
    attempts      integer     NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    -- The file: gzip-compressed JSON lines, in `data` or, with `data.export_dir`, in a file
    -- of that directory named by `path`.
    data          bytea,
    path          text,
    size_bytes    bigint,
    -- Rows written, per kind: {"messages": n, "events": n, "audit": n}.
    counts        jsonb       NOT NULL DEFAULT '{}',
    error         text,
    created_at    timestamptz NOT NULL,
    started_at    timestamptz,
    finished_at   timestamptz,
    -- The download works until then; after it the file is deleted.
    expires_at    timestamptz,
    downloads     integer     NOT NULL DEFAULT 0 CHECK (downloads >= 0)
);
CREATE INDEX exports_tenant ON exports (tenant_id, created_at DESC);
-- What the export worker takes: queued ones, and running ones whose worker is gone.
CREATE INDEX exports_waiting ON exports (created_at) WHERE status IN ('queued', 'running');
-- What the expiry deletes.
CREATE INDEX exports_expiring ON exports (expires_at) WHERE status = 'ready';
-- One export at a time per workspace.
CREATE UNIQUE INDEX exports_one_waiting ON exports (tenant_id) WHERE status IN ('queued', 'running');
