-- The delivery log of a tenant's webhook endpoint (docs/app-api.md): each request's tenant,
-- so that the log is read by tenant, and the first bytes of the endpoint's answer.
-- Only `tenant_event_deliveries` is altered; deliveries made before this have no tenant and
-- appear on their event's page only.

ALTER TABLE tenant_event_deliveries
    ADD COLUMN tenant_id        uuid,
    -- At most 256 bytes of the answer's body, as text (invalid UTF-8 replaced).
    ADD COLUMN response_excerpt text;
