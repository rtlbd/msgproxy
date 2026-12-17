# msgproxy: architecture

```
 client ──Bearer mpk_…──▶ API (axum) ──insert──▶ messages (PostgreSQL, the queue)
            rate limit, quota, queue cap             │  claim: FOR UPDATE SKIP LOCKED + lease,
                                                     ▼         tenants take turns
                         sessions ◀──health──  Dispatcher ──send-text──▶ wa-gateway node(s)
                            ▲                    │ router                    │
                            │                    └─ sticky contacts          │
                 Poller ────┘ GET /api/sessions (every poll_interval)        │
                   ├─ node circuit breaker, session recovery (POST …/start)  │
                 Webhook receiver ◀── POST /v1/hooks/openwa/{node} (HMAC) ───┘
                            │ status change + event, one transaction
                            ▼
                 tenant_events (outbox) ──▶ Webhook delivery ──▶ tenant endpoint (HMAC)
```

One binary runs every component (`msgproxy serve`). Several instances can share one database:
queue claims use row locks, the poller is idempotent, and the node circuits, quotas and outbox
are in the database. Only the request-rate buckets are per instance.

## Data model

| Table | Holds |
|---|---|
| `tenants` | Customers. Everything below belongs to one. |
| `api_keys` | Client keys: prefix (shown) and SHA-256 of the full key. Revocable. `created_by`: the user who created it in the dashboard (`NULL` for the CLI; no foreign key, so the record outlives the account), `last_used_at`: written at most once a minute, after the request. |
| `sessions` | One row per OpenWA session on a node: owner tenant (nullable: unassigned sessions are never used), pool, the health inputs synced from the node and the counters msgproxy keeps. Unique on `(node, remote_id)`. |
| `contacts` | Sticky routing: `(tenant, recipient) → session`. |
| `messages` | The queue and the record: request, status, chosen session, pin flag, attempts, lease, deadline, provider message id, last error. Unique on `(tenant, idempotency_key)`. |
| `message_attempts` | One row per send to a node, with the classified outcome. The source for per-session budgets. |
| `webhook_events` | `(node, X-OpenWA-Idempotency-Key)` already processed, for de-duplication. |
| `plans` | Named limits: requests per minute and burst, messages per day and month, messages waiting. `NULL` is "no limit". `tenants.plan` names the tenant's plan (`default` at first). |
| `tenant_usage` | Messages accepted per tenant and UTC day / UTC month. Incremented in the transaction that inserts the message. |
| `recent_requests` | The latest message per `(tenant, request hash)`, for the duplicate window. |
| `nodes` | One row per configured node: failures in a row, when they began, and the circuit (`circuit_opened_at`, `circuit_open_until`, trips). Shared by every instance. |
| `webhook_endpoints` | One per tenant: URL, signing secret, subscribed event types, enabled flag, and its health (failures in a row, pause). |
| `tenant_events` | The outbox and the record of events for tenants: type, payload, delivery status, attempts, replays, lease. |
| `tenant_event_deliveries` | One row per HTTP request to a tenant's endpoint: the tenant (for its delivery log), status, error, and the first 256 bytes of the answer (`response_excerpt`). |
| `message_stats_daily` | Messages per `(tenant, UTC day, status)`, for the dashboard's chart. A periodic rollup of `messages` (`stats.interval_secs`), never written on the send path ([operations.md](operations.md#the-dashboards-daily-counts)). |
| `audit_log` | Who did what: actor, action, target, detail, address, request id. Append-only. |

