# msgproxy Console API (`/console/v1`)

The API of the operator Console ([dashboard.md](dashboard.md#what-the-console-has-v1)): the
people who run msgproxy see every tenant, node, number and message, and do what the CLI does,
from a browser. The Console in [`web/`](../web) is its front end
([operations.md](operations.md#the-console)). Every change goes through the same code as the
CLI command it replaces (`src/ops.rs`), with the same checks and the same audit records.

The routes exist only with `[console] enabled = true` (which needs `[app] enabled = true`).
Errors have the shape of the rest of the API: `{"error": {"code": "...", "message": "..."}}`.

## Who may come in

An **operator** is a user (an App account) with the operator flag. The flag is given and taken
at the CLI only, never on the web:

```bash
msgproxy user operator grant ops@example.com
msgproxy user operator revoke ops@example.com   # their Console logins end at once
msgproxy user list --operators
```

| | |
|---|---|
| Hidden | Anyone who is not a logged-in operator gets `404 not_found` on every Console route, as if nothing were there: no cookie, an App login, an expired login, a user no longer an operator. Only the two login routes answer otherwise. |
| Two-factor login | Mandatory. An operator turns it on in the App (Account, Two-factor login). Without it the Console's login answers `403 two_factor_required`, and so does every request of a login whose two-factor login was turned off since. |
| Login | Its own: `POST /console/v1/login` (`{"email", "password"}`) answers `{"two_factor_required": true, "challenge", "expires_in"}`; `POST /console/v1/login/two-factor` (`{"challenge", "code"}`, a code or a recovery code) logs in. A user who is not an operator gets `401 invalid_credentials`, as for a wrong password. Both are limited as the App's logins are. Recorded as `operator.login`. |
| Cookie | `mp_session` with `Path=/console`, `HttpOnly`, `SameSite=Lax`, `Secure` (unless `app.cookie_secure = false`), for `console.session_hours` (12). An App login does not open the Console, and a Console login does not open the App. |
| CSRF | As in the App: `X-CSRF-Token` with the `csrf_token` of the login or of `GET /console/v1/me` on every `POST`, `PUT`, `PATCH`, `DELETE` (`403 csrf`). |
| Origin | A change with an `Origin` header must come from `console.url` (default: `app.url`), or it is refused with `403 cross_origin`. The App's routes keep `app.url`. |
| Disabled | `msgproxy user disable` ends every login of the user, the Console's included. |

`GET /console/v1/me` answers `{"user": {...}, "operator": true, "csrf_token", "workspaces": [],
"app_url", "api_url"}`; `POST /console/v1/logout` ends the login (`204`).

## Audit

Every call is recorded with the actor type `operator`, the user's id and address (the CLI
records `operator` with the operating-system user):

- **Changes** are recorded in their own transaction, under the action the CLI uses
  (`tenant.set_plan`, `tenant.suspend`, `tenant.reinstate`, `tenant.delete`, `plan.set`,
  `plan.delete`, `node.add`, `node.update`, `node.remove`, `node.enable`, `node.disable`,
  `node.circuit_reset`, `session.assign`, `session.unassign`, `event.replay`, `events.replay`),
  in the tenant's log when the change is about one.
- **Reads** are recorded before they are answered, as `console.read` with the path and query
  (in no tenant's log; `GET …/audit-logs?reads=true` shows them).
- **View as tenant** is recorded as `tenant.view_as` in the tenant's own log, so the tenant
  sees each look in its audit log.
- **Opening a message's text** is recorded as `message.text_viewed` in the tenant's log, before
  the text is read: no record, no text.

## Routes

All below need an operator's login.

| Route | |
|---|---|
| `GET /console/v1/overview` | See [Overview](#overview) |
| `GET /console/v1/tenants` | `{"tenants": [...]}`: `id`, `name`, `display_name`, `plan`, `status`, `status_reason`, `status_changed_at`, `created_at`, `messages_today`, `messages_month`, `numbers`, `members`, `last_message_at` |
| `GET /console/v1/tenants/{id}` | `{"tenant", "usage", "members", "numbers", "keys", "messages", "webhook", "audit", "trial"}`: keys by prefix only, the latest 20 messages (no texts), the latest 50 audit records. `trial` is `null` until billing (phase 4) |
| `POST /console/v1/tenants/{id}/plan` | `{"plan": "team"}`: as `tenant set-plan` (`422 unknown_plan` for a plan that does not exist) |
| `POST /console/v1/tenants/{id}/suspend` | `{"reason": "…"}` (optional, at most 500 characters): as `tenant suspend`. `{"changed", "tenant"}` |
| `POST /console/v1/tenants/{id}/reinstate` | As `tenant reinstate` |
| `DELETE /console/v1/tenants/{id}` | `{"confirm": "<the tenant's name>"}`: as `tenant delete`. Only a suspended tenant (`409 not_suspended`); the name must match (`422 confirmation`). Answers `{"name", "numbers_deleted", "numbers_unassigned"}` |
| `GET /console/v1/tenants/{id}/events` | As `GET /v1/events` for the tenant |
| `POST /console/v1/tenants/{id}/events/{event_id}/replay` | As `POST /v1/events/{id}/replay`, on the tenant's behalf |
| `POST /console/v1/tenants/{id}/events/replay` | As `POST /v1/events/replay`, on the tenant's behalf |
| `GET /console/v1/plans` | `{"plans": [...]}`: each plan's limits and `tenants` (how many are on it) |
| `PUT /console/v1/plans/{name}` | As `plan set`: each limit (`requests_per_minute`, `burst`, `messages_per_day`, `messages_per_month`, `max_queued`, `max_sessions`) absent keeps its value, `null` removes it, a number sets it. `201` for a new plan, `200` otherwise; `422 invalid_plan` |
| `DELETE /console/v1/plans/{name}` | As `plan delete`: `204`; `409` while a tenant is on it, and for `default` |
| `GET /console/v1/nodes` | `{"nodes": [...], "can_add"}`: as `node list` (source, in use, sessions out of capacity, circuit, last good poll). `can_add` is false without `secret_key` |
| `POST /console/v1/nodes` | As `node add`: `{"name", "provider": "openwa" \| "meta-cloud", "base_url", "api_key", "webhook_secret", "account_id", "verify_token", "api_version", "timeout_secs", "max_sessions", "replace", "check"}`. The node is called first unless `"check": false` (`503 node_unreachable`). Secrets are sealed under `secret_key` (`503 no_secret_key` without it) and never answered or recorded, except a verify token made up here, answered once. `201` new, `200` replaced |
| `DELETE /console/v1/nodes/{name}` | As `node remove` (`?force=true` with sessions still assigned) |
| `POST /console/v1/nodes/{name}/enable`, `/disable`, `/reset` | As `node enable`, `node disable`, `node reset` |
| `GET /console/v1/sessions` | Every number on every node, with its health, `explanations` and tenant; `?unassigned=true\|false`, `?tenant=`, `?node=`. Also `tenants` (`id`, `name`) to choose from |
| `POST /console/v1/sessions/assign` | `{"node", "session", "tenant_id", "pool"}`: as `session assign` (`pool` default `default`) |
| `POST /console/v1/sessions/unassign` | `{"node", "session"}`: as `session unassign` |
| `GET /console/v1/messages` | A tenant's message log: `?tenant=` and the filters of the App's (`recipient`, `status`, `session`, `since`, `until`, `idempotency_key`, `before`, `limit`), or `?id=` alone for a message of any tenant. Each message without its text: `text_length` only. `422 invalid_query` with neither |
| `GET /console/v1/messages/{id}` | The App's message page, without the text, with `tenant` (`id`, `name`) |
| `POST /console/v1/messages/{id}/text` | Opens the text: `{"text"}` or `{"template"}` with its parameters. Recorded first (`message.text_viewed`) |
| `GET /console/v1/webhooks` | `{"endpoints": [...]}`: tenants' endpoints that are `failing` or `paused`, with `consecutive_failures`, `paused_until`, the last error and `failed_events` (failed for good, replayable) |
| `GET /console/v1/audit-logs` | The whole log, every actor type, newest first: `?tenant=`, `?action=`, `?actor_type=api_key\|operator\|system\|user`, `?actor_id=`, `?before=`, `?limit=`, `?reads=true` to include `console.read`. Each record with `tenant_name` |
| `GET /console/v1/operators` | Read-only: `email`, `name`, `operator_since`, `two_factor_enabled`, `disabled`, `last_seen_at` |

### Overview

The figures of `/metrics`, for people without Grafana, from the same sources:

```json
{
  "at": "2026-12-11T10:00:00Z",
  "queue": { "queued": 12, "sending": 2, "due": 10, "oldest_due_secs": 3.5 },
  "sends": { "from": "…", "minutes": [ { "minute": "…", "by_outcome": { "sent": 40 } } ], "totals": { "sent": 1200 } },
  "nodes": { "total": 3, "open": [ { … a node … } ], "disabled": [] },
  "numbers": { "assigned": 40, "ready": 38, "not_ready": [ { … a number … } ], "unassigned": 2 },
  "webhooks": { "paused": 1, "failing": 0, "events_pending": 4, "events_delivering": 0 },
  "tenants": { "total": 25, "suspended": 1 }
}
```

`sends` counts the calls to nodes' send endpoints in the last 30 minutes, every minute present,
by outcome (`message_attempts`, every instance's).

## View as tenant

`GET /console/v1/view/{tenant_id}/…` answers the App's pages a **viewer** reads, for the
tenant, read-only: the workspace itself (`GET /console/v1/view/{id}`, with `"role": "viewer"`),
`members`, `overview`, `usage`, `sessions`, `sessions/{session_id}`, `messages`,
`messages/{message_id}`, `inbound`. They have the shapes of the App's
([app-api.md](app-api.md#workspace-pages)); texts are hidden, as for a viewer. Nothing else is
there: no change of any kind (`405` or `404`), no keys, webhook, export or audit pages. Every
read is recorded in the tenant's own log (`tenant.view_as`).

## Suspended tenants

A suspended tenant's `POST /v1/messages`, and the App's test sends, answer
`402 payment_required` (`msgproxy_api_refusals_total{reason="suspended"}`). Everything else
works: reading messages, numbers, events and usage, keys, webhooks, replays. Messages already
queued are still sent, so a retry of one of them (its `Idempotency-Key`, or a duplicate within
`limits.dedupe_window_secs`) gets its first answer, not `402`. `tenants.status` is `active` or `suspended`; billing (phase 4) adds its
states.
