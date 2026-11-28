-- Providers: a node is a wa-gateway (OpenWA) host, or a WhatsApp Business Account on Meta's
-- official Cloud API whose phone numbers are its sessions.
--
-- One table per migration from here on: a migration that takes its locks on several tables
-- in another order than the queries of a running instance do can be chosen as the victim of
-- a deadlock.
ALTER TABLE nodes
    ADD COLUMN provider text NOT NULL DEFAULT 'openwa'
        CHECK (provider IN ('openwa', 'meta-cloud')),
    -- meta-cloud: the WhatsApp Business Account id, the Graph API version (NULL: the
    -- configured default) and the sealed token Meta's webhook verification is checked against.
    ADD COLUMN account_id          text,
    ADD COLUMN api_version         text,
    ADD COLUMN verify_token_sealed bytea,
    -- When an instance last set out to read this node's sessions. Instances share one reading
    -- per interval of a node whose API limits how often it may be asked (meta-cloud).
    ADD COLUMN poll_claimed_at     timestamptz;
