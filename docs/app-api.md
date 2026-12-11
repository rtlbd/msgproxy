# msgproxy accounts API (`/app/v1`)

The API the dashboard is built on ([dashboard.md](dashboard.md)): people sign up, log in, and
create and share workspaces. The App in [`web/`](../web) is its front end
([operations.md](operations.md#the-app-web)). A **workspace** is a tenant: the same row the CLI calls a tenant,
with the same plan, keys and messages.

Programs keep using [`/v1`](api.md) with API keys. `/app/v1` is for people in a browser and
authenticates by a login cookie; an API key opens nothing here, and a login cookie opens nothing
in `/v1`.

The routes exist only with `[app] enabled = true` ([operations.md](operations.md#the-dashboard)).
Errors have the shape of the rest of the API: `{"error": {"code": "...", "message": "..."}}`.

## Logins, cookies and CSRF

| | |
|---|---|
| Login cookie | `mp_session`, set by `POST /app/v1/login`: `HttpOnly`, `SameSite=Lax`, `Path=/app`, `Secure` (unless `app.cookie_secure = false`), for `app.session_days` (30). Only its SHA-256 is stored. |
| CSRF | Every `POST`, `PATCH` and `DELETE` with a login must send `X-CSRF-Token`: the `csrf_token` of the login answer or of `GET /app/v1/me`. Without it: `403 csrf`. |
| Origin | A request that changes something and carries an `Origin` header must come from `app.url`, or it is refused with `403 cross_origin`. Serve the dashboard and `/app/v1` from that one origin. |
| No login | `401 not_logged_in`: no cookie, an unknown or expired login, or a disabled account. |

## Limits

Sign-up, login, verification, password reset and change, and resending the verification are
limited per client address: `app.attempts_per_minute` (20) a minute, half of it at once, in each
instance (`429 too_many_attempts`, with `Retry-After`).

Ten wrong passwords in a row lock the account for 15 minutes: during that time even the right
password answers `429 too_many_attempts`. A successful login, or a password reset, starts the
count again.

The e-mails a person can trigger (verification, password reset) go out at most once a minute
per kind.

## Accounts

### `POST /app/v1/signup`

```json
{"email": "ana@example.com", "password": "correct horse battery", "name": "Ana"}
```

`202 {"status": "verification_sent", ...}`, and an e-mail with a link to verify the address.

| Field | Rule |
|---|---|
| `email` | An e-mail address; stored trimmed and in lower case. `422 invalid_email`. |
| `password` | 10 to 128 characters, not the address itself. `422 weak_password`. |
| `name` | Optional, at most 100 characters. |

The answer is the same when the address **already has an account**: whoever signs up cannot
learn which addresses have one. The owner of the address gets an e-mail saying so instead, and
the existing account is not changed. With `app.signup = false`: `403 signup_closed`.

### `POST /app/v1/email/verify`

```json
{"token": "mpt_…"}
```

The token from the link (`{app.url}/verify-email#token=…`; it is after `#`, so the dashboard
reads it in the browser and no server log ever sees it). `200 {"email": "...",
"email_verified": true}`. A token works once, for 48 hours, and only the newest one sent;
otherwise `422 invalid_token`.

### `POST /app/v1/email/resend`

With a login. Sends a new verification link: `202`. `409 already_verified`, or `429` within a
minute of the last one.

### `POST /app/v1/login`

```json
{"email": "ana@example.com", "password": "correct horse battery"}
```

`200` with the `mp_session` cookie:

```json
{
  "user": {"id": "…", "email": "ana@example.com", "name": "Ana", "email_verified": true},
  "csrf_token": "3f1c…"
}
```

| Refusal | When |
|---|---|
| `401 invalid_credentials` | The address has no account, or the password is wrong: the same answer, after the same time. |
| `403 account_disabled` | The right password for a disabled account. |
| `429 too_many_attempts` | The account is locked after failed logins, or the address sent too many requests. |

A person who has not verified their address can log in, see `email_verified: false`, and ask
for a new link; owning or joining a workspace waits for the verification.

With [two-factor login](#two-factor-login) on, the right password does not log in yet. The
answer is `200` without a cookie:

```json
{"two_factor_required": true, "challenge": "mpc_…", "expires_in": 300}
```

### `POST /app/v1/login/two-factor`

```json
{"challenge": "mpc_…", "code": "492039"}
```

The second step: the challenge and the authenticator's code, or one of the recovery codes.
`200` with the cookie, as a login. A challenge lasts 5 minutes and allows 5 codes, then
`422 invalid_challenge` (log in again); a wrong code is `422 invalid_code` and counts as a failed
login towards the account's lock.

### `POST /app/v1/logout`, `POST /app/v1/logout/everywhere`

Ends this login, or every login of the account. `204`, and the cookie is removed.

### `POST /app/v1/password/forgot`

```json
{"email": "ana@example.com"}
```

`202`, whether the address has an account or not. If it has one, it gets a link
(`{app.url}/reset-password#token=…`) that works once, for one hour.

### `POST /app/v1/password/reset`

```json
{"token": "mpt_…", "password": "a brand new password"}
```

`204`. Every login of the account ends (log in again), the lock of failed logins is lifted, and
the address counts as verified (the link reached it). A password that breaks the rules is
refused with `422 weak_password` **before** the link is used up, so it can be tried again.

### `POST /app/v1/password/change`

With a login: `{"current_password": "…", "new_password": "…"}`. `204`; the other logins of the
account end, this one stays. `403 wrong_password`.

### `GET /app/v1/me`, `PATCH /app/v1/me`

`GET`: the person, the login's `csrf_token` and their workspaces (as below). `PATCH {"name":
"Ana B."}` changes the name.

## Two-factor login

An authenticator app (Google Authenticator, 1Password, Authy, …) as a second factor: TOTP, RFC
6238, with SHA-1, 6 digits and 30-second steps. A code is accepted for its step and one step
either side, and never twice. The server needs `secret_key` (or `MSGPROXY_SECRET_KEY`): the
secret is sealed with it. Without one, these routes answer `503 two_factor_unavailable`.

| | |
|---|---|
| `POST /app/v1/two-factor/setup` | `{"password": "…"}`. `200 {"secret": "JBSW…", "otpauth_uri": "otpauth://totp/…", "digits": 6, "period": 30}`: show the URI as a QR code (and the secret for typing). Nothing changes for logins until it is confirmed; a new setup replaces an unconfirmed one. `409 two_factor_enabled` when it is already on. |
| `POST /app/v1/two-factor/enable` | `{"code": "…"}`, from the app just set up. `200 {"recovery_codes": ["abcde-fghij", …]}`: ten codes, shown **this once**, each usable once instead of a code. Every other login of the account ends. `422 invalid_code`; `409 no_setup`. |
| `POST /app/v1/two-factor/recovery-codes` | `{"password": "…", "code": "…"}` (a code or a recovery code). Ten new recovery codes; the old ones stop working. |
| `POST /app/v1/two-factor/disable` | `{"password": "…", "code": "…"}`. `204`. The secret and the recovery codes are deleted. `409 two_factor_disabled`. |

`GET /app/v1/me` shows `user.two_factor_enabled`, and `recovery_codes_left` while it is on.
A password reset does **not** turn it off: whoever reads the mailbox still needs the
authenticator. A person who has lost both the authenticator and the recovery codes needs the
operator.

These routes need a login and are limited per address like the login itself.

## Workspaces

```json
{
  "id": "…",
  "name": "acme-ltd",
  "display_name": "Acme Ltd",
  "plan": "default",
  "role": "owner",
  "created_at": "2026-12-10T09:30:00Z"
}
```

`name` is the slug (the tenant's name in the CLI), `role` is the caller's.

| Role | Can, in this API |
|---|---|
| `owner` | Everything, and transfer ownership. Exactly one per workspace. |
| `admin` | Rename the workspace, invite, change roles, remove members (not the owner) |
| `developer`, `viewer` | Read the workspace and its members; leave it |

Phase 2 gives the roles their meaning for numbers, messages, keys and webhooks
([dashboard.md](dashboard.md#what-the-app-has-v1)).

A workspace the caller is not a member of answers `404`, whether it exists or not.

| | |
|---|---|
| `POST /app/v1/workspaces` | `{"name": "acme-ltd", "display_name": "Acme Ltd"}`: `201`, the caller is the owner, the plan is `app.workspace_plan`. Needs a verified address (`403 email_not_verified`). `name`: 1–63 of `[a-z0-9-]`, starting with a letter or digit (`422 invalid_name`), unique among all tenants (`409 name_taken`). A person owns at most `app.max_owned_workspaces` (3): `403 workspace_limit`. |
| `GET /app/v1/workspaces` | `{"workspaces": [...]}`: every workspace the caller belongs to. |
| `GET /app/v1/workspaces/{id}` | One workspace. |
| `PATCH /app/v1/workspaces/{id}` | `{"display_name": "Acme Limited"}`. Admin. |

## Members

| | |
|---|---|
| `GET /app/v1/workspaces/{id}/members` | `{"members": [{"user_id", "email", "name", "role", "joined_at"}]}` |
| `PATCH /app/v1/workspaces/{id}/members/{user_id}` | `{"role": "admin" \| "developer" \| "viewer"}`. Admin. The owner's role is changed only by a transfer (`403 owner`). `204`. |
| `DELETE /app/v1/workspaces/{id}/members/{user_id}` | Removes a member (admin), or leaves (your own id, any role). The owner can do neither (`403 owner`): transfer first. `204`. |
| `POST /app/v1/workspaces/{id}/owner` | `{"user_id": "…"}`: makes another member the owner. Owner only. The previous owner becomes an admin. `204`. Your own id: `422 invalid_member`. |

A role below the one needed answers `403 role`.

## Invitations

| | |
|---|---|
| `POST /app/v1/workspaces/{id}/invitations` | `{"email": "ben@example.com", "role": "developer"}`. Admin. `201` with the invitation; an e-mail with a link (`{app.url}/invitation#token=mpi_…`) goes to the address. An earlier open invitation to the same address is revoked. `409 already_member`; `422 invalid_role` for `owner`. |
| `GET /app/v1/workspaces/{id}/invitations` | Open invitations (not accepted, revoked or expired). Admin. |
| `DELETE /app/v1/workspaces/{id}/invitations/{invitation_id}` | Revokes one. Admin. `204`. |
| `POST /app/v1/invitations/accept` | `{"token": "mpi_…"}`, with a login whose **verified** address is the one invited (`403 invitation_for_another_address`). `200` with the workspace. An invitation works once, for 7 days (`422 invalid_token`). |

Somebody invited without an account signs up with the invited address, verifies it, logs in and
accepts.

## Audit log

Every change is recorded with the actor type `user` (the user's id and address): `user.signup`,
`user.login` (with `"with"`: `password`, `totp` or `recovery_code`), `user.two_factor_enabled`,
`user.two_factor_disabled`, `user.recovery_codes`, `user.email_verified`, `user.password_reset`, `user.password_changed`,
`user.logout_everywhere`, `workspace.create`, `workspace.update`, `workspace.transfer`,
`member.role`, `member.remove`, `member.leave`, `invitation.create`, `invitation.revoke`,
`invitation.accept`. Those about a workspace appear in its `GET /v1/audit-logs`.
