-- Audit log: who did what, when, from where. Append-only: nothing updates a row.

CREATE TABLE audit_log (
    id          bigserial   PRIMARY KEY,
    at          timestamptz NOT NULL,
    -- The tenant the action concerns. NULL for actions on shared things (plans, nodes).
    tenant_id   uuid        REFERENCES tenants (id) ON DELETE CASCADE,
    -- 'api_key': a client, `actor_id` is the key's id and `actor_name` its prefix.
    -- 'operator': the CLI, `actor_name` is the operating-system user.
    -- 'system': msgproxy itself, `actor_name` is the component.
    actor_type  text        NOT NULL CHECK (actor_type IN ('api_key', 'operator', 'system')),
    actor_id    text,
    actor_name  text,
    action      text        NOT NULL,
    target_type text,
    target_id   text,
    detail      jsonb       NOT NULL DEFAULT '{}',
    ip          text,
    request_id  text
);
CREATE INDEX audit_log_tenant ON audit_log (tenant_id, id DESC);
CREATE INDEX audit_log_at     ON audit_log (at);
