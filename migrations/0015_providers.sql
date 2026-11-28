-- Providers: a node is a wa-gateway (OpenWA) host, or a WhatsApp Business Account on Meta's
-- official Cloud API whose phone numbers are its sessions.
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

-- The provider's own rating of a number's standing, where it has one (meta-cloud: the quality
-- rating GREEN / YELLOW / RED, in lower case).
ALTER TABLE sessions ADD COLUMN quality text;

-- A message is a text (`body`) or a message template (`template`: name, language and
-- components as the provider takes them). Adding a nullable column rewrites nothing.
ALTER TABLE messages ADD COLUMN template jsonb;
