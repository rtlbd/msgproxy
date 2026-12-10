-- Accounts for the dashboard (docs/dashboard.md): people who log in, their login sessions,
-- the workspaces (tenants) they belong to, invitations, and the e-mail they are sent.
-- Only new tables, and one nullable column on `tenants`.

-- A person. `email` is stored trimmed and in lower case, and is unique.
CREATE TABLE users (
    id                  uuid        PRIMARY KEY,
    email               text        NOT NULL UNIQUE CHECK (email = lower(email)),
    -- When the person proved they receive mail at `email`. NULL: not yet.
    email_verified_at   timestamptz,
    -- Argon2id, in the PHC string format.
    password_hash       text        NOT NULL,
    name                text        NOT NULL DEFAULT '',
    -- Failed logins in a row, and the time before which a login is refused.
    failed_logins       integer     NOT NULL DEFAULT 0,
    locked_until        timestamptz,
    -- Set: the person cannot log in, and every session of theirs is refused.
    disabled_at         timestamptz,
    created_at          timestamptz NOT NULL,
    password_changed_at timestamptz NOT NULL
);

-- A login: the cookie's token, by its SHA-256, and the token a browser sends back in
-- `X-CSRF-Token` with every change.
CREATE TABLE user_sessions (
    id           uuid        PRIMARY KEY,
    user_id      uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    token_hash   bytea       NOT NULL UNIQUE,
    csrf_token   text        NOT NULL,
    created_at   timestamptz NOT NULL,
    last_seen_at timestamptz NOT NULL,
    expires_at   timestamptz NOT NULL,
    ip           text,
    user_agent   text
);
CREATE INDEX user_sessions_user    ON user_sessions (user_id);
CREATE INDEX user_sessions_expires ON user_sessions (expires_at);

-- Single-use tokens sent by e-mail, by their SHA-256. `email` is the address the token was sent
-- to: a token proves that address only while it is still the user's.
CREATE TABLE email_tokens (
    token_hash bytea       PRIMARY KEY,
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       text        NOT NULL CHECK (kind IN ('verify_email', 'reset_password')),
    email      text        NOT NULL,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    used_at    timestamptz
);
CREATE INDEX email_tokens_user    ON email_tokens (user_id, kind, created_at DESC);
CREATE INDEX email_tokens_expires ON email_tokens (expires_at);

-- Who belongs to which workspace (tenant), and as what. Exactly one owner per workspace.
CREATE TABLE memberships (
    tenant_id  uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    role       text        NOT NULL CHECK (role IN ('owner', 'admin', 'developer', 'viewer')),
    created_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, user_id)
);
CREATE INDEX memberships_user ON memberships (user_id);
CREATE UNIQUE INDEX memberships_one_owner ON memberships (tenant_id) WHERE role = 'owner';

-- An invitation to a workspace, by e-mail. At most one open invitation per address and
-- workspace; an older one is revoked when a new one is sent.
CREATE TABLE invitations (
    id          uuid        PRIMARY KEY,
    tenant_id   uuid        NOT NULL REFERENCES tenants (id) ON DELETE CASCADE,
    email       text        NOT NULL CHECK (email = lower(email)),
    role        text        NOT NULL CHECK (role IN ('admin', 'developer', 'viewer')),
    token_hash  bytea       NOT NULL UNIQUE,
    invited_by  uuid        REFERENCES users (id) ON DELETE SET NULL,
    created_at  timestamptz NOT NULL,
    expires_at  timestamptz NOT NULL,
    accepted_at timestamptz,
    accepted_by uuid        REFERENCES users (id) ON DELETE SET NULL,
    revoked_at  timestamptz
);
CREATE UNIQUE INDEX invitations_open ON invitations (tenant_id, email)
    WHERE accepted_at IS NULL AND revoked_at IS NULL;

-- E-mail to send: the outbox. `body` holds links with single-use tokens, so it is cleared as
-- soon as the message is sent or given up.
CREATE TABLE outbound_emails (
    id              bigserial   PRIMARY KEY,
    to_address      text        NOT NULL,
    subject         text        NOT NULL,
    body            text,
    status          text        NOT NULL DEFAULT 'pending'
                                CHECK (status IN ('pending', 'sent', 'failed')),
    attempts        integer     NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL,
    leased_until    timestamptz,
    created_at      timestamptz NOT NULL,
    sent_at         timestamptz,
    last_error      text
);
CREATE INDEX outbound_emails_due ON outbound_emails (next_attempt_at) WHERE status = 'pending';
CREATE INDEX outbound_emails_created ON outbound_emails (created_at);

-- A workspace's name as people read it. `tenants.name` stays the slug.
ALTER TABLE tenants ADD COLUMN display_name text;
