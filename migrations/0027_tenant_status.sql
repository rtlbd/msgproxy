-- A tenant's standing: `active`, or `suspended` by an operator (sends refused with 402, reads
-- still work). Billing (phase 4) adds its own states (trialing, past_due) by replacing the
-- check, as 0017 did for the audit log's actor types.
ALTER TABLE tenants
    ADD COLUMN status            text NOT NULL DEFAULT 'active'
        CONSTRAINT tenants_status_check CHECK (status IN ('active', 'suspended')),
    -- When `status` last changed, and the operator's reason for it.
    ADD COLUMN status_changed_at timestamptz,
    ADD COLUMN status_reason     text;
