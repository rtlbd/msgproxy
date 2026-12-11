-- When the retention job cleared the texts of an inbound message's event (`message.received`).
-- Only `tenant_events` is altered.
ALTER TABLE tenant_events ADD COLUMN redacted_at timestamptz;
