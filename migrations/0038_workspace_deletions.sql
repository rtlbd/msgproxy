-- Data (phase 5): deleting a workspace. Its owner (or an operator) asks; it stops sending at
-- once (`tenants.status` = 'deleting', its numbers given up) and its data is removed after a
-- grace period by the purge job (`src/data.rs`), unless the deletion is cancelled first.
-- Invoices, payments and refunds are kept for the law: the purge leaves the tenant's row as a
-- stub (`deleted`, no name, no members) that holds only them.
--
-- One existing table (`tenants`) is altered; `workspace_deletions` is new. The new check
-- allows more than the old one, so it is added NOT VALID (no table read), as 0017 did.
ALTER TABLE tenants
    DROP CONSTRAINT tenants_status_check,
    ADD CONSTRAINT tenants_status_check
        CHECK (status IN ('active', 'suspended', 'deleting', 'deleted')) NOT VALID;

CREATE TABLE workspace_deletions (
    tenant_id      uuid        PRIMARY KEY REFERENCES tenants (id) ON DELETE CASCADE,
    requested_at   timestamptz NOT NULL,
    -- Who asked: as the audit log names actors ('user', 'operator').
    requested_by_type text     NOT NULL,
    requested_by_id   text,
    requested_by_name text,
    -- The tenant's standing before, given back if the deletion is cancelled.
    status_before  text        NOT NULL CHECK (status_before IN ('active', 'suspended')),
    status_reason_before text,
    -- The data is removed from then on; until then the deletion can be cancelled.
    purge_at       timestamptz NOT NULL,
    -- When the purge started (it runs in batches, possibly over several runs).
    purge_started_at timestamptz
);
CREATE INDEX workspace_deletions_purge ON workspace_deletions (purge_at);
