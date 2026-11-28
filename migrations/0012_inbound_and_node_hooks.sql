-- Inbound messages forwarded to tenants, and msgproxy's webhook registered on node sessions.

-- Inbound messages already forwarded, so that one message is forwarded once however often the
-- node delivers it (a retry, or two webhooks registered on one session). Pruned after a week.
CREATE TABLE inbound_seen (
    session_id          uuid        NOT NULL REFERENCES sessions (id) ON DELETE CASCADE,
    provider_message_id text        NOT NULL,
    received_at         timestamptz NOT NULL,
    PRIMARY KEY (session_id, provider_message_id)
);
CREATE INDEX inbound_seen_received ON inbound_seen (received_at);

ALTER TABLE sessions
    -- The id, on the node, of msgproxy's webhook for this session.
    ADD COLUMN hook_id          text,
    -- What was registered (a hash of URL, events and secret): differs from what msgproxy wants
    -- when the configuration changed, which makes it register again.
    ADD COLUMN hook_fingerprint text,
    -- When the registration was last found, or put, in order on the node.
    ADD COLUMN hook_checked_at  timestamptz,
    -- No registration attempt before this instant (a retry delay, or another instance at work).
    ADD COLUMN hook_next_at     timestamptz,
    ADD COLUMN hook_error       text;