| `users` | People with a dashboard login: e-mail (unique, lower case), when it was verified, Argon2id password hash, failed logins in a row and lock, disabled flag; the TOTP secret (sealed under `MSGPROXY_SECRET_KEY`), when it was turned on, one being set up, and the last step used. |
| `recovery_codes` | Single-use codes for two-factor login, by SHA-256. |
| `login_challenges` | Logins whose password was right, waiting for the second factor: token by SHA-256, expiry, attempts. |
| `user_sessions` | Logins: SHA-256 of the cookie's token, the CSRF token, expiry, last use, address and user agent. |
| `email_tokens` | Single-use links sent by e-mail (verify the address, reset the password), by SHA-256, with the address they were sent to. |
| `memberships` | `(tenant, user) → role` (`owner`, `admin`, `developer`, `viewer`); one owner per tenant. |
| `invitations` | Invitations to a tenant by e-mail: role, SHA-256 of the token, expiry, accepted or revoked. At most one open per address and tenant. |
| `outbound_emails` | The e-mail outbox: recipient, subject, body (deleted once sent or given up), attempts, lease. |
| `inbound_seen` | `(session, WhatsApp message id)` of inbound messages already passed on, for de-duplication. |
| `session_provisions` | One row per session creation in flight, written before the node is asked; `abandoned_at` marks one nobody will finish. |
| `plan_prices` | A plan's price per currency (`BDT`, `USD`) and interval (`month`, `year`; the column is `cycle`), in the currency's minor unit (poisha, cents). No row: not sold that way. |
| `subscriptions` | One per billed tenant (made in the App while billing is on): status (`trialing`, `active`, `past_due`, `suspended`, `cancelled`), currency, interval, trial end, the paid period, cancel at its end, the plan of the next period (and, when that period is paid for in advance, when it takes over: `next_plan_at`), since when past due, whether billing suspended the tenant, the last reminder, and the billing details printed on invoices. Its plan is `tenants.plan`. |
| `invoice_numbers` | One row: the last invoice number, taken in the invoice's transaction, so numbers have no gaps. |
| `invoices` | Renewal and upgrade invoices: number, plan, currency, interval, period, subtotal, VAT rate and amount, total (checked to be their sum), status (`open`, `paid`, `void`), seller and buyer as printed. At most one open of each kind per tenant. |
| `payments` | One per checkout started (or bank transfer recorded): provider (`sslcommerz`, `stripe`, `bank`), the provider's session and payment ids, amount, currency, status (`pending`, `paid`, `failed`, `cancelled`, `review`), refunded so far (at most the amount). |
| `refunds` | Refunds an operator recorded: payment, amount, reason. |
| `payment_events` | `(provider, event id)` of callbacks already applied: SSLCommerz's `val_id`, Stripe's event id. Written in the transaction that applies the payment, so a duplicate changes nothing. |
| `exports` | A workspace's export, a job: who asked (user id and address), status (`queued`, `running`, `ready`, `failed`, `expired`), the lease (`locked_until`, `lease_id`) and tries, the gzip file (`data`, or `path` under `data.export_dir`), its size and `counts`, when its link expires, downloads. At most one queued or running per tenant (`exports_one_waiting`). |
| `backup_runs` | Each job of the backup service (`ops/backup/msgproxy-backup`), written by it: `kind` (`backup`: a base backup, a dump and the retention; `verify`: a test restore), started and finished, `ok`, the cluster (PostgreSQL's system identifier), the base backup's and the dump's names, the dump's size, and what failed or what the test found. Kept 90 days. msgproxy only reads it (Console, Backups; `/metrics`). |
| `backup_requests` | Backups asked for in the Console: when and by whom, when the backup service took it and finished, `ok`, the job it ran (`run_id`), or why it was given up. At most one open (`backup_requests_one_open`). Kept 90 days. |
| `backup_service` | One row: how the backup service last started (bucket, days kept, the daily time, the test restore's weekday and whether it holds the private key, whether a heartbeat is set) and the result of its check, written when it changes. |
| `workspace_deletions` | One per tenant being deleted: when and by whom (`requested_by_type`, `_id`, `_name`), the status and reason it had before (restored on cancel), `purge_at`, and `purge_started_at` once the purge began (no cancelling after that). |

`users.operator_since` marks an operator (set by `user operator grant`, the Console's only way
in); `user_sessions.console` tells a Console login from an App login, so neither opens the
other. `tenants.status` is `active`, `suspended`, `deleting` or `deleted` (with
`status_changed_at` and `status_reason`): a suspended tenant's new messages are refused
(`402`), a deleting one's with `409 workspace_deleting`, both checked in the transaction that
accepts a message; a `deleted` tenant is a stub (name `deleted-<id>`) that only holds the
invoices, payments and refunds the law keeps after its purge. `message_attempts` is read by `started_at` for the
Console's sends per minute. `plans.public` marks the plans offered on the pricing page and in
the App.

`plans.retention_days` is how long message texts are kept (`NULL`: as long as the tenant; new
plans default to 90). The retention job clears them on finished messages and on
`message.received` events and sets `messages.redacted_at` / `tenant_events.redacted_at`; it
finds its rows through two partial indexes, `messages_retention (tenant_id, created_at) WHERE
redacted_at IS NULL AND status IN (finished)` and `tenant_events_retention (tenant_id,
created_at) WHERE type = 'message.received' AND redacted_at IS NULL`, and takes them with
`FOR UPDATE SKIP LOCKED`, so instances share the work. A tenant's purge deletes its rows in
batches, then the tenant (every table holding customer data cascades from `tenants`);
`invoices`, `payments` and `refunds` keep it as a stub instead
([operations.md](operations.md#data)).

Billing changes lock, in this order, the subscription (with its tenant), the payment, then the
invoice: applying a payment, its invoice and the subscription's new period (and lifting a
suspension billing made, never an operator's) is one transaction, as is every step of the
periodic job, which takes due subscriptions with `FOR UPDATE SKIP LOCKED` so several instances
share the work. Timestamps are bound from Rust, never the database's clock.

`nodes` also defines the nodes added at runtime (`managed`, `provider`, `base_url`, the sealed
key and secret, `timeout_secs`, `max_sessions`, and for a Cloud API account `account_id`,
`api_version` and the sealed verify token) and holds `enabled` for every node. `messages.template`
holds a message template instead of a text; `sessions.quality` the provider's rating of a
number. `plans.max_sessions`
limits a tenant's sessions; `sessions.self_service` marks the ones a tenant created.

`sessions` also carries `last_ready_at`, the recovery state (`recovery_started_at`,
`recovery_attempts`, `recovery_next_at`) and the state of msgproxy's webhook on the node
(`hook_id`, `hook_fingerprint`, `hook_checked_at`, `hook_next_at`, `hook_error`), and
`delete_requested_at` for a session that still has to be deleted on its node. The message log
of the dashboard reads `messages` by `(tenant_id, created_at, id)` and
`(tenant_id, recipient, created_at, id)`, newest first, a page at a time. A message's
timeline (queued, each attempt, sent, receipts) is put together from the message, its
`message_attempts` and its `tenant_events`; there is no separate history table. `nodes` carries
`last_polled_at`, the instant of the last good poll.

## Nodes

A node comes from the configuration file (`[[nodes]]`) or from the database (`msgproxy node
add`). `src/nodes.rs` holds both in one registry, reloaded from the database before every poll:
a node added, changed, disabled or removed on one instance is used by all of them within
`health.poll_interval_secs`, without a restart. A name in the file wins over the same name in
the database.

| | |
|---|---|
| **Secrets** | A database node's API key and webhook secret are stored sealed: AES-256-GCM under `MSGPROXY_SECRET_KEY`, a fresh nonce per value, and the node's name, the field and the node's address authenticated with it. A sealed value copied to another row does not open, and neither does a node whose address was changed in the database by hand: its key is never sent anywhere but where it was sealed for. A database dump alone opens nothing; an instance without the key (or with another) logs why it cannot use those nodes and goes on with the file's. |
| **Disabled** | `enabled = false` drains a node of either kind: nothing is sent through it (`node_disabled`) and no session is placed on it. It is still polled, so its state stays known. |
| **Removed** | Its sessions keep their rows and become `node_not_configured`. |
| **Capacity** | `max_sessions` is how many sessions a node should hold: the sessions on it (whoever made them) and those being created. Placement respects it, and takes a node's place under a lock, so simultaneous creations cannot overshoot it. Sessions made on the node directly are only known at the next poll; the gateway's own `MAX_CONCURRENT_SESSIONS` stays the hard limit. |
| **Webhooks from a new node** | The receiver looks a node up again (at most every 5 s) when a webhook names one it does not know, so an instance that has not polled yet does not refuse a node another instance just added. |

## Providers

A node is one of two things (`provider`, `src/config.rs`):

| | `openwa` | `meta-cloud` |
|---|---|---|
| The node | a wa-gateway host | a WhatsApp Business Account on Meta's official Cloud API |
| Its sessions | WhatsApp accounts linked as devices | the account's phone numbers |
| msgproxy talks to | the gateway's API (`src/openwa.rs`) | the Graph API (`src/meta.rs`) |
| Sends | text | text, and message templates |
| Retrying a send that may have gone out | safe on the same session (the gateway keeps an idempotency key) | **never**: the API has no such key |
| Sessions are created, linked, started, deleted | through msgproxy | at Meta; msgproxy only reads them |
| Webhooks to msgproxy | registered per session, by msgproxy | configured once, in the Meta app |
| Health comes from | the gateway's session list, every poll | the account's number list, once a minute |
| Send budget of a session | `limits.per_session_per_minute` / `per_day` | `meta_cloud.per_number_per_minute`; no daily budget (Meta's messaging limits apply) |

Everything else is the same for both: a session is assigned to a tenant and a pool, has a
health and a score, is chosen by the router, cools down after a failure, and sits behind its
node's circuit breaker. **Which provider a message goes through is decided by the pool it is
sent to**: a pool of Cloud API numbers is how a tenant's traffic (marketing, large volumes) is
put on the official API, and a tenant with only such numbers uses nothing else. A pool may mix
both; a template in a mixed pool only ever goes through a Cloud API number.

A number of the Cloud API as a session (`meta::session_of`):

| At Meta | In msgproxy |
|---|---|
| `status` `CONNECTED`, or `FLAGGED` (a quality warning; it still sends) | `ready` |
| any other `status` (`PENDING`, `BANNED`, `RESTRICTED`, …) | that status in lower case: not eligible (`status_pending`, …) |
| `platform_type` other than `CLOUD_API` (not registered for it) | `not_on_cloud_api`: not eligible |
| `health_status.can_send_message` `BLOCKED` | restriction `blocked`: not eligible. `LIMITED` still sends. |
| `quality_rating` `GREEN` / `YELLOW` / `RED` | `quality`; yellow and red lower the score (−15, −40), so better-rated numbers are used first |

An account's numbers are read with one call (`GET /{account}/phone_numbers`) every
`meta_cloud.poll_interval_secs` (60 s), and **once for all msgproxy instances together**
(`nodes.poll_claimed_at`): Meta allows about 200 such calls per hour and account. A number
therefore counts as stale only after `meta_cloud.stale_after_secs` (300 s). When Meta answers
that the account is being asked too often (error codes 4, 80007, 80008), that is not counted
against the node and its numbers keep their state; a token that no longer works (190) is a
failing node like any other, and its circuit opens. A reading that failed is tried again after
15 s instead of a whole interval, and the probe of an open circuit is paced by the breaker, not
by the interval, so a failing account is noticed and found well again about as fast as a
gateway.

What is known about Meta's API was taken from Meta's published OpenAPI description
(`business-messaging-api`), Meta's sample code and its documentation pages; where those leave
something open, the code takes the reading that cannot send twice.

## Tenant-created sessions

`src/provisioning.rs`, `src/placement.rs`. A tenant whose plan allows it creates sessions itself:

1. **Limit.** The plan's `max_sessions` counts every session assigned to the tenant, its own
   and the operator's, and every creation in flight. The count is taken with the tenant's row
   locked, so concurrent requests cannot both pass it. 0 (the default, and what every plan that
   existed before has) means none.
2. **Placement.** The node with the fewest sessions among those that are enabled, have a closed
   circuit and are below their capacity; ties go to the name that sorts first, so every
   instance chooses the same. The node's place is taken under a lock of its own.
3. **Reserve, create, record, start.** The creation is written to `session_provisions` and
   committed **before** the node is asked, and no lock is held while the node works. The
   session is created on the node under a name derived from the creation's id, then recorded
   (the creation's row goes, the session's row and the audit record come, one transaction),
   then started so that it can be linked.
4. **Link.** The QR code and the pairing code are passed through from the node as they are at
   that moment; msgproxy stores neither.
5. **Delete.** On the node first; only a session that is really gone there is given up. Its row
   is **kept**, unassigned and `gone`: messages refer to it, and a message pinned to it after an
   uncertain attempt must find its session unusable, not find nothing. (A pinned message that
   does find nothing, because a row was deleted by hand, ends `unknown` at once rather than be
   routed afresh.)

No session is left on a node without an owner, whatever cuts a creation short:

| What happens | Outcome |
|---|---|
| The client hangs up, or the request times out | The creation runs in a task of its own and finishes; the session is the tenant's. |
| The node refuses, or cannot be connected to | Proof that nothing was created: the creation is forgotten. |
| The node's answer is lost (no answer in time, a failure on its side, an unreadable answer) | The session may exist there. The creation is marked given up; the poller finds the session in the node's list **by its name** and deletes it. |
| The session cannot be recorded | It is deleted on the node at once; if that fails too, as above. |
| The instance stops in the middle | A creation older than twice the node's timeout plus 30 s is given up by the next poll, then as above. |

A creation that was given up is never recorded afterwards (a slow request that comes back
finds its row marked and deletes what it created), so the poller only ever deletes sessions
nobody owns. One that is not on the node is remembered for an hour, in case the node was only
slow. A poll may list a new session before its creation is recorded: the creation takes that
row over.

A deletion asks the node first, too. An instance that does not know the session's node (it
has no key for a database node, or the node was removed) cannot conclude that the session is
gone: it gives the session up for the tenant and marks it (`delete_requested_at`), and the
poller of an instance that can reach the node deletes it there.

A tenant manages only sessions it created (`sessions.self_service`). A session the operator
assigned is somebody's existing number: the tenant sends through it and nothing else. That
includes a session another tenant created: unassigning a session, or assigning it to another
tenant, ends `self_service` for good. Errors
from a node reach the client as a summary (`the node answered HTTP 500`), never with the node's
address or its own words.

## Tenant isolation

A tenant must not be able to slow down, starve or use up what belongs to another. Four
mechanisms, from the front door inwards:

| Mechanism | Stops | Where |
|---|---|---|
| **Rate limit** (token bucket per tenant) | A tenant flooding the API | `auth::authenticate`, before the handler runs. Buckets live in the process (`src/ratelimit.rs`): with N instances a tenant can use N times its rate. |
| **Quota** (messages per UTC day / month) | Sending more than the plan | `store::accept_message`: the counters are incremented in the transaction that inserts the message, and the insert is rolled back when a counter passes its limit. Exact across instances and under concurrency (the counter row is locked). |
| **Queue cap** (messages waiting) | A backlog that grows without bound | The same transaction. Because the usage row is locked first, a tenant's requests take turns and the count is exact. |
| **Fair claim** | A backlog keeping other tenants' messages out of the dispatcher | `store::claim_messages`, below. |

A message is accepted, counted and audited in one transaction, or not at all. The order inside
it matters: the idempotency key is checked first, so a retry of an accepted request gets its
message back even when the quota is used up or the queue is full, and counts nothing.

Webhook delivery has the same protections: at most four events of one tenant per claim, tenants
taking turns, and an endpoint that fails is paused (`webhook_endpoints.paused_until`), so a dead
endpoint does not occupy the delivery workers.

The dashboard reaches the same logic as `/v1` through one type, `auth::Caller`: the tenant, its
plan, the actor for the audit log, and either the API key or the person and the role the action
needs. `/v1` builds it from the API key; `/app/v1/workspaces/{id}/…` builds it from the
person's membership of `{id}`, so the tenant of every query comes from the membership check and
never from the request. Sending a test message, setting the webhook, replaying events and
changing numbers are the `/v1` functions (`api::accept`, `api::set_webhook`,
`provisioning::create_for`, …) with a person as the caller. Each of them locks the membership
again in its transaction (`Caller::recheck`): a person removed or demoted meanwhile changes
nothing, and the audit record is written in that same transaction.

## Session health

The poller calls `GET /api/sessions` on every node each `health.poll_interval_secs` and stores,
per session: `status`, `engineLoaded`, `lastActive`, `phone`, `name`, `restriction` and
`last_seen_at` (when msgproxy last saw it in a node's list). Webhooks update `status` immediately
(`session.status`, `session.disconnected`).

A session is **eligible** only when all of these hold:

| Rule | Reason shown when it fails |
|---|---|
| Assigned to the tenant (and in the requested pool) | (not listed) |
| `status == "ready"` | `status_<status>` |
| `engineLoaded == true` | `engine_not_loaded` |
| Seen by the poller within `health.stale_after_secs` | `stale` |
| No WhatsApp restriction in force (`restriction` null or expired) | `restricted_<kind>` |
| Not cooling down (`cooldown_until` in the past) | `cooling_down` |
| The node's circuit is closed ([below](#node-circuit-breaker)) | `node_circuit_open` |
| Sends in the last minute below `limits.per_session_per_minute` | `minute_budget_exhausted` |
| Sends in the last 24 h below `limits.per_session_per_day` | `day_budget_exhausted` |
| If `health.max_idle_secs > 0`: `lastActive` within it | `idle` |

Eligible sessions get a **score** from 0 to 100, used to rank them:

```
score = 100
      − 15 × consecutive_failures            (capped at 60)
      − 30 × sends_last_24h / per_day_budget  (spreads load, protects busy numbers)
```

clamped to `[1, 100]`. Ties go to the session with fewer sends in the last minute, then the one
used least recently, then the lowest id, so the choice is deterministic.

The rules are the same for a phone number of the Cloud API, with its own measures
([Providers](#providers)): it is stale after `meta_cloud.stale_after_secs`, its minute budget is
`meta_cloud.per_number_per_minute`, it has no daily budget and no idle rule, and a yellow or
red quality rating lowers its score.

**Cooldown (the per-session breaker).** Every send outcome that blames the session (not sent, or
ambiguous with the session at fault) increments `consecutive_failures` and cools the session down
for `health.cooldown_base_secs × 2^(failures − 1)`, capped at `health.cooldown_max_secs`
(30 s, 60 s, 120 s, … 900 s with the defaults). A gateway-provided `Retry-After` /
`retryAfterSeconds` makes the cooldown at least that long. A cooldown is only ever extended,
never shortened. A successful send resets the counter and clears the cooldown.

Whenever msgproxy asks a node about one session (the `400` check below), it stores the answer
at once instead of waiting for the next poll.

## Node circuit breaker

A session cooldown protects one number. When a whole node stops answering, the circuit breaker
(`src/breaker.rs`) stops every request to it.

```
closed ──failure_threshold failures in a row──▶ open ──open period over──▶ probing
   ▲                                             ▲                           │
   └──────────────── the probe (a poll) succeeds ┼───────────────────────────┤
                                                 └──── the probe fails ──────┘
```

| | |
|---|---|
| **What counts as a failure** | A failed poll of the node's session list (no answer, an error status, an unreadable body), and a connection that could not be opened (for a send, a session start or a webhook registration). |
| **What never does** | An error of msgproxy's own database while it stores a poll's answer: the node answered. |
| **What does not** | Any answer or timeout of a send that was accepted on a connection: that is about one session, which cools down on its own. So a tenant's broken session can never open the circuit for the other tenants on the node. |
| **What resets the count** | A successful poll. |
| **Open** | For `circuit_breaker.open_secs`, doubling each time in a row up to `open_max_secs`. The node's sessions are ineligible (`node_circuit_open`); the poller does not ask it either. |
| **Probing** | The first poll after the open period. It risks no message. Success closes the circuit; failure opens it again for twice as long. |
| **Trips forgotten** | After the circuit has stayed closed for longer than `open_max_secs`. |

The state is in `nodes`, so every instance sees the same circuit, and it survives a restart.
Every instance's failures count towards the same threshold: with several instances a node that
stops answering opens its circuit that many times sooner. Raise `failure_threshold` with the
number of instances if one slow round of polls should not be enough.
The transitions are single conditional updates: of many concurrent failures exactly one opens
the circuit. Both transitions are written to the audit log (`node.circuit_opened`,
`node.circuit_closed`). `msgproxy node list` shows the circuits; `msgproxy node reset <name>`
closes one by hand.

For delivery, an open circuit only ever **removes** candidates. An unpinned message goes to a
session on another node; a pinned message waits for its own session, exactly as it does for a
cooldown.

## Session recovery

No engine survives a restart of a wa-gateway node. OpenWA marks the sessions it was running
`disconnected` when it starts and, unless its `AUTO_START_SESSIONS` is on, leaves them down
until `POST /api/sessions/{id}/start` is called. msgproxy makes that call for the sessions it
uses (`src/recovery.rs`), so a node restart heals without an operator:

1. The poller sees the node failing (a failed poll, or a refused connection), then answering
   again.
2. On that first good poll, every session that is **assigned to a tenant, linked (has a
   phone), was listed `ready` on the last good poll before the outage**, and is now
   `disconnected` without an engine, goes into recovery. "The last good poll" is exact: a poll
   stamps its instant on the node (`last_polled_at`) and on every session it lists as ready
   (`last_ready_at`). Neither stamp ever goes back, so two instances polling the same node
   cannot undo each other's, and only polls write them: a look at one session between polls
   (after a refused send, after a start) updates its state, not its stamp. A session that went
   down earlier, however shortly before the outage, was seen down by a later good poll and is
   not touched. (For an outage that began under a version without `last_polled_at`, that
   version's rule applies once: ready within `stale_after_secs` before the first failure.) The poll's result and this decision are
   one transaction, so an error or a shutdown at that moment leaves the node marked as failing
   and the next good poll decides again.
3. Each poll starts at most `recovery.starts_per_poll` of them (launching an engine is heavy;
   OpenWA paces its own auto-start the same way). A session that is `initializing` or
   `authenticating` is left to come up. One that falls back to `disconnected` is started again
   after `retry_base_secs × 2^attempts`, `max_attempts` times. An attempt is counted only for a
   start request that was actually made.
4. A session listed `ready` with an engine has recovered: messages waiting for exactly that
   session (pinned after an uncertain attempt, or sent with `session`) become due at once.
5. A session that needs a person (`qr_ready`, `action_required`, `failed`), was unassigned, or
   used all its attempts is given up on, and not tried again until it has been seen `ready`.

`recovery.restart_sessions` chooses the trigger: `after_node_outage` (the default, above),
`always` (any assigned, linked session that is `disconnected` without an engine, whatever the
cause: use it when nothing else restarts sessions and a session stopped on the node should
come back), or `never`. With `after_node_outage`, a session that goes down while its node keeps
answering is left alone: someone stopped it, or WhatsApp dropped it, and that is not msgproxy's
decision. A restart so quick that msgproxy never saw the node fail (shorter than one poll
interval, with nothing sent meanwhile) is not noticed; `always` covers that case.

Recovery never sends a message and never moves one. Every step is in the audit log
(`session.recovery_started`, `session.recovery_start`, `session.recovered`,
`session.recovery_abandoned`), and `GET /v1/sessions` shows `recovering`. The audit records,
which the tenant can read, describe a failed start without the node's address.

## Node webhook registration

Receipts, status changes and inbound messages reach msgproxy through a webhook that has to
exist on every session, on its node. With `public_url` configured msgproxy keeps it there itself
(`src/registration.rs`). After each good poll of a node it takes a few assigned sessions
(`registration.per_poll`) whose registration is due, and makes the node's list match:

| The node lists | msgproxy |
|---|---|
| no webhook with its URL | creates one: URL `<public_url>/v1/hooks/openwa/<node>`, the node's `webhook_secret`, the events `message.ack`, `message.failed`, `message.received`, `session.status`, `session.disconnected` |
| the webhook it registered, unchanged | nothing (one read, no write) |
| its webhook switched off, or with other events | sets it right |
| a webhook with its URL that it did not register (made by hand) | adopts it, and sets events and secret |
| several webhooks with its URL | keeps one, deletes the rest |
| its webhook under an earlier `public_url` | moves it to the new URL |

Two facts about OpenWA's API (read in its source) shape this. It does **not** de-duplicate:
every create adds a webhook, even for a URL already registered, and each delivers every event.
So msgproxy always lists first, and a session is claimed in the database before the node is
called, which keeps two msgproxy instances from registering it at the same moment. And it never
returns a webhook's secret: msgproxy sends the secret again whenever it cannot know the node has
the right one, and remembers what it registered as a fingerprint (a hash of URL, events and
secret, keyed with a value made from the node's API key, so the stored fingerprints give
nothing to test guesses of a secret against) so that a changed configuration registers again.

Sessions are claimed one at a time, and what follows a poll on a node (starting sessions,
registering webhooks, clean-up) gets a limited time per poll (`src/poller.rs`): the shorter of
`health.poll_interval_secs` and `registration.retry_secs` − 2 s. Every node is polled at the
same time as the others. A node that lists its sessions but hangs on everything else therefore
delays neither the other nodes nor the next poll, and a claim never runs out under the
instance still working on it; whatever was cut short continues at the next poll.

A registration is "due" when it was never done, when the fingerprint differs, or every
`registration.recheck_secs` to notice changes made on the node. A failure (the node refuses the
address: its own SSRF guard does that for private addresses unless `SSRF_ALLOWED_HOSTS` allows
msgproxy's host) is kept on the session, shown by `msgproxy session list`, and tried again after
`registration.retry_secs`. A session that is unassigned loses msgproxy's webhook; other webhooks
on the session are never touched.

## Inbound messages

A `message.received` webhook from a node becomes a `message.received` event for the tenant that
uses the session (`src/hooks.rs`), through the same outbox as status changes:

- Only one-to-one chats, and only messages from somebody else. Group, channel, status and
  broadcast messages and the account's own messages are acknowledged and dropped.
- **Once.** OpenWA's idempotency key covers a redelivery, but it differs per registered webhook,
  so two webhooks on a session would deliver one message twice. `inbound_seen` records
  `(session, WhatsApp message id)`; the insert and the event are one transaction.
- The sender's number is taken from the chat id (`<digits>@c.us`), or from OpenWA's resolved
  number; a privacy id (`…@lid`) is not a phone number and is passed on as `chat_id` only.
- Media content is never read or passed on, only its type, name and size.
- A session nobody uses, and a tenant without an endpoint (or one not subscribed to the type),
  receive nothing and nothing is stored.
- **Never refused for what it says.** OpenWA tries a webhook `retryCount` times (msgproxy
  registers 3) and then drops it, so an inbound message that is answered with an error every
  time is lost. Nothing in a message's content may therefore fail the request: NUL characters
  (which PostgreSQL stores neither as text nor in JSON) are removed, half surrogate pairs
  (which the JSON parser refuses) become U+FFFD, a field of an unexpected type is left out, and
  an id or idempotency key too long to index is remembered by its hash.
- OpenWA never sends a webhook larger than its `WEBHOOK_MAX_PAYLOAD_BYTES` (1 MiB by default,
  media beyond that are described instead of included): the receiver's limit is the same.

## Metrics

`GET /metrics` (`src/metrics.rs`) exists when `metrics.token` is set and answers its bearer
only. Two kinds of numbers:

- **Counters and a histogram** for what this process did: messages accepted, requests refused
  (by reason), send attempts (by node and outcome) and their duration, messages ended (by
  status), receipts, inbound messages, webhook deliveries, node polls, circuit openings,
  recovery steps, webhook registrations. They start at zero with the process; sum them over
  instances.
- **Gauges** for the shared state, read from the database at scrape time: queue depth, due
  messages and the age of the oldest, sessions by node and status, eligible and recovering
  sessions, node circuits, undelivered tenant events, paused endpoints. Every instance reports
  the same value: take `max`, not `sum`.

Labels are nodes, outcomes and statuses. No series is per tenant, key or recipient, so the
number of series does not grow with the number of customers, and the endpoint reveals nothing
about any one of them.

## Routing

For each message, in order:

1. **Pinned** (an earlier attempt had an ambiguous outcome): only the pinned session. If it is
   not eligible, wait and retry later; never move the message. (Pinned to a number of the
   Cloud API, it is not retried at all: it waits for Meta's webhook, see
   [Through the Cloud API](#through-the-cloud-api).)
2. **Requested session** (`session` in the request): only that one, if it belongs to the tenant.
3. **Sticky**: the session that last sent to this recipient for this tenant, if it is eligible
   and in the requested pool.
4. **Best**: the highest-ranked eligible session in the pool.

No eligible session: the message waits (`queued`, error `no_healthy_session`, or
`waiting for the session of an uncertain attempt` when pinned) and is looked at again every
`health.poll_interval_secs` (at most `dispatcher.retry_max_secs`), when new health information
has arrived, until its deadline.

A **template** is only routed to sessions whose provider has templates (the Cloud API). The
API refuses one when the pool, or the requested session, has no such session
(`template_not_supported`); if the last one is taken away while a template waits, the message
fails (`no_template_session`) instead of waiting for its deadline. It is never sent as
something else through a linked device.

After a successful send the contact is (re)bound to the session that sent it.

## Delivery semantics

msgproxy guarantees **at most once per message** towards WhatsApp. It sends
`Idempotency-Key: mp-<message id>` on every attempt. OpenWA records that key per session for
24 hours. Its rule (read in its source, `run-idempotent-send.js`): a failure the engine proves
happened before anything was sent releases the key; **any other failure inside the engine, whatever
its HTTP status,** marks the key, and every later use of it on that session answers
`409 IDEMPOTENCY_OUTCOME_UNKNOWN` instead of sending. So the HTTP status alone does not prove
"not sent" for errors raised by the engine; msgproxy only fails over where the request cannot
have reached an engine.

Each answer from the node is classified (`src/openwa.rs`, `classify`):

| Node answer | Class | msgproxy does |
|---|---|---|
| `2xx` | **sent** | `sent`, store `messageId`, reset the session's failures, bind the contact |
| connection refused / DNS / TLS failure (the request never left) | **not sent** | cool the session down, route again at once |
| `3xx` (a proxy redirected; OpenWA's API never does) | **not sent** | same |
| `400`, and the node then reports the session has **no engine** | **not sent** | same (no engine: nothing can have been sent) |
| `400`, and the session has an engine | **rejected** | `failed` (not retried anywhere, so no duplicate is possible) |
| `400`, and the node cannot be asked | **ambiguous** | see below |
| `401`, `403` (guards before the send; an engine `403` means WhatsApp refused it) | **not sent** | cool the session down, route again |
| `404` (send-text without a quoted message: the session is unknown on the node) | **not sent** | same |
| `409` with `code: ENGINE_PAGE_RELOADING` (marked nothing-sent by OpenWA) | **not sent** | cool down for `retryAfterSeconds`, route again |
| `429` (send pacing or engine throttling, both before sending) | **not sent** | cool down for `Retry-After` / `retryAfterSeconds`, route again |
| `413`, `422`, `501`, other `4xx` | **rejected** | `failed` |
| `409` with `code: IDEMPOTENCY_KEY_IN_PROGRESS` | **ambiguous** (not the session's fault) | pin, retry the same session after 5 s |
| `409` with `code: IDEMPOTENCY_OUTCOME_UNKNOWN` | **unknown** | `unknown` (final): it may have been sent |
| `409` without a code, `408`, any `5xx` except `501`, a timeout or broken connection after the request left | **ambiguous** | pin to this session, retry it with the same key when it is eligible again |

Only **not sent** moves to another number. **Ambiguous** never does: the retry on the same
session either sends (OpenWA had released the key) or answers `IDEMPOTENCY_OUTCOME_UNKNOWN`.
A message explicitly sent to one `session` never moves either; it waits for that session's
cooldown.

Unpinned messages fail after `dispatcher.max_attempts` attempts (`too_many_attempts`); pinned
messages keep retrying their session until the deadline.

### Through the Cloud API

The Cloud API has **no idempotency key**: the same request sent twice is two messages. So the
rule changes where it has to: an attempt whose outcome is not known is **never repeated**, on
that number or any other.

Meta answers a send with the message's id or with an error object, and says to go by the
error's `code`, not by the HTTP status (`src/meta.rs`, `classify`):

| Meta's answer | Class | msgproxy does |
|---|---|---|
| `2xx` with a message id | **sent** | `sent`, store the id (`wamid…`) |
| connection refused / DNS / TLS failure | **not sent** | cool the number down, route again |
| an error about **who is sending**, checked before anything is sent: the token (0, 190), permissions (3, 10, 200–299), policy (368), rate limits (4, 80007, 130429, 131048), the account or the number (131005, 131031, 131042, 131045, 131057, 131064, 133000–133999 such as *not registered*; 100 with subcode 33, *the object does not exist*: a number removed at Meta) | **not sent** | cool the number down, route again: another number may send it |
| an error about **the message**: a parameter (100, 131008, 131009, 135000), the recipient (131021, 131026, 131030, 130472, 131050), the customer-service window (131047), the per-recipient marketing limit (131049) and rate limit (131056: too many messages to this one recipient), the type or media (131051–131053), a template (132000–132999) | **rejected** | `failed`: it would be refused through any number, or (131056) the limit is one recipient's and must not take the number away from everybody else |
| an error of **Meta's own** (1, 2, 131000, 131016, 133004) | **uncertain** | see below |
| a code msgproxy does not know, whatever the HTTP status | **uncertain** | see below |
| no error object: a `2xx` without a message id, a proxy's page, a timeout, a broken connection after the request left | **uncertain** | see below |

**Uncertain** is settled by Meta, not by a retry. Every send carries msgproxy's id of the
message as `biz_opaque_callback_data`, and Meta returns it in the message's status webhooks:

1. The message is pinned to the number and waits `meta_cloud.confirm_secs` (120 s). It is not
   sent again, and not through another number.
2. A status webhook with that id settles it: the message becomes `sent` (or `delivered`,
   `read`, `failed`) and gets Meta's id (`store::apply_provider_status`).
3. Without one, the message ends `unknown`: it was sent once at most, and the tenant decides.
   If the webhook comes later after all, `unknown` is corrected to what happened.

The same holds for a message taken over from a worker that stopped after choosing a number:
nobody knows whether its request reached Meta, so it waits for the webhook and is not sent.
The webhook also covers the opposite race: a status that arrives before msgproxy has recorded
the answer to its own send finds the message by that id, and the late answer changes nothing
back.

A free-form text outside the 24-hour customer-service window is not refused when it is sent:
Meta accepts it and reports the failure afterwards (131047), so the message goes
`sent → failed` with that reason. Outside the window only a template is delivered. msgproxy
does not track the window itself: it cannot know of conversations it did not see, and a wrong
guess would refuse messages Meta would have delivered.

**Deadline.** Every message has `expires_at = created_at + ttl` (default
`limits.message_ttl_secs`, at most 12 h so pinned retries always fall inside OpenWA's 24 h key
window). At the deadline a waiting message becomes `failed` (`expired`), or `unknown` if it was
pinned.

**Statuses**

```
queued ─▶ sending ─▶ sent ─▶ delivered ─▶ read
   ▲         │         └──────────────▶ failed   (WhatsApp reported failure: message.failed)
   └─────────┤
             ├─▶ failed    (rejected, or expired while not pinned)
             └─▶ unknown   (IDEMPOTENCY_OUTCOME_UNKNOWN, or expired while pinned)
```

Receipts only move a message forward (`sent → delivered → read`); a late `delivered` after `read`
is ignored.

**Duplicates, end to end.** Four places could send or report something twice; each has its own
guard:

| Where | Guard |
|---|---|
| A client retries a request | `Idempotency-Key`: unique per tenant, so concurrent retries queue one message. Without a key: the optional duplicate window (`limits.dedupe_window_secs`). |
| msgproxy retries a send | The rules above: only the same session, with the same `mp-<message id>` key; through the Cloud API, never. |
| The gateway redelivers a webhook | `webhook_events`: each `X-OpenWA-Idempotency-Key` is applied once. |
| Meta redelivers a webhook | A status only moves a message forward, so applying it again changes nothing; an inbound message is recorded once per number (`inbound_seen`). |
| msgproxy redelivers an event to a tenant | Delivery is at least once by design; every delivery of an event carries the same `X-Msgproxy-Event-Id` for the receiver to drop repeats. |

## Queue

`messages` is the queue. A dispatcher worker claims a batch in one statement:

```sql
WITH candidates AS (
    SELECT c.*, row_number() OVER (PARTITION BY t.id ORDER BY c.next_attempt_at, c.id) AS turn
      FROM tenants t
     CROSS JOIN LATERAL (                       -- each tenant's oldest due messages
           SELECT id, status AS prev_status, next_attempt_at FROM messages m
            WHERE m.tenant_id = t.id
              AND ((status = 'queued'  AND next_attempt_at <= now)
                OR (status = 'sending' AND locked_until    <  now))
            ORDER BY next_attempt_at, id
            LIMIT batch FOR UPDATE OF m SKIP LOCKED) c),
due AS (SELECT id, prev_status FROM candidates
         ORDER BY turn, next_attempt_at, id LIMIT batch)
UPDATE messages SET status = 'sending', locked_until = now + lease, lease_id = gen_random_uuid()
  FROM due WHERE messages.id = due.id
RETURNING …
```

(In the real statement the due messages and the expired leases are two lateral subqueries, each
in the order of its own partial index, `messages_tenant_due` and `messages_tenant_leased`, so a
tenant's lookup stops after one batch of rows however deep its backlog is. The queue cap counts
the same two indexes. The earlier indexes on all tenants together were dropped: with both
present the planner could choose the global one and walk every tenant's queue to find one
tenant's rows.)

**Tenants take turns** (`turn`): a batch takes every tenant's oldest due message first, then
every tenant's second oldest, and so on until it is full. A tenant with a backlog of any size
therefore never keeps another tenant's message out of a batch, a tenant alone still fills whole
batches, and when there are more tenants than slots the ones whose oldest message has waited
longest go first. The claim touches each tenant once (two index probes for a tenant with
nothing due), which is fine for thousands of tenants; see the known limits below.

Every later write about the message (`session_id` before the call, the outcome after it) carries
`WHERE lease_id = <the claim's lease>`. A worker that lost its lease therefore cannot send (the
pre-send write fails and it stops) or overwrite the new holder's result.

A crashed worker's messages come back when their lease expires. Because a crashed worker may have
already called the node, a reclaimed `sending` message is treated as **pinned** if it had a
session assigned: the retry goes to the same session with the same key. `dispatcher.lease_secs`
must exceed every node's `timeout_secs` by at least 5 s (checked at start).

Messages of one batch are processed concurrently. Send budgets are read before the attempt is
written, so concurrent workers can exceed a per-minute budget by at most the number of messages
in flight for that session.

Known limits:

- A receipt that arrives before msgproxy has stored the `messageId` of a `201` (a few
  milliseconds) is not applied.
- A worker processes a batch to the end before it claims again, so a message can wait behind
  the slowest send of every busy worker (at most a node's `timeout_secs`). Fair claiming
  bounds how much of a batch one tenant gets, not how long its sends take.
- The fair claim visits every tenant. With tens of thousands of tenants it should start from
  the tenants that have due messages instead.

## Tenant webhooks

Events for tenants go through a transactional outbox (`src/events.rs`, `src/webhooks.rs`):

1. **Record.** The statement that changes a message's status (`sent`, `delivered`, `read`,
   `failed`, `unknown`) and the insert of the event run in **one transaction**. A status change
   is never reported without having happened and never happens without its event. A worker that
   lost its lease writes neither. Nothing is recorded for a tenant without an endpoint, or for
   an event type the endpoint does not subscribe to; for a disabled endpoint the event is
   stored as `skipped`.
2. **Deliver.** Delivery workers claim due events with a lease, like the dispatcher claims
   messages, and `POST` them, signed (`X-Msgproxy-Signature`: HMAC-SHA256 over
   `<timestamp>.<body>`). `2xx` → `delivered`; anything else → retried after
   `retry_base_secs × 2^(attempt−1)` (at most `retry_max_secs`) until `max_attempts`, then
   `failed`. Each request is logged in `tenant_event_deliveries`.
3. **Replay.** Any stored event can be scheduled again (`POST /v1/events/{id}/replay`,
   `POST /v1/events/replay`, `msgproxy webhook replay`): `status = pending`, attempts back to
   zero, `replays + 1`. The event keeps its id and its payload, so a receiver that already has
   it can tell.

Everything that writes a tenant's events locks the endpoint row first and the events after it
(recording a delivery, disabling or removing the endpoint, a replay), so these cannot deadlock.

Delivery is at least once: an event whose worker died is delivered again when its lease
expires, and a replay repeats on purpose. The event id is the receiver's key for dropping
repeats.

**The endpoint URL is hostile input.** A tenant chooses it, and msgproxy runs inside the
operator's network. Unless the operator allows otherwise, msgproxy only connects to public
addresses:

- The URL must be `https`, without credentials; IP literals and names like `localhost` are
  checked when it is stored.
- At every delivery the name is resolved by a resolver that drops private, loopback,
  link-local, carrier-NAT, documentation, multicast and reserved addresses (IPv4, IPv6, and
  IPv4 carried inside IPv6: mapped, NAT64, 6to4), and the connection is made to what remains.
  A name that resolves to an internal address later, or to both kinds, does not get through.
- Redirects are never followed, and no HTTP proxy is used (a proxy would resolve the name
  itself).
- A name that does not exist and a name that exists only inside the operator's network give
  the tenant the same error, so the error cannot be used to map the network.

## Audit log

`audit_log` records who did what (`src/audit.rs`):

| Actor | Recorded |
|---|---|
| `api_key` (a client) | Every request that changes something: `message.create`, `webhook.set`, `webhook.rotate_secret`, `webhook.delete`, `event.replay`, `events.replay`. With the key's id and prefix, the client address and the request id. |
| `operator` (the CLI) | `tenant.create`, `tenant.set_plan`, `tenant.suspend`, `tenant.reinstate`, `tenant.delete`, `plan.set`, `plan.delete`, `key.create`, `key.revoke`, `session.assign`, `session.unassign`, `node.add`, `node.update`, `node.remove`, `node.enable`, `node.disable`, `node.circuit_reset`, `user.operator_grant`, `user.operator_revoke`, `user.disable`, `user.enable`, `database.after_restore`, and the webhook commands. With the operating-system user (`--operator` / `MSGPROXY_OPERATOR` overrides it). |
| `operator` (the Console) | The same actions as the CLI, through the same code (`src/ops.rs`), with the user's id and address; also `operator.login`, `console.read` (every read, with its path), `tenant.view_as` and `message.text_viewed` (in the tenant's log), `backup.request` and `database.restore_reviewed` ([console-api.md](console-api.md#audit)). |
| `system` (msgproxy) | `node.circuit_opened`, `node.circuit_closed`, `session.recovery_*`, `session.recovered`. |

An API or CLI record is written in the transaction that makes the change: there is no change
without its record, and no record of a change that was rolled back. Refused requests and reads
are not recorded (they are in the logs), except the Console's: an operator's reads are recorded
before they are answered. Message text, API keys and secrets are never written;
the recipient number is. Of a webhook URL only the origin is kept (a path or query may carry a
token), and a node's address never appears in a record a tenant can read: failures are
summarised (`could not connect to the node`).

The client address is the connection's, or, behind `trusted_proxy_hops` reverse proxies, the
entry that many places from the right of `X-Forwarded-For`. Anything further left was written
by the client and is not believed.

Tenants read their own records (`GET /v1/audit-logs`); records that belong to no tenant
(plans, nodes) are for operators (`msgproxy audit list`, the Console's audit page). Deleting a
tenant deletes its records; the `tenant.delete` record itself belongs to no tenant. Records older than
`audit.retention_days` are deleted.

## Graceful shutdown

On `SIGTERM` or Ctrl-C (`src/server.rs`):

1. **Drain.** `/readyz` answers `503 draining`; everything keeps working for
   `shutdown.drain_delay_secs`, so a load balancer can stop routing here first.
2. **Stop taking work.** The listener closes; requests already received are answered. Workers
   stop claiming. A message or event that was claimed but whose request has not started goes
   back to the queue at once, unchanged (a taken-over message keeps its pin). A request that is
   on the wire is waited for, so its answer is recorded and the message does not become
   uncertain.
3. **Give up.** After `shutdown.grace_secs` whatever still runs is abandoned.

Step 3 loses nothing, by the same rules as a crash: an abandoned message keeps its lease, and
whoever takes it over when the lease expires retries only the session it was sent to, with the
same idempotency key. What graceful shutdown adds is that this is the exception: normally
every send in flight gets its answer, and nothing waits for a lease to expire. That needs
`grace_secs` to exceed the slowest node's `timeout_secs` (checked at start, with a warning) and
the container to be given at least `drain_delay_secs + grace_secs` before it is killed
(`docs/operations.md`).

A second signal exits at once.

## Webhooks from OpenWA

`POST /v1/hooks/openwa/{node}`, one URL per node, configured on each session in wa-gateway with
the node's `webhook_secret`:

1. Reject unless `X-OpenWA-Signature` equals `sha256=` + hex(HMAC-SHA256(secret, raw body)),
   compared in constant time.
2. De-duplicate on `X-OpenWA-Idempotency-Key`.
3. `message.ack` / `message.failed`: advance the message found by `(session, messageId)`.
   `session.status` / `session.disconnected`: update the session's status.
   Other events: acknowledged and ignored.

## Webhooks from Meta

`GET` and `POST /v1/hooks/meta/{node}` (`src/meta_hooks.rs`), for nodes of provider
`meta-cloud`.

- **Verification.** When the callback URL is entered in the Meta app, Meta asks for it with
  `hub.mode=subscribe`, the verify token the operator chose and a challenge; msgproxy answers
  the challenge (as plain text) if the token is the node's, and `403` otherwise.
- **Signature.** Every notification is signed with the app's secret (the node's
  `webhook_secret`): `X-Hub-Signature-256: sha256=<HMAC-SHA256 of the raw body>`. Anything
  else is refused (`401`).
- **What is read.** The `messages` field: `statuses` (what became of sent messages) and
  `messages` (what arrived on a number). Template reviews, quality changes and account alerts
  are acknowledged and ignored; a number's standing is read by the poller.
- **Always `200`.** Meta treats everything else as not received and delivers again for up to
  seven days, possibly more than once and out of order, up to a thousand updates in a request
  of up to 3 MB. So statuses are applied forward only, inbound messages once per number, a
  whole notification in one transaction, and nothing in a notification's content can turn the
  answer into an error.
- **Several accounts, one URL.** A Meta app has one callback URL. An entry for another
  business account is applied to the node of that account if it belongs to the same app (the
  same secret signed the request), and ignored otherwise.
- **Inbound.** Messages from people to a number become `message.received` events in the same
  shape as from a gateway. A group's message and a notice of the system are not passed on. A
  user who is known to the business only by an id (Meta's user names) has no `from`; the id is
  the `chat_id`.

## Security

- Client keys: `mpk_` + 32 random bytes (hex). Only the SHA-256 is stored.
- Node API keys and webhook secrets live in the config file, or sealed in the database
  ([Nodes](#nodes)); never in the clear in the database, and never in logs or audit records.
- The webhook endpoints accept nothing without a valid signature (a gateway's secret, or the
  Meta app's secret).
- A Cloud API access token is only ever sent to the node's configured address: redirects are
  not followed, and the paging links in Meta's answers are not requested.
- Request bodies are capped at 64 KiB.
- Webhook signing secrets (`whsec_…`) are stored as given, because signing needs them; they are
  shown once, on creation and on rotation, and never appear in the audit log or in logs.
- msgproxy only connects to public addresses for tenant webhooks (see
  [Tenant webhooks](#tenant-webhooks)).
- A tenant only ever reads its own messages, sessions, events and audit records: every query
  for a client filters by the tenant of its API key.
- The dashboard's App (`web/`) is static files on the same origin as `/app/v1`: it holds no
  secret, keeps the login only in the `HttpOnly` cookie (never in storage), sends the login's
  `X-CSRF-Token` with every change, reads e-mailed tokens from the URL fragment and removes them
  from the address bar at once. nginx serves it with a Content-Security-Policy that allows
  nothing from other origins ([operations.md](operations.md#the-app-web)).
