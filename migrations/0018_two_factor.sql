-- Two-factor login (TOTP) for the dashboard's accounts. Columns on `users`, and two new tables.

ALTER TABLE users
    -- The secret of an authenticator app in use, sealed under MSGPROXY_SECRET_KEY (src/secrets.rs,
    -- context `user:<id>:totp`), and when it was turned on. Both NULL: no second factor.
    ADD COLUMN totp_secret_sealed  bytea,
    ADD COLUMN totp_enabled_at     timestamptz,
    -- A secret being set up: shown to the person, not yet confirmed with a code.
    ADD COLUMN totp_pending_sealed bytea,
    -- The last 30-second step whose code was accepted. A code is never accepted twice.
    ADD COLUMN totp_last_step      bigint;

-- Single-use codes for when the authenticator is lost, by their SHA-256.
CREATE TABLE recovery_codes (
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    code_hash  bytea       NOT NULL,
    created_at timestamptz NOT NULL,
    used_at    timestamptz,
    PRIMARY KEY (user_id, code_hash)
);

-- A login whose password was right and that waits for the second factor. Its token, by
-- SHA-256, is all the browser holds until then; it lasts minutes and allows a few codes.
CREATE TABLE login_challenges (
    token_hash bytea       PRIMARY KEY,
    user_id    uuid        NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    created_at timestamptz NOT NULL,
    expires_at timestamptz NOT NULL,
    attempts   integer     NOT NULL DEFAULT 0
);
CREATE INDEX login_challenges_user    ON login_challenges (user_id);
CREATE INDEX login_challenges_expires ON login_challenges (expires_at);
