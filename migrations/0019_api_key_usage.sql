-- API keys created in the dashboard, and when each key was last used (docs/app-api.md).
-- Only `api_keys` is altered. `created_by` names a user but has no foreign key: a foreign key
-- would lock `users` too, and a user who is gone only makes the key's creator unknown.

ALTER TABLE api_keys
    -- The dashboard user who created the key; NULL for keys made at the CLI.
    ADD COLUMN created_by   uuid,
    -- When a request last authenticated with the key. Written at most once a minute per key,
    -- outside the request, so it lags by up to a minute.
    ADD COLUMN last_used_at timestamptz;
