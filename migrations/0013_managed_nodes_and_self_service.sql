-- Nodes defined at runtime (msgproxy node add), node capacity, and sessions tenants create.

ALTER TABLE nodes
    -- A node defined here rather than in the configuration file. Its API key and webhook
    -- secret are stored sealed (AES-256-GCM under MSGPROXY_SECRET_KEY), never in the clear.
    ADD COLUMN managed               boolean NOT NULL DEFAULT false,
    ADD COLUMN base_url              text,
    ADD COLUMN api_key_sealed        bytea,
    ADD COLUMN webhook_secret_sealed bytea,
    ADD COLUMN timeout_secs          integer CHECK (timeout_secs > 0),
    -- Sessions the node should hold at most; NULL: no limit known. Placement respects it.
    ADD COLUMN max_sessions          integer CHECK (max_sessions > 0),
    -- false: nothing is sent through the node and nothing new is placed on it (draining).
    -- Applies to nodes from the configuration file too.
    ADD COLUMN enabled               boolean NOT NULL DEFAULT true,
    ADD CONSTRAINT nodes_managed_complete CHECK (
        NOT managed OR (base_url IS NOT NULL AND api_key_sealed IS NOT NULL
                        AND webhook_secret_sealed IS NOT NULL AND timeout_secs IS NOT NULL));

-- Sessions a tenant on the plan may have, counting those it created itself and those an
-- operator assigned. 0: tenants cannot create sessions (the default, and what every existing
-- plan gets); NULL: no limit.
ALTER TABLE plans ADD COLUMN max_sessions integer DEFAULT 0 CHECK (max_sessions >= 0);

-- Created by the tenant through the API: the tenant may link, restart and delete it. A session
-- an operator assigned stays the operator's to manage.
ALTER TABLE sessions ADD COLUMN self_service boolean NOT NULL DEFAULT false;
