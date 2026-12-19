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

### `POST /app/v1/me/delete`

Deletes the person's account, at once:
`{"confirm": "ana@example.com", "password": "…", "code": "123456"}` (`code`, a code or a
recovery code, only with two-factor login on). `204`, and the login cookie is cleared: every
login of the account ends, and they leave every workspace they are in (`member.leave` in each
workspace's log, with `"account_deleted": true`; `user.delete` in no workspace's). Audit
records keep the actor's id and address as they were.

`422 confirmation` (`confirm` is not their address), `403 wrong_password`, `422 invalid_code`,
`409 owns_workspaces` (they still own a workspace, one being deleted included: transfer it or
wait for its purge), `409 operator` (an operator's account is not deleted here: revoke the
operator role at the CLI first). Limited per address like the login.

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

`name` is the slug (the tenant's name in the CLI), `role` is the caller's. `status` is
`active`, `suspended` or `deleting` (see [Data](#data)), and `purge_at` is when a workspace
being deleted loses its data (`null` otherwise). With billing on,
`billing` is the workspace's subscription, for a banner on every page:
`{"status": "trialing", "trial_ends_at": "…", "paid_until": null}` (`null` for a workspace that
is not billed).

| Role | Can, in this API |
|---|---|
| `owner` | Everything, and transfer ownership. Exactly one per workspace. |
| `admin` | Rename the workspace, invite, change roles, remove members (not the owner) |
| `developer` | Everything a viewer can; API keys, the webhook endpoint and its events, test messages, the audit log |
| `viewer` | Read the workspace, its members, overview, numbers, message log (without texts), inbound messages (without texts) and usage; leave it |

Only admins and the owner see message texts (outbound and inbound, the text of a message an
inbound one quotes, and the parameters of templates); the others see a text's length and its
first 20 characters. This is what the dashboard shows, not a boundary against developers: a
developer can create an API key and read an inbound message's event with `GET /v1/events/{id}`,
or point the webhook endpoint at a server of their own, and so read inbound texts. Give the
developer role only to people who may read them.

A workspace the caller is not a member of answers `404`, whether it exists or not.

| | |
|---|---|
| `POST /app/v1/workspaces` | `{"name": "acme-ltd", "display_name": "Acme Ltd"}`: `201`, the caller is the owner, the plan is `app.workspace_plan`. Needs a verified address (`403 email_not_verified`). `name`: 1–63 of `[a-z0-9-]`, starting with a letter or digit (`422 invalid_name`), unique among all tenants (`409 name_taken`). A person owns at most `app.max_owned_workspaces` (3): `403 workspace_limit`. With `[billing] enabled`, the workspace starts a trial of `billing.trial_days` (14) on that plan, in the same transaction ([Billing](#billing)). |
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

## Workspace pages

Everything under `/app/v1/workspaces/{id}/` below needs a login, membership of `{id}`
(`404` otherwise, whether it exists or not) and the role in the table (`403 role` below it).
The tenant of every query is the one of the membership; an id of something in another
workspace answers `404` as if it did not exist. Changes are recorded in the audit log in their
own transaction, with the person as the actor (type `user`). Answers have the shapes of
[`/v1`](api.md) where a `/v1` route exists, with a few fields added.

| Route | Role | |
|---|---|---|
| `GET …/overview` | viewer | See [Overview](#overview) |
| `GET …/usage` | viewer | As `GET /v1/usage` |
| `GET …/sessions` | viewer | `{"sessions": [...], "pools": [...], "limit": {"used", "limit"}, "can_manage"}`. Each number as in `GET /v1/sessions`, with `explanations` (`[{"code", "text"}]`: each reason, and a low quality rating, in words) and `needs_attention` |
| `POST …/sessions` | admin | As `POST /v1/sessions` (`{"pool"}`): `201` with the number. The plan's `max_sessions` decides how many (`429 session_limit`) |
| `GET …/sessions/{session_id}` | viewer | One number |
| `POST …/sessions/{session_id}/start` | admin | As `POST /v1/sessions/{id}/start` |
| `GET …/sessions/{session_id}/qr` | admin | As `GET /v1/sessions/{id}/qr`: it links a phone, so it is as much a change as the pairing code |
| `POST …/sessions/{session_id}/pairing-code` | admin | As `POST /v1/sessions/{id}/pairing-code` |
| `DELETE …/sessions/{session_id}` | admin | As `DELETE /v1/sessions/{id}`: `204` |
| `GET …/messages` | viewer | The message log, see [Messages](#messages) |
| `POST …/messages` | developer | A test message: see [Test messages](#test-messages) |
| `GET …/messages/export` | viewer | The log as CSV |
| `GET …/messages/{message_id}` | viewer | A message's page |
| `GET …/inbound` | viewer | Messages people wrote to the workspace's numbers |
| `GET …/keys` | developer | `{"keys": [{"id", "name", "prefix", "created_at", "created_by": {"id", "email"} \| null, "last_used_at"}]}`: the keys not revoked |
| `POST …/keys` | developer | `{"name": "Shop backend"}`: `201` with the key and, this once, `"key": "mpk_…"`. `422 invalid_name` when empty |
| `DELETE …/keys/{key_id}` | developer | Revokes it at once: `204` |
| `GET …/webhook` | developer | `{"endpoint": … \| null, "state", "event_types": [...]}`; `endpoint` as `GET /v1/webhook` |
| `PUT …/webhook` | developer | As `PUT /v1/webhook`: `201` with the secret when it is new |
| `DELETE …/webhook` | developer | As `DELETE /v1/webhook` |
| `POST …/webhook/secret` | developer | As `POST /v1/webhook/secret`: the new secret, shown once |
| `POST …/webhook/test` | developer | Sends a signed `webhook.test` event now: see [Webhook](#webhook) |
| `GET …/webhook/deliveries` | developer | The delivery log: `?success=true\|false`, `?before={id}`, `?limit=` |
| `GET …/events` | developer | As `GET /v1/events` |
| `GET …/events/{event_id}` | developer | As `GET /v1/events/{id}`, with `log`: every request, with `duration_ms` and `response_excerpt` |
| `POST …/events/{event_id}/replay` | developer | As `POST /v1/events/{id}/replay` |
| `POST …/events/replay` | developer | As `POST /v1/events/replay`, e.g. `{"since": "2026-12-10T00:00:00Z"}`: all that failed since then |
| `GET …/audit-logs` | developer | As `GET /v1/audit-logs`, people's actions included; `?action=`, `?actor_type=api_key\|user\|operator\|system`, `?actor_id=`, `?before=`, `?limit=` |

States of an endpoint (`state`): `none`, `disabled`, `paused` (after failures, until
`paused_until`), `failing` (the last request failed) and `healthy`.

### Overview

```json
{
  "today": { "accepted": 120, "by_status": { "queued": 0, "sending": 0, "sent": 3, "delivered": 90, "read": 25, "failed": 2, "unknown": 0 } },
  "month": { "accepted": 3400, "by_status": { … } },
  "usage": { … as GET /v1/usage … },
  "numbers": { "total": 3, "ready": 2, "attention": [ { … a number, as GET …/sessions … } ] },
  "webhook": { "state": "healthy", "url": "…", "consecutive_failures": 0, "paused_until": null, "last_error": null, "last_success_at": "…" },
  "chart": { "from": "2026-11-12", "to": "2026-12-11", "days": [ { "day": "2026-11-12", "total": 130, "by_status": { … } } ] },
  "stats_updated_at": "2026-12-11T09:00:12Z",
  "stats_interval_secs": 60
}
```

`accepted` is exact (`tenant_usage`). `by_status` and `chart` (30 UTC days, today last, every
day present) come from the daily rollup and are as old as `stats_updated_at`, at most about
`stats_interval_secs` ([operations.md](operations.md#the-dashboards-daily-counts)); they count
messages by the day they were accepted and their status now. A number needs attention when it
cannot send for a reason that does not pass on its own (not a cooldown or a used-up budget), or
its quality rating is yellow or red.

### Messages

`GET …/messages` answers `{"messages": [...], "next_before": id | null}`, newest first. Each
message is as `GET /v1/messages/{id}`, with `text_length` and `text_preview` (the first 20
characters). Filters, all optional: `recipient` (a phone number, any format), `status`,
`session` (the number of the latest attempt), `since` and `until` (RFC 3339, of the
acceptance), `idempotency_key`, `id`; `before` (the `next_before` of the previous page) and
`limit` (1–100, default 50). `422 invalid_query` for a filter that is not valid.

`GET …/messages/export` takes the same filters and answers `text/csv` (`id, created_at,
status, to, number, pool, attempts, idempotency_key, template, error, sent_at, text_length,
text`), newest first, at most `app.export_max_rows` rows (header `X-Export-Limit`). It is
streamed a page at a time. The `text` column is filled for admins and the owner only. A field a
spreadsheet would take for a formula starts with `'`. Every export is recorded
(`messages.export`, with its filters, never the texts).

`GET …/messages/{message_id}` answers:

| Field | |
|---|---|
| `message` | As `GET /v1/messages/{id}` |
| `text` | The text, for admins and the owner (`text_visible`); otherwise `null` |
| `text_length`, `text_preview` | For everyone |
| `template` | `{"name", "language", "components"}`; `components` (its parameters) for admins only |
| `requested_session`, `pinned`, `next_attempt_at` | How it is routed |
| `queued_by` | `{"type": "api_key", "prefix"}` or `{"type": "dashboard"}` |
| `attempts` | Every send to a node: `session`, `started_at`, `finished_at`, `duration_ms`, `outcome`, `http_status`, `detail` |
| `timeline` | `[{"status", "at", "note"}]`: accepted (`queued`), each attempt (`sending`), `sent`, the receipts and the end, oldest first. Put together from the message, its attempts and its events; a status no event reports is dated by the message's last change |
| `events` | Its webhook events, oldest first, each with its delivery `log` |

### Test messages

`POST …/messages` takes the body of `POST /v1/messages` and an optional `Idempotency-Key`,
and goes the same way: the same checks, the plan's rate limit, quotas and queue cap, the same
answers (`202`, or `200` with `Idempotent-Replayed: true`), and the same delivery. The
message counts as any other. It is recorded as `message.create` with the person as the actor;
the message has no API key (`queued_by` is `dashboard`). A suspended workspace's test sends answer
`402 payment_required`, as its API calls do ([console-api.md](console-api.md#suspended-tenants));
its pages still read.

### Inbound messages

msgproxy keeps no separate store of inbound messages: they are the `message.received` events
of the webhook endpoint. `GET …/inbound` lists those (`{"messages": [...], "next_before",
"receiving"}`, newest first, `?before={event_id}`, `?limit=`): `from`, `chat_id`,
`sender_name`, `type`, `sent_at`, `media`, `session`, the event's `delivery` status, and
`text` (admins and the owner), `text_length` and `text_preview`. So there are some only while
the workspace has an endpoint that takes `message.received` (`receiving`), and for
`webhooks.retention_days`.

### Webhook

`POST …/webhook/test` sends one request to the endpoint now, whether it is enabled or paused:
a `webhook.test` event (`{"id", "type": "webhook.test", "created_at", "data": {"test": true}}`),
signed like every event. It is not stored and never retried. The answer:
`{"success", "http_status", "error", "response_excerpt", "duration_ms", "event_id"}`
(`404` without an endpoint). Recorded as `webhook.test`.

The delivery log (`GET …/webhook/deliveries`) lists every request to the endpoint, newest
first: `id`, `event_id`, `type`, `message_id`, `attempt`, `replay`, `success`, `http_status`,
`error`, `response_excerpt` (the first 256 bytes of the answer), `started_at`, `duration_ms`.

## Billing

Only with `[billing] enabled = true` ([operations.md](operations.md#billing)). A workspace made
in the App while billing is on has a **subscription**; others (made with the CLI, or before
billing) are not billed: their plan is the operator's, and the routes that change billing answer
`409 not_billed`.

Every route below is the owner's: another member gets `403 role`, a non-member `404`. Amounts
are integers in the currency's minor unit (poisha, cents): `115000` is BDT 1,150.00. Times are
RFC 3339.

| Status | Means | Sends |
|---|---|---|
| `trialing` | The trial runs until `trial_ends_at`. | Yes |
| `active` | Paid until `current_period_end`. | Yes |
| `past_due` | A trial or period ended unpaid; `suspends_at` says when sending stops (`billing.grace_days` later). | Yes |
| `suspended` | Unpaid past the grace period: `POST /v1/messages` answers `402 payment_required`; reading, paying and exporting still work. A payment makes it `active` at once. | No |
| `cancelled` | Cancelled, and its period ended. Paying starts it again. | No |

Nothing renews by itself: the owner pays each period through a hosted checkout (SSLCommerz in
BDT, Stripe in USD) or by bank transfer. Paying during a trial or a paid period adds the next
period after it; paying late starts a period at once. A reminder is e-mailed
`billing.reminder_days` (3) before a trial or period ends, and e-mails go out when a payment is
due, fails, is received (the receipt) and when sending is suspended: to the owner and the
billing e-mail address.

### `GET /app/v1/workspaces/{id}/billing`

The billing page in one answer:

```json
{
  "enabled": true,
  "subscription": {
    "status": "trialing", "plan": "default", "next_plan": null, "next_plan_at": null,
    "currency": "BDT", "interval": "month",
    "trial_ends_at": "2026-12-25T10:00:00Z",
    "current_period_start": null, "current_period_end": null,
    "cancel_at_period_end": false, "past_due_since": null,
    "suspends_at": "2027-01-01T10:00:00Z", "status_changed_at": "2026-12-11T10:00:00Z"
  },
  "tenant_status": "active",
  "plan": {"name": "default", "public": true, "max_sessions": 2, "…": "…", "prices": [
    {"plan": "default", "currency": "BDT", "interval": "month", "amount": 100000}
  ]},
  "usage": {"…": "as GET …/usage"},
  "plans": [{"name": "default", "current": true, "…": "…"}, {"name": "pro", "current": false, "…": "…"}],
  "details": {"name": "Acme Ltd", "address": "…", "tax_id": "…", "email": null},
  "due": {"plan": "default", "currency": "BDT", "interval": "month", "subtotal": 100000,
          "vat": 15000, "total": 115000,
          "period_start": "2026-12-25T10:00:00Z", "period_end": "2027-01-25T10:00:00Z"},
  "vat_rate": 15.0,
  "providers": [{"id": "sslcommerz", "currency": "BDT"}, {"id": "stripe", "currency": "USD"}],
  "bank_transfer": "Account name, number, bank; reference: the invoice number",
  "invoices": [],
  "payments": []
}
```

`plans` are the public plans and the workspace's own. `due` is what the next period costs as it
would be invoiced now (`null` when the plan has no price in the workspace's currency and
interval). `providers` are those configured; each takes one currency. `invoices` and `payments`
are the latest 20.

A renewal paid before the running period ends buys the period after it. When that period is
paid at another plan's price (a downgrade chosen for the period's end), `next_plan` is that
plan and `next_plan_at` when the paid period starts: the workspace moves to it then
(`billing.plan_switch`). `next_plan_at` is `null` for a change that waits for the end of the
period paid for. Paying a renewal voids an open upgrade invoice (it was priced for the running
period only), and paying an upgrade voids an open renewal invoice (priced at the old plan).

| | |
|---|---|
| `PUT …/billing/details` | `{"name", "address", "tax_id", "email", "currency"}`, each optional; `""` clears. Printed on invoices issued from now on. `name` one line, at most 200 characters; `address` 500; `tax_id` (BIN/VAT) 50 (`422 invalid_details`); `email`, an accounts address that also gets receipts (`422 invalid_email`); `currency` `BDT` or `USD` (`422 invalid_currency`): changing it voids the open invoices. Audited as `billing.details`. |
| `POST …/billing/plan` | `{"plan": "pro", "interval": "month"}` (`interval` optional, `month` or `year`: `422 invalid_interval`). A plan that is not public: `422 unknown_plan`; without a price in the workspace's currency and that interval: `409 no_price`. Answers `{"change", "invoice"}`: `now` during a trial or while unpaid (the plan changes at once); `upgrade` while paid for a dearer plan (an invoice for the difference over the rest of the period, prorated, with VAT; the plan changes when it is paid); `at_period_end` for anything else while paid (`next_plan`); `none`. An upgrade after the next period was already paid for is priced for the rest of the running period and the whole next one. While a period paid for in advance on another plan has yet to start (`next_plan` with `next_plan_at`): `409 plan_change_pending`, as a change would undo what was paid. Audited as `billing.plan_change`. |
| `POST …/billing/cancel` | `{"cancel": true}` ends the subscription with its trial or period (no reminders); `{"cancel": false}` keeps it. Only a trial or a paid period: `409 nothing_to_cancel`. Audited as `billing.cancel` or `billing.resume`. |
| `POST …/billing/checkout` | `{"provider": "sslcommerz", "invoice_id": "…"}`: opens the provider's hosted checkout for an open invoice, or (without `invoice_id`) the next period's, issued now or the open one. `201 {"payment_id", "url", "invoice"}`: send the browser to `url`. `422 unknown_provider`; `409 provider_not_configured`; `404` (another workspace's invoice); `409 invoice_not_open`; `422 wrong_currency` (the provider takes the other currency: change it in the details); `409 nothing_to_pay`; `503 provider_unavailable` (the provider did not open the checkout; the payment is marked failed). Audited as `billing.checkout`. |
| `POST …/billing/invoice` | The next period's invoice, issued now (or the open one): `{"invoice"}`, for paying by bank transfer with its number as the reference. An operator marks it paid. Audited as `billing.invoice` when issued. |
| `GET …/billing/payments/{payment_id}` | One payment: `{"id", "invoice_id", "provider", "status", "amount", "currency", "refunded", "detail", "created_at", "paid_at"}`. `status`: `pending`, `paid`, `failed`, `cancelled`, or `review` (it arrived but did not match the invoice, or was flagged; an operator decides). The App asks for it after the provider sends the owner back. |
| `GET …/billing/invoices` | `{"invoices": [...]}`, newest first. |
| `GET …/billing/invoices/{invoice_id}` | One invoice: number (`INV-000042`), kind (`renewal` or `upgrade`), plan, currency, interval, period, subtotal, VAT rate and amount, total, status (`open`, `paid`, `void`), issued, due and paid at, seller and buyer. |
| `GET …/billing/invoices/{invoice_id}/print` | The invoice (or, once paid, the receipt) as an HTML page to print or save as PDF from the browser. Its style and print button are `/app/v1/invoice.css` and `/app/v1/invoice.js`, files of their own for the App's Content-Security-Policy. |

After a checkout the provider sends the browser back to
`{app.url}/w/{id}/billing?payment={payment_id}`; the payment counts only once msgproxy has
confirmed it with the provider itself (SSLCommerz's validation API, Stripe's signed webhook),
whatever the browser says.

### `GET /app/v1/pricing`

No login. The public plans with their prices, for the pricing page (`/pricing` in the App):

```json
{"plans": [{"name": "default", "public": true, "messages_per_month": 10000, "max_sessions": 2,
            "…": "…", "prices": [{"plan": "default", "currency": "BDT", "interval": "month", "amount": 100000}]}],
 "trial_days": 14, "trial_plan": "default", "vat_rate": 15.0, "currencies": ["BDT", "USD"]}
```

`trial_days` and `trial_plan` are `null` while billing is off.

### `GET /app/v1/legal`

No login. What the privacy policy and the terms (`/privacy` and `/terms` in the App) state about
this deployment:

```json
{"service": "msgproxy", "operator": "Example Ltd", "address": "House 1, Road 2, Dhaka",
 "contact_email": "privacy@example.com", "jurisdiction": "Bangladesh",
 "session_days": 30, "deletion_grace_days": 7, "export_link_hours": 24,
 "audit_days": 365, "events_days": 30, "emails_days": 30, "backup_days": 7,
 "trial_days": 14, "payments": ["SSLCommerz", "Stripe"],
 "plans": [{"name": "default", "texts_kept_days": null}, {"name": "pro", "texts_kept_days": 90}]}
```

`operator`, `address`, `contact_email` and `jurisdiction` come from `[legal]` (the first two
default to `billing.seller_name` and `billing.seller_address`) and are `null` when unset. A
`*_days` of `null` means kept for as long as the workspace: `audit_days` and `events_days` when
their retention is 0, `texts_kept_days` for a plan without `retention_days`. `backup_days` is
`null` while no backup bucket is configured; `trial_days` is `null` and `payments` empty while
billing is off. `plans` lists the public plans.

## Data

How long a workspace keeps message texts, its exports, and deleting it. The jobs behind these
are described in [operations.md](operations.md#data).

| | Role |
|---|---|
| `GET /app/v1/workspaces/{id}/data` | Admin |
| `GET /app/v1/workspaces/{id}/exports`, `GET …/exports/{export_id}` | Admin |
| `POST /app/v1/workspaces/{id}/exports` | Owner |
| `GET /app/v1/workspaces/{id}/exports/{export_id}/download` | Admin |
| `POST /app/v1/workspaces/{id}/deletion`, `DELETE …/deletion` | Owner |

### `GET /app/v1/workspaces/{id}/data`

```json
{
  "workspace": {"id": "…", "name": "acme-ltd", "status": "active"},
  "retention_days": 90,
  "exports": [{"id": "…", "status": "ready", "requested_by": "ana@example.com",
               "created_at": "…", "started_at": "…", "finished_at": "…", "expires_at": "…",
               "size_bytes": 48211, "counts": {"messages": 1200, "events": 3400, "audit": 31,
               "truncated": false}, "attempts": 1, "error": null, "downloads": 0}],
  "export_link_hours": 24,
  "deletion": null,
  "deletion_grace_days": 7,
  "role": "owner"
}
```

`retention_days` is the plan's: message texts (a message's `body`, a template's parameters and
the text of an inbound message's event, and of the message it quotes) are cleared that many
days after the message was created; `null` keeps them. Only finished messages are cleared; a
message still queued or being sent keeps its text. A cleared message keeps everything else and
shows `"text_removed_at": "…"` on its page (`GET …/messages/{message_id}`); its `text` is
empty.

### Exports

`POST …/exports`: `202` with the export, `status` `queued`. A background job builds it (`running`,
then `ready` or, after three tries, `failed` with `error`; a try whose worker stopped, its
lease running out, counts too) and e-mails the person who asked a
link to the Data page (`{app.url}/w/{id}/data?export={export_id}`). The link carries no token:
the file is downloaded only by a logged-in owner or admin of the workspace, until `expires_at`
(`data.export_link_hours`, 24); then it is `expired` and its file deleted. One export at a time:
`409 export_running`.

`GET …/exports/{export_id}/download`: the file, `application/gzip`, named
`{workspace}-{export_id}.jsonl.gz`. `409 export_not_ready` while it is being built,
`409 export_expired` once it is gone (or failed). Each download is recorded (`export.download`).
Operators viewing the workspace from the Console cannot download it.

The file is gzip JSON lines. The first line describes it:
`{"type": "export", "format": 1, "id", "workspace": {"id", "name", "display_name"}, "created_at"}`;
then, oldest first in each part:

| `type` | Fields |
|---|---|
| `message` | `id`, `status`, `to`, `text`, `template`, `text_removed_at`, `pool`, `session_id`, `requested_session_id`, `attempts`, `provider_message_id`, `error`, `idempotency_key`, `created_at`, `updated_at`, `sent_at`, `expires_at`, and `sends`: each attempt (`session_id`, `started_at`, `finished_at`, `outcome`, `http_status`, `detail`) |
| `event` | `id`, `event`, `message_id`, `payload` (as the webhook delivers it), `status`, `attempts`, `replays`, `created_at`, `delivered_at`, `text_removed_at` |
| `audit` | `id`, `at`, `actor_type`, `actor_id`, `actor_name`, `action`, `target_type`, `target_id`, `detail`, `ip`, `request_id` |

At most `data.export_max_rows` of each part; when a part is cut short the export's
`counts.truncated` is `true`.

### Deleting a workspace

`POST …/deletion` `{"confirm": "acme-ltd"}` (its short name; `422 confirmation`): `202`

```json
{"deletion": {"tenant_id": "…", "requested_at": "…",
              "requested_by": {"type": "user", "id": "…", "name": "ana@example.com"},
              "purge_at": "…", "purging": false, "status_before": "active"},
 "numbers_deleted": 1, "numbers_unassigned": 0}
```

At once, in one transaction: the workspace's status becomes `deleting`; its numbers are
released (those it created are deleted on their nodes by the poller, the operator's go back to
the pool unassigned), so nothing queued is sent; the owner is e-mailed. While it is `deleting`,
sending (`/v1` and the App) answers `409 workspace_deleting`, and so does every other change on
the workspace pages and through `/v1`; reading, exports and cancelling still work. A second
request answers `409 workspace_deleting`.

At `purge_at` (`data.deletion_grace_days`, 7, after the request) a job deletes the workspace's
messages, events, members, keys, numbers' assignments, webhook, audit log and settings, in
batches. Invoices, payments and refunds are kept: the tenant row stays as a stub (status
`deleted`, its name replaced by `deleted-…`, no display name) holding them, and vanishes from
every member's list. A workspace that was never billed is deleted entirely.

`DELETE …/deletion`: cancels it, until the purge starts. `200 {"status": "active"}`: the
workspace gets back the status it had (`active` or `suspended`, with its reason); its numbers
do not come back. `409 not_deleting`, `409 purge_started`. An operator can cancel it too
([console-api.md](console-api.md#data)).

Recorded: `export.request`, `export.download` (the person), `export.ready` (system),
`workspace.delete`, `workspace.delete_cancel` (the person or an operator), `workspace.purge`
(system, in no workspace's log: the workspace is gone).

## Audit log

Every change is recorded with the actor type `user` (the user's id and address): `user.signup`,
`user.login` (with `"with"`: `password`, `totp` or `recovery_code`), `user.two_factor_enabled`,
`user.two_factor_disabled`, `user.recovery_codes`, `user.email_verified`, `user.password_reset`, `user.password_changed`,
`user.logout_everywhere`, `workspace.create`, `workspace.update`, `workspace.transfer`,
`member.role`, `member.remove`, `member.leave`, `invitation.create`, `invitation.revoke`,
`invitation.accept`, `user.delete`, and those of [Data](#data). Those about a workspace appear in its `GET /v1/audit-logs`.

What people do on the workspace pages is recorded under the same actions as through `/v1` or
the CLI (`message.create`, `session.create`, `session.start`, `session.pairing_code`,
`session.delete`, `key.create`, `key.revoke`, `webhook.set`, `webhook.rotate_secret`,
`webhook.delete`, `event.replay`, `events.replay`), and two of their own: `webhook.test` and
`messages.export`.

Billing records, in the transaction of each change: by the owner `billing.details`,
`billing.plan_change`, `billing.cancel`, `billing.resume`, `billing.checkout`,
`billing.invoice`; by msgproxy itself (actor type `system`, component `billing`)
`billing.trial_reminder`, `billing.renewal_reminder`, `billing.past_due`, `billing.suspended`,
`billing.cancelled`, `billing.renewed` (a free plan's period), `billing.plan_switch` (a period
paid for in advance on another plan started), `billing.payment` (with the
provider, amount and new period), `billing.payment_failed`, `billing.payment_cancelled` and
`billing.payment_review`; by operators `billing.trial_extended`, `billing.refund` and
`billing.payment` for a bank transfer or an accepted payment.

What operators do about a workspace in the Console ([console-api.md](console-api.md)) shows in
its log too, with the actor type `operator`: changes (`tenant.suspend`, `tenant.reinstate`,
`tenant.set_plan`, `session.assign`, replays), each look at its pages through "view as tenant"
(`tenant.view_as`), and each message text an operator opened (`message.text_viewed`).
