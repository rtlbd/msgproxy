-- Creating and deleting a tenant's session survives a lost answer.
--
-- session_provisions: one row per creation in flight, committed before the node is asked. When
-- the node's answer never arrives (a timeout, a crash, a dropped connection) the row stays
-- behind; the poller then finds the session on the node by its name and deletes it there.
-- `abandoned_at` marks a row that nobody will finish any more.
CREATE TABLE session_provisions (
    id           uuid PRIMARY KEY,
    tenant_id    uuid NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    node         text NOT NULL,
    pool         text NOT NULL,
    -- The session's name on the node (`mp-<id>`): how it is found again without its node id.
    remote_name  text NOT NULL,
    created_at   timestamptz NOT NULL,
    abandoned_at timestamptz
);
CREATE INDEX session_provisions_node ON session_provisions (node);
CREATE INDEX session_provisions_tenant ON session_provisions (tenant_id);

-- A session its tenant deleted on an instance that could not reach the session's node: the
-- poller of an instance that can deletes it on the node. (`sessions` is small: no CONCURRENTLY.)
ALTER TABLE sessions ADD COLUMN delete_requested_at timestamptz;
CREATE INDEX sessions_delete_requested ON sessions (node) WHERE delete_requested_at IS NOT NULL;
