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
  `node.circuit_reset`, `session.assign`, `session.unassign`, `event.replay`, `events.replay`,
  `workspace.delete_cancel`),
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
| `GET /console/v1/tenants` | `{"tenants": [...]}`: `id`, `name`, `display_name`, `plan`, `status`, `status_reason`, `status_changed_at`, `created_at`, `messages_today`, `messages_month`, `numbers`, `members`, `last_message_at`, `billing_status` (the subscription's, `null` when not billed) |
| `GET /console/v1/tenants/{id}` | `{"tenant", "usage", "members", "numbers", "keys", "messages", "webhook", "audit", "trial", "deletion"}`: keys by prefix only, the latest 20 messages (no texts), the latest 50 audit records; `"trial"` and `"billing"` ([Billing](#billing)); `"deletion"` while it is being deleted ([Data](#data)) |
| `POST /console/v1/tenants/{id}/plan` | `{"plan": "team"}`: as `tenant set-plan` (`422 unknown_plan` for a plan that does not exist) |
| `POST /console/v1/tenants/{id}/suspend` | `{"reason": "…"}` (optional, at most 500 characters): as `tenant suspend`. `{"changed", "tenant"}`. A tenant being deleted is neither suspended nor reinstated (`409 workspace_deleting`): cancel the deletion first |
| `POST /console/v1/tenants/{id}/reinstate` | As `tenant reinstate` |
| `DELETE /console/v1/tenants/{id}` | `{"confirm": "<the tenant's name>"}`: as `tenant delete`, at once. Only a suspended tenant or one being deleted (`409 not_suspended`); the name must match (`422 confirmation`). Invoices, payments and refunds are kept under a stub of the tenant (status `deleted`). Answers `{"name", "numbers_deleted", "numbers_unassigned", "billing_kept"}` |
| `GET /console/v1/tenants/{id}/events` | As `GET /v1/events` for the tenant |
| `POST /console/v1/tenants/{id}/events/{event_id}/replay` | As `POST /v1/events/{id}/replay`, on the tenant's behalf |
| `POST /console/v1/tenants/{id}/events/replay` | As `POST /v1/events/replay`, on the tenant's behalf |
| `GET /console/v1/plans` | `{"plans": [...]}`: each plan's limits, `retention_days`, `tenants` (how many are on it), `public` and `prices` (`[{"plan", "currency", "interval", "amount"}]`, amounts in minor units) |
| `PUT /console/v1/plans/{name}` | As `plan set`: each limit (`requests_per_minute`, `burst`, `messages_per_day`, `messages_per_month`, `max_queued`, `max_sessions`) absent keeps its value, `null` removes it, a number sets it. `retention_days` the same way: 1 to 3650 days message texts are kept, `null` keeps them as long as the tenant (a new plan without it: 90). `"public": true` offers the plan on the pricing page and in the App. `"prices": [{"currency": "BDT", "interval": "month", "amount": 150000}]` sets those prices (`"amount": null` removes one; prices not named are kept). `201` for a new plan, `200` otherwise; `422 invalid_plan` |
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
| `GET /console/v1/backups` | See [Backups](#backups) |
| `POST /console/v1/backups/now` | Asks the backup service for a backup (a base backup and a dump, as the daily one): `202 {"request"}`. It takes it within 30 seconds. `409 backups_off` when backups are not set up or the backup service never started; `409 backup_requested` while one is open (one not taken in 10 minutes, or not finished in 6 hours, is given up). Audited as `backup.request` |
| `POST /console/v1/backups/restore/review` | An operator went through the checklist after the newest restore: `{"restored"}`. `409 not_restored` when there is none left to review. Audited as `database.restore_reviewed` |

### Data

| Route | |
|---|---|
| `GET /console/v1/deletions` | `{"deletions": [...], "grace_days": 7}`: the workspaces being deleted, soonest purge first, each as the App's deletion (`tenant_id`, `requested_at`, `requested_by`, `purge_at`, `purging`, `status_before`) with `name` and `display_name` |
| `DELETE /console/v1/tenants/{id}/deletion` | Cancels a workspace's deletion, as its owner can ([app-api.md](app-api.md#data)): `{"status"}`, the standing it had before. `409 not_deleting`, `409 purge_started`. Recorded as `workspace.delete_cancel` in the tenant's log, as the operator; the owner is e-mailed |

A tenant whose data was purged but that had invoices or payments stays in `GET …/tenants` with
status `deleted` and a name `deleted-…`, so its billing records keep a tenant; nothing can be
done to it.

### Billing

With `[billing] enabled` ([operations.md](operations.md#billing)). Amounts are in the currency's
minor unit. Every change is audited as the operator, in its transaction.

| Route | |
|---|---|
| `GET /console/v1/billing/payments` | Payments, newest first: `?tenant=`, `?status=pending\|paid\|failed\|cancelled\|review`, `?provider=sslcommerz\|stripe\|bank`, `?before=` (the `next_before` of the page before), `?limit=` (50, at most 500). Each as the App's payment, with `tenant` (`id`, `name`), `invoice_number`, `provider_payment` and `provider_session`. `{"payments", "next_before"}` |
| `POST /console/v1/billing/payments/{id}/accept` | Accepts a payment in `review` (the wrong amount or currency, SSLCommerz's risk flag, or an invoice that was no longer open): it pays its invoice as if it had matched. `409 not_in_review`; `409 invoice_not_open` when its invoice is paid or void (refund it instead). `{"payment"}` |
| `POST /console/v1/billing/payments/{id}/refunds` | `{"amount": 15000, "reason": "…"}`: records a refund made in the provider's own dashboard (msgproxy does not call the provider). Only a paid payment (`409 not_paid`), never more than is left (`422 invalid_amount`); `reason` at most 500 characters (`422 invalid_reason`). Audited as `billing.refund`. `{"payment"}` |
| `GET /console/v1/billing/revenue` | `?months=12`: per UTC month and currency, the paid payments, their total, the refunds recorded and the net: `{"from", "months": [{"month", "currency", "payments", "gross", "refunds", "net"}]}` |
| `GET /console/v1/billing/invoices` | `?tenant=`, `?status=open\|paid\|void`, `?limit=` (100): `{"invoices": [...]}`, each with `tenant` (`id`, `name`) |
| `GET /console/v1/billing/invoices/{id}` | `{"invoice", "tenant", "payments"}` |
| `GET /console/v1/billing/invoices/{id}/print` | The printable invoice or receipt, as in the App (`/console/v1/invoice.css`, `/console/v1/invoice.js`) |
| `POST /console/v1/billing/invoices/{id}/bank-payment` | `{"reference": "CITY-TRX-77"}` (1 to 200 characters, `422 invalid_reference`): a bank transfer arrived for this open invoice (`409 invoice_not_open`). Records a `bank` payment and applies it as any other: the period, the plan, lifting a suspension billing made, the receipt. `{"payment"}` |
| `POST /console/v1/tenants/{id}/trial` | `{"days": 7}` (1 to 365, `422 invalid_days`): extends the trial of a tenant that never paid, from its end or from today once it has passed, and lifts a suspension billing made (`409 no_trial` otherwise; `409 not_billed` for a tenant without a subscription). Audited as `billing.trial_extended`. `{"subscription"}` |

On a tenant's page, `trial` is `{"ends_at", "extendable"}` while it has never paid (else
`null`), and `billing` is `{"subscription", "details", "invoices", "payments"}` (the latest 20
of each; `null` for a tenant that is not billed). A suspension an operator made is never lifted
by a payment; one billing made is lifted by a payment or a trial extension, and also by
`tenant reinstate`.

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
  "tenants": { "total": 25, "suspended": 1 },
  "backups": { "state": "ok", "problems": [], "last_backup_at": "2026-12-10T21:31:12Z",
               "restore_to_review": null }
}
```

`sends` counts the calls to nodes' send endpoints in the last 30 minutes, every minute present,
by outcome (`message_attempts`, every instance's). `backups` is the `state` and `problems` of
[Backups](#backups), and `restore_to_review`, the time of a restore nobody has reviewed yet.

### Backups

The state of the database backups (operations.md, [Backups and restore](operations.md#backups-and-restore)),
read only: nothing in the Console takes or restores a backup. The backup service records its
jobs and its setup in the database (`backup_runs`, `backup_service`); PostgreSQL's WAL archiver
is read live, so a failing archive shows even when that service does not run.

```json
{
  "at": "2026-12-17T12:00:00Z",
  "state": "failing",
  "problems": [
    { "level": "failing", "text": "The last backup, 2026-12-17 11:00 UTC, failed: the dump failed." },
    { "level": "warning", "text": "No test restore since 2026-12-08 10:00 UTC: …" }
  ],
  "service": { "started_at": "…", "bucket": "s3://msgproxy-backups/production", "keep_days": 7,
               "backup_at": "21:30", "verify_day": 7, "verify_possible": false, "heartbeat": true,
               "check_ok": true, "check_detail": null, "check_at": "…" },
  "archiver": { "mode": "on", "archived_count": 1234, "last_archived_wal": "…", "last_archived_at": "…",
                "failed_count": 0, "last_failed_wal": null, "last_failed_at": null },
  "database_bytes": 52428800,
  "last_backup": { … a job … },
  "last_verify": { … a job … },
  "window": { "from": "2026-12-09T21:31:00Z", "to": "2026-12-17T11:59:00Z" },
  "runs": [ { "id": 41, "kind": "backup", "started_at": "…", "finished_at": "…", "ok": false,
              "cluster": "7450…", "base_name": null, "dump_name": null, "dump_bytes": null,
              "detail": "the dump failed" } ],
  "restored": { "at": "…", "by": "alice", "messages_unknown": 3, "tenants": 1, "logins_ended": 5,
                "data_until": "…", "per_tenant": [ { "tenant_id": "…", "name": "acme", "messages": 3 } ],
                "backed_up_since": true, "reviewed": null },
  "request": { "id": 7, "requested_at": "…", "requested_by_name": "ops@example.com",
               "started_at": "…", "finished_at": null, "ok": null, "run_id": null, "detail": null }
}
```

| `state` | |
|---|---|
| `ok` | A backup in the last 26 hours, the archive works, a test restore in the last 8 days, and failures are reported (`BACKUP_HEARTBEAT_URL`) |
| `warning` | Backups are written, but: no test restore in 8 days, no heartbeat, or the backup service has not reported to the database |
| `failing` | A restore would lose data or not work: WAL archiving fails or is off, no backup in 26 hours (or none at all), the last backup or test restore failed, the service runs without a bucket, or its own check fails |
| `off` | Not set up: no bucket and no archiving |

`problems` says each, worst first. `service` is `null` until the backup service has started
once against a migrated database. `last_backup` and `last_verify` are the newest jobs that
succeeded; `runs` the newest 30, of either result. `window` is an estimate of the span a
restore reaches (from the oldest base backup the retention keeps to the newest archived WAL);
`msgproxy-backup list` shows what the bucket holds.

`restored` is the newest `database.after_restore` in the audit log: `data_until` is the newest
message, audit record or payment the restored database held (roughly where the backup ends),
`per_tenant` the workspaces whose waiting messages ended `unknown`, `backed_up_since` whether a
backup succeeded after it, and `reviewed` (`{"at", "by"}`) once an operator went through the
checklist. `request` is the newest backup asked for here: open while `finished_at` is `null`
(`started_at` is when the backup service took it), then `ok` and the job it ran (`run_id`), or
`detail` when it was given up. Restoring is never done from the Console: the page writes the
`restore.sh` command for what the operator chooses.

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
`limits.dedupe_window_secs`) gets its first answer, not `402`. `tenants.status` is `active`,
`suspended`, `deleting` (its owner asked to delete it: sends answer `409 workspace_deleting`)
or `deleted` (a stub holding invoices); billing keeps its own states on the subscription.
