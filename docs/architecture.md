# msgproxy: architecture

```
 client ──Bearer mpk_…──▶ API (axum) ──insert──▶ messages (PostgreSQL, the queue)
                                                     │  claim: FOR UPDATE SKIP LOCKED + lease
                                                     ▼
                         sessions ◀──health──  Dispatcher ──send-text──▶ wa-gateway node(s)
                            ▲                    │ router                    │
                            │                    └─ sticky contacts          │
                 Poller ────┘ GET /api/sessions (every poll_interval)        │
                 Webhook receiver ◀── POST /v1/hooks/openwa/{node} (HMAC) ───┘
```

One binary runs every component (`msgproxy serve`). Several instances can share one database:
queue claims use row locks, and the poller is idempotent.

## Data model

| Table | Holds |
|---|---|
| `tenants` | Customers. Everything below belongs to one. |
| `api_keys` | Client keys: prefix (shown) and SHA-256 of the full key. Revocable. |
| `sessions` | One row per OpenWA session on a node: owner tenant (nullable: unassigned sessions are never used), pool, the health inputs synced from the node and the counters msgproxy keeps. Unique on `(node, remote_id)`. |
| `contacts` | Sticky routing: `(tenant, recipient) → session`. |
| `messages` | The queue and the record: request, status, chosen session, pin flag, attempts, lease, deadline, provider message id, last error. Unique on `(tenant, idempotency_key)`. |
| `message_attempts` | One row per send to a node, with the classified outcome. The source for per-session budgets. |
| `webhook_events` | `(node, X-OpenWA-Idempotency-Key)` already processed, for de-duplication. |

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

**Cooldown (circuit breaker).** Every send outcome that blames the session (not sent, or
ambiguous with the session at fault) increments `consecutive_failures` and cools the session down
for `health.cooldown_base_secs × 2^(failures − 1)`, capped at `health.cooldown_max_secs`
(30 s, 60 s, 120 s, … 900 s with the defaults). A gateway-provided `Retry-After` /
`retryAfterSeconds` makes the cooldown at least that long. A cooldown is only ever extended,
never shortened. A successful send resets the counter and clears the cooldown.

Whenever msgproxy asks a node about one session (the `400` check below), it stores the answer
at once instead of waiting for the next poll.

## Routing

For each message, in order:

1. **Pinned** (an earlier attempt had an ambiguous outcome): only the pinned session. If it is
   not eligible, wait and retry later; never move the message.
2. **Requested session** (`session` in the request): only that one, if it belongs to the tenant.
3. **Sticky**: the session that last sent to this recipient for this tenant, if it is eligible
   and in the requested pool.
4. **Best**: the highest-ranked eligible session in the pool.

No eligible session: the message waits (`queued`, error `no_healthy_session`, or
`waiting for the session of an uncertain attempt` when pinned) and is looked at again every
`health.poll_interval_secs` (at most `dispatcher.retry_max_secs`), when new health information
has arrived, until its deadline.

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

## Queue

`messages` is the queue. A dispatcher worker claims a batch in one statement:

```sql
UPDATE messages SET status = 'sending', locked_until = now + lease, lease_id = gen_random_uuid()
WHERE id IN (SELECT id FROM messages
             WHERE (status = 'queued'  AND next_attempt_at <= now)
                OR (status = 'sending' AND locked_until    <  now)
             ORDER BY next_attempt_at
             LIMIT batch FOR UPDATE SKIP LOCKED)
RETURNING …
```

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

Known limit (M2): a receipt that arrives before msgproxy has stored the `messageId` of a `201`
(a few milliseconds) is not applied.

## Webhooks from OpenWA

`POST /v1/hooks/openwa/{node}`, one URL per node, configured on each session in wa-gateway with
the node's `webhook_secret`:

1. Reject unless `X-OpenWA-Signature` equals `sha256=` + hex(HMAC-SHA256(secret, raw body)),
   compared in constant time.
2. De-duplicate on `X-OpenWA-Idempotency-Key`.
3. `message.ack` / `message.failed`: advance the message found by `(session, messageId)`.
   `session.status` / `session.disconnected`: update the session's status.
   Other events: acknowledged and ignored.

## Security

- Client keys: `mpk_` + 32 random bytes (hex). Only the SHA-256 is stored.
- Node API keys and webhook secrets live in the config file, never in the database or logs.
- The webhook endpoint accepts nothing without a valid signature.
- Request bodies are capped at 64 KiB.
