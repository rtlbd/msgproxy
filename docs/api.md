# msgproxy API (v1)

Base URL: wherever `msgproxy serve` listens (default `:8080`). JSON in, JSON out.

## Authentication

Every `/v1` route except the OpenWA webhook needs a tenant API key:

```
Authorization: Bearer mpk_<64 hex characters>
```

Create keys with `msgproxy key create --tenant <name>`; the key is printed once. A missing,
malformed, unknown or revoked key answers `401`.

Every response carries `X-Request-Id`. Send your own (`X-Request-Id`, 1–64 characters of
`[A-Za-z0-9._-]`) and msgproxy uses it, in the response and in the [audit log](#get-v1audit-logs);
otherwise it generates one.

## Limits

Each tenant is on a **plan** (`msgproxy plan list`; new tenants start on `default`). A plan sets:

| Limit | Refusal | Meaning |
|---|---|---|
| Requests per minute, with a burst | `429 rate_limited` | Every authenticated request takes one token from the tenant's bucket; the bucket holds `burst` tokens and refills at the per-minute rate. Counted per tenant (all its keys together), on every `/v1` route. |
| Messages per UTC day and per UTC calendar month | `429 quota_exceeded` | Messages **accepted** (`202`). A retry that returns an existing message, and any refused request, counts nothing. A message that later fails still counts. |
| Messages waiting at once | `429 queue_full` | Messages that are `queued` or `sending`. Send again when some have gone out. |

Every `429` has a `Retry-After` header in seconds: until the next token, until the quota period
ends (midnight UTC, or the first of the month), or a short pause for a full queue.

When the plan has a rate limit, every response to an authenticated request also has:

| Header | |
|---|---|
| `X-RateLimit-Limit` | The plan's requests per minute |
| `X-RateLimit-Remaining` | Requests that can be made right now without waiting |
| `X-RateLimit-Reset` | Seconds until the bucket is full again |

One tenant reaching any of these limits changes nothing for the others. `GET /v1/usage` shows
where a tenant stands.

## Errors

```json
{ "error": { "code": "invalid_recipient", "message": "`to` must be a phone number …" } }
```

| Status | `code` | When |
|---|---|---|
| `401` | `unauthorized` | No valid API key |
| `404` | `not_found` | Unknown message, event, route or node; no webhook endpoint configured |
| `413` | `payload_too_large` | A request body over 64 KiB |
| `409` | `webhook_not_configured`, `webhook_disabled` | A replay was asked for, but there is no enabled endpoint to send to |
| `422` | `invalid_content`, `invalid_template`, `template_not_supported` | Neither or both of `text` and `template`; a template that is not well formed; a template for a pool or session without a number of the official API |
| `403` | `not_self_service` | The session was assigned by the operator, or is a number of the official API: the tenant may send through it, not manage it |
| `409` | `qr_not_available`, `pairing_not_available`, `session_not_startable`, `session_busy` | The session is not in a state for what was asked ([Sessions](#sessions)) |
| `429` | `session_limit` | The plan allows no more sessions |
| `503` | `no_node_available` | No gateway node can take another session right now |
| `503` | `node_unavailable` | The session's gateway node did not answer, or answered an error |
| `409` | `event_in_delivery` | The event is being delivered right now; try again in a moment |
| `429` | `rate_limited` | More requests than the plan's rate ([Limits](#limits)) |
| `429` | `quota_exceeded` | The plan's daily or monthly message quota is used up |
| `429` | `queue_full` | Too many of the tenant's messages are waiting |
| `422` | `invalid_body` | Not JSON, missing `to`/`text`, or an unknown field |
| `422` | `invalid_recipient` | `to` is not an international phone number |
| `422` | `invalid_text` | `text` empty or longer than 4096 characters |
| `422` | `invalid_pool` | `pool` not `[a-z0-9][a-z0-9-]{0,62}` |
| `422` | `invalid_routing` | Both `session` and `pool` given |
| `422` | `unknown_session` | `session` is not one of the tenant's sessions |
| `422` | `invalid_ttl` | `ttl_seconds` outside 30–43200 |
| `422` | `invalid_idempotency_key` | Not 1–255 printable ASCII characters |
| `422` | `idempotency_key_reused` | The key was used for a different request |
| `422` | `invalid_phone` | Not an international phone number (pairing code) |
| `422` | `invalid_url` | A webhook URL that is not allowed (see [`PUT /v1/webhook`](#put-v1webhook)) |
| `422` | `invalid_events` | An unknown event type |
| `422` | `invalid_statuses`, `invalid_range`, `invalid_limit`, `invalid_after` | A bad bulk-replay request |
| `422` | `invalid_query` | A bad query parameter |
| `500` | `internal` | Logged on the server |

## `POST /v1/messages`

Queues a message: a text, or a message template of the official API. msgproxy chooses the
session, unless you name one.

```bash
curl -sS -X POST "$MP/v1/messages" \
  -H "Authorization: Bearer $MP_KEY" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: order-1042-confirmation' \
  -d '{"to": "+8801712345678", "text": "আপনার অর্ডার #1042 নিশ্চিত হয়েছে।"}'
```

| Field | Type | |
|---|---|---|
| `to` | string, required | Phone number in international format. `+`, spaces, `-`, `.`, `(`, `)` are ignored: `+880 1712-345678` → `8801712345678`. 8–15 digits, not starting with `0`. |
| `text` | string | 1–4096 characters, not only whitespace. Exactly one of `text` and `template` is given. |
| `template` | object | A message template instead of a text ([below](#templates)). |
| `session` | uuid | Send only through this session (an `id` from `GET /v1/sessions`). The message waits for it; it never moves to another number. |
| `pool` | string | Choose among the tenant's sessions in this pool. Default `default`. Not with `session`. |
| `ttl_seconds` | integer | Give up after this long. 30–43200, default from the server (`limits.message_ttl_secs`, 3600). |

`Idempotency-Key` (optional header): retrying with the same key and the same request returns the
same message with `200` instead of queueing another. "The same request" compares the normalised
`to`, `text`, `template`, `session`, `pool` and `ttl_seconds`. A different request with a used key answers
`422 idempotency_key_reused`. Keys are scoped to the tenant and never expire. Several requests
with the same key at the same moment still queue exactly one message.

**Without a key**, two identical requests are two messages, unless the server sets a duplicate
window (`limits.dedupe_window_secs`, off by default). With a window, an identical request from
the same tenant within it returns the earlier message instead of queueing a second one. If the
earlier message ended `failed` (it was not delivered), the new request is accepted as a new
message. Requests that carry an `Idempotency-Key` are not affected by the window.

**`202 Accepted`** (new) or **`200 OK`** with the header `Idempotent-Replayed: true` (an existing
message was returned: nothing new was queued, and nothing counted against a quota), with the
message:

```json
{
  "id": "1a41a96c-dbf3-4b85-8757-2a0524deae03",
  "status": "queued",
  "to": "8801712345678",
  "pool": "default",
  "session": null,
  "attempts": 0,
  "provider_message_id": null,
  "error": null,
  "idempotency_key": "order-1042-confirmation",
  "template": null,
  "created_at": "2026-11-28T10:00:00.123Z",
  "updated_at": "2026-11-28T10:00:00.123Z",
  "sent_at": null,
  "expires_at": "2026-11-28T11:00:00.123Z"
}
```

`template` is the template's name for a template message, `null` for a text. The text of a
message and a template's parameters are not returned.

### Templates

A message template is one that was created and approved for the WhatsApp Business Account at
Meta. It exists only on the official API, so a template needs a session of provider
`meta-cloud` (`GET /v1/sessions` → `provider`) in the pool it is sent to:

```bash
curl -sS -X POST "$MP/v1/messages" \
  -H "Authorization: Bearer $MP_KEY" -H 'Content-Type: application/json' \
  -d '{"to": "+8801712345678", "pool": "official",
       "template": {"name": "order_update", "language": "en_US",
         "components": [{"type": "body", "parameters": [{"type": "text", "text": "A-17"}]}]}}'
```

| Field | Type | |
|---|---|---|
| `template.name` | string, required | The template's name: letters, digits and `_`. |
| `template.language` | string, required | The language it was created in: `en`, `en_US`, `bn`, … |
| `template.components` | array of objects | The parameters, in the Cloud API's own form (`header`, `body` and `button` components with their `parameters`). msgproxy passes them on unchanged; a template without parameters needs none. |

`422 template_not_supported` when the pool (or the `session` named) has no number of the
official API. A template Meta does not know, or parameters that do not fit it, are refused by
Meta when the message is sent: the message ends `failed`, with Meta's reason in `error`.

**When a template is needed.** Through the official API, a free-form `text` is only delivered
within 24 hours of the recipient's last message to that number (the customer-service window).
Outside it Meta accepts the text and then reports it as failed: the message goes `sent`, then
`failed` with `error` `meta 131047: Re-engagement message …`. To write first, or after a day
of silence, send a template. Linked devices (provider `openwa`) have no such window and no
templates.

## `GET /v1/messages/{id}`

The message as above, current state. `404` for another tenant's message.

| `status` | Meaning | Final |
|---|---|---|
| `queued` | Waiting for a session or a retry. `error` says why. | no |
| `sending` | A worker is sending it now. | no |
| `sent` | The gateway accepted it; `session` and `provider_message_id` are set. | no |
| `delivered` | WhatsApp delivered it to the phone. | no |
| `read` | The recipient read it. | yes |
| `failed` | Not sent: refused (`error` has the gateway's reason), `expired`, or `too_many_attempts`. Also when WhatsApp reported a failure after `sent`. | yes |
| `unknown` | It **may** have been sent: the gateway could not tell, or msgproxy's database was restored from a backup taken before the message went (`error` says so). Check the chat before sending it again with a new key. | yes, with one exception: through the official API, a status Meta reports later still corrects it (to `sent`, `delivered`, `read` or `failed`) |

`delivered` and `read` need the provider's webhook (see below). A message that stays `sent` was
accepted by the gateway; receipts may simply not have arrived.

Through the official API a message is **never sent a second time** once it may have gone out:
there is nothing like an idempotency key there. If the answer to a send is lost, the message
stays `queued` (`error`: `the last attempt may have been sent: waiting for the provider to
confirm it`) until Meta's webhook says what became of it, and ends `unknown` after about two
minutes without one.

`session.phone` is the WhatsApp number that sent (or will retry) the message.

## `GET /v1/sessions`

The tenant's sessions with their health, every pool:

```json
{
  "sessions": [
    {
      "id": "96082fc6-af35-476a-90db-74b977eb66d3",
      "node": "node-1",
      "provider": "openwa",
      "remote_id": "f0aa6102-6781-45c8-a637-5879a893b288",
      "pool": "default",
      "name": "sales-01",
      "phone": "8801712345678",
      "status": "ready",
      "quality": null,
      "engine_loaded": true,
      "eligible": true,
      "score": 97,
      "reasons": [],
      "recovering": false,
      "webhook_registered": true,
      "consecutive_failures": 0,
      "sent_last_minute": 2,
      "sent_last_day": 113,
      "cooldown_until": null,
      "last_active_at": "2026-11-28T09:59:41.000Z",
      "last_seen_at": "2026-11-28T10:00:02.511Z",
      "last_success_at": "2026-11-28T09:59:40.870Z"
    }
  ]
}
```

`reasons` lists why a session is not `eligible`: `status_<status>`, `engine_not_loaded`,
`stale`, `restricted_<kind>`, `cooling_down`, `minute_budget_exhausted`,
`day_budget_exhausted`, `idle`, `node_not_configured`, `node_disabled` (the operator took the
node out of use), `node_circuit_open` (the session's node does not answer; see [architecture.md](architecture.md#node-circuit-breaker)). The rules and the
score are in [architecture.md](architecture.md#session-health).

`provider` is `openwa` for a WhatsApp account linked as a device on a gateway, `meta-cloud` for
a phone number of the official Cloud API (`null` while the session's node is not configured).
For a `meta-cloud` session, `remote_id` is the phone number id, `name` the verified business
name, `status` is `ready` or the number's status at Meta (`pending`, `banned`, `restricted`,
`not_on_cloud_api`, …), `quality` is Meta's quality rating (`green`, `yellow`, `red`; better
rated numbers are used first), a number Meta blocks from sending shows `restricted_blocked`,
`sent_last_day` is always 0 (no daily budget is kept; Meta's messaging limits apply), and
`engine_loaded`, `recovering` and `webhook_registered` do not apply. Only a `meta-cloud`
session sends templates.

`recovering` is `true` while msgproxy is starting the session again after its node restarted
([architecture.md](architecture.md#session-recovery)).

`webhook_registered` is `true` when msgproxy has registered its webhook on the gateway for this
session, so that receipts and inbound messages arrive. It is `false` when the operator registers
webhooks by hand, or when the registration has not succeeded yet.

`self_service` is `true` for a session the tenant created itself (below), `false` for one the
operator assigned, including one another tenant created and the operator then gave to this
one. `GET /v1/sessions/{id}` returns one session in the same shape.

## Sessions

A tenant whose plan allows it (`GET /v1/usage` → `sessions.limit`; 0 by default) can add WhatsApp
numbers itself: create a session, link a phone to it, and send through it.

```
POST /v1/sessions              → 201, status "qr_ready"   (created on a node and started)
GET  /v1/sessions/{id}/qr      → the QR code to scan      (or POST …/pairing-code)
        … the phone scans it: WhatsApp → Linked devices → Link a device …
GET  /v1/sessions/{id}         → status "ready", eligible true: messages can go through it
```

Only sessions the tenant created can be linked, restarted or deleted by it
(`403 not_self_service` otherwise).

### `POST /v1/sessions`

| Field | Type | |
|---|---|---|
| `pool` | string | The pool the session sends for. Default `default`. |

Creates a session on the gateway node with the fewest sessions that is in use, answering and
below its capacity, and starts it. **`201 Created`** with the session; `429 session_limit` when
the plan allows no more (sessions the operator assigned, and sessions being created right now,
count too); `503 no_node_available` when no node can take one; `409 workspace_deleting` while
the workspace is being deleted (a session the node was still creating when the deletion began
is deleted on the node again, with the same answer).

A creation runs to its end once the node has been asked, whatever happens to the request. If
the request is cut off or times out, look at `GET /v1/sessions` before asking again: the
session may be there. If the node failed while creating it (`503 node_unavailable`), nothing
is left behind: msgproxy removes from the node whatever the node created after all.

### `GET /v1/sessions/{id}/qr`

```json
{ "qr_code": "data:image/png;base64,iVBORw0KGgo…", "status": "qr_ready" }
```

The QR code as the gateway shows it at this moment, a PNG in a `data:` URL: put it in an
`<img src>`. WhatsApp replaces the code every 20 seconds or so: fetch it again while the
session is not `ready`. `409 qr_not_available` while there is none: the session is not started,
not ready for one yet (ask again in a moment), or already linked.

### `POST /v1/sessions/{id}/pairing-code`

```json
{ "phone": "+8801712345678" }      →      { "pairing_code": "ABCD1234", "status": "qr_ready" }
```

For linking without a camera: on the phone, WhatsApp → Linked devices → Link a device → *Link
with phone number instead*, and type the code. `phone` is the number of the phone being linked.
`409 pairing_not_available` when the session is not waiting to be linked, or the number already
belongs to another session.

> Ask for a code only for a number that is **not** linked to another gateway session. With the
> gateway's default engine, WhatsApp has been seen to unlink a number's existing linked device
> when a pairing code is requested for it.

### `POST /v1/sessions/{id}/start`

Starts the session again: for a fresh QR code after one was not scanned in time, or after the
session stopped. Answers the session. `409 session_not_startable` when it is already started
or starting, or its node is at capacity.

### `DELETE /v1/sessions/{id}`

Deletes the session on its gateway node, which unlinks the phone, and gives it up (`204`).
Messages waiting for exactly that session are not moved to another number: they wait, and end
`failed` (or `unknown`, if an attempt through it was uncertain) at their deadline.
`409 session_busy` while the gateway is starting or stopping the session: try again in a moment.
`503 node_unavailable` when the node does not answer: nothing was changed, try again. In a
deployment where the instance that takes the request has no access to the session's node, the
answer is `204` all the same and the session is gone from the tenant's list at once; it is
deleted on the node within a poll interval by an instance that has.

## `GET /v1/usage`

The tenant's plan and where it stands against it. `limit: null` and `rate_limit: null` mean
"no limit".

```json
{
  "plan": "pro",
  "rate_limit": { "requests_per_minute": 600, "burst": 60 },
  "messages": {
    "day":   { "used": 113,  "limit": 5000,   "resets_at": "2026-11-29T00:00:00Z" },
    "month": { "used": 8214, "limit": 100000, "resets_at": "2026-12-01T00:00:00Z" }
  },
  "queue": { "waiting": 4, "limit": 10000 },
  "sessions": { "used": 2, "limit": 5 }
}
```

## Webhooks

msgproxy can tell your server when a message changes, instead of you polling
`GET /v1/messages/{id}`. Each tenant has at most one endpoint.

| Event `type` | When |
|---|---|
| `message.sent` | The gateway accepted the message |
| `message.delivered` | WhatsApp delivered it to the phone |
| `message.read` | The recipient read it |
| `message.failed` | It was refused, expired, ran out of attempts, or WhatsApp reported a failure |
| `message.unknown` | It may have been sent: the gateway could not tell |
| `message.received` | Somebody wrote to one of the tenant's numbers ([below](#inbound-messages)) |

### What your endpoint receives

```
POST <your url>
Content-Type: application/json
X-Msgproxy-Event-Id: 5f0c8e0e-4a36-4a52-9d0a-0d3a6a1b7f10
X-Msgproxy-Event-Type: message.sent
X-Msgproxy-Delivery-Attempt: 1
X-Msgproxy-Timestamp: 1764324000
X-Msgproxy-Signature: sha256=3f1c…
X-Msgproxy-Replay: 1                  (only on a replay: which one)

{
  "id": "5f0c8e0e-4a36-4a52-9d0a-0d3a6a1b7f10",
  "type": "message.sent",
  "created_at": "2026-11-28T10:00:00.123Z",
  "data": { "message": { …the message exactly as GET /v1/messages/{id} showed it then… } }
}
```

Answer `2xx` within 10 seconds (`webhooks.timeout_secs`). Anything else, including a redirect, is a
failed delivery.

**Verify the signature** before trusting a request. It is
`sha256=` + hex(HMAC-SHA256(secret, `<X-Msgproxy-Timestamp>` + `.` + raw body)):

```python
import hmac, hashlib, time

def verify(secret: str, headers, raw_body: bytes) -> bool:
    timestamp = headers["X-Msgproxy-Timestamp"]
    if abs(time.time() - int(timestamp)) > 300:       # refuse old requests presented again
        return False
    expected = "sha256=" + hmac.new(
        secret.encode(), timestamp.encode() + b"." + raw_body, hashlib.sha256
    ).hexdigest()
    return hmac.compare_digest(expected, headers["X-Msgproxy-Signature"])
```

Use the raw bytes of the body, not a re-serialised JSON.

**Delivery is at least once.** An event is sent again until your endpoint answers `2xx`: after
30 s, 1 min, 2 min, … up to an hour apart, 12 times in all by default (about five hours). Then
it is `failed` and waits for a [replay](#post-v1eventsidreplay). The same event may also arrive
twice (a retry after a timeout you did answer, or a replay). **`X-Msgproxy-Event-Id` is the same
on every delivery of one event: keep the ids you have processed and ignore repeats.** Events of
different messages, and sometimes of one message, can arrive out of order; the message's
`status` and `updated_at` say what is current.

While an endpoint keeps failing, msgproxy leaves it alone for a growing pause (10 s up to
5 min) instead of trying every event; the events wait and lose no attempt during the pause.

### Inbound messages

When somebody writes to one of your numbers, your endpoint gets a `message.received` event:

```json
{
  "id": "0f4d2a0e-6d0b-4d1c-9b7e-3c1f5a2b9e10",
  "type": "message.received",
  "created_at": "2026-11-28T10:00:01.250Z",
  "data": {
    "session": { "id": "96082fc6-af35-476a-90db-74b977eb66d3", "phone": "8801700000001" },
    "message": {
      "id": "false_8801712345678@c.us_3EB0A1B2C3",
      "from": "8801712345678",
      "chat_id": "8801712345678@c.us",
      "sender_name": "Karim",
      "type": "chat",
      "text": "Is my order ready?",
      "sent_at": "2026-11-28T10:00:00Z",
      "forwarded": false,
      "media": null,
      "quoted": null
    }
  }
}
```

| Field | |
|---|---|
| `session` | The number that received it: its `id` (as in `GET /v1/sessions`) and phone. To answer from the same number, send with `"session": <id>`. |
| `message.id` | WhatsApp's id of the message. One message is passed on once, however often the gateway reports it. |
| `message.from` | The sender's phone number in digits, or `null` when WhatsApp hides it (a privacy id, `…@lid`, or on the official API a user known by an id only; `chat_id` then identifies the chat). |
| `message.chat_id` | The provider's id of the chat: `<digits>@c.us` or `…@lid` on a gateway; the sender's number or user id on the official API. |
| `message.text` | The text; the caption of a media message; may be empty or `null`. Characters that cannot be stored or are not valid Unicode are removed (NUL) or replaced by U+FFFD (half of a surrogate pair, from text cut in the middle of an emoji). |
| `message.type` | The message's type: `chat` for a text; otherwise the provider's name for it (`image`, `video`, `audio`, `document`, `location`, `sticker`, …; on the official API also `button`, `interactive`, `reaction`, `unsupported`). For a button or list reply `text` is what was chosen, for a reaction the emoji. |
| `message.media` | For media: `{mimetype, filename, size_bytes}`. The content itself is **not** passed on. `size_bytes` is set when the gateway reported it (it does for media too large to put in its webhook). |
| `message.quoted` | `{id, text}` of the message this one replies to, if any. |
| `message.sent_at` | When the sender sent it, by WhatsApp's clock. |

Only messages from other people in one-to-one chats are passed on. Group, channel, status and
broadcast messages, and messages the account sent itself, are not. Inbound messages are stored
like every event (`webhooks.retention_days`) and can be listed and replayed; nothing is recorded
for a tenant without an endpoint. They need msgproxy's webhook on the session with the
`message.received` event: `GET /v1/sessions` shows `webhook_registered`.

Every field of `message` except `id` may be `null`: a field the gateway leaves out, or sends in
a form msgproxy does not expect, is left out rather than the message being dropped.

### `PUT /v1/webhook`

Creates or changes the endpoint.

| Field | Type | |
|---|---|---|
| `url` | string, required | `https://…`, at most 2048 characters, no credentials (`user:pass@`) and no fragment. It must be a public address: private, loopback and link-local addresses are refused, both here and at every delivery (the address a name resolves to is checked each time). An operator can relax this (`webhooks.allow_http`, `webhooks.allow_private_addresses`). |
| `events` | array of strings | Event types to send. Absent or empty: all. Only subscribed types are recorded, so only they can be replayed. |
| `enabled` | boolean | Default `true`. `false` keeps the endpoint but sends nothing: events are stored as `skipped` and can be replayed later. |

**`201 Created`** the first time, with the signing **`secret`** (`whsec_…`). It is shown only in
this answer and in the answer to a rotation: store it. **`200 OK`** on a change, without the
secret.

```json
{
  "url": "https://example.com/hooks/msgproxy",
  "events": [],
  "enabled": true,
  "consecutive_failures": 0,
  "paused_until": null,
  "last_success_at": null,
  "last_failure_at": null,
  "last_error": null,
  "created_at": "2026-11-28T10:00:00.123Z",
  "updated_at": "2026-11-28T10:00:00.123Z",
  "secret": "whsec_4f6c…"
}
```

### `GET /v1/webhook`

The endpoint and its health (`consecutive_failures`, `paused_until`, `last_error`), without the
secret. `404` when none is configured.

### `POST /v1/webhook/secret`

Replaces the signing secret and returns the endpoint with the new `secret`. Deliveries from then
on are signed with it.

### `DELETE /v1/webhook`

Removes the endpoint (`204`). Events still waiting become `skipped`; they are kept and can be
replayed to a later endpoint.

## Events and replay

Every event for a tenant with an endpoint is stored (`webhooks.retention_days`, 30 by default),
whether or not it could be delivered, so nothing is lost when your endpoint is down.

| Event `status` | Meaning |
|---|---|
| `pending` | Waiting for its first delivery or a retry (`next_attempt_at`) |
| `delivering` | Being sent right now |
| `delivered` | Your endpoint answered `2xx` |
| `failed` | Every attempt failed. Not retried again on its own. |
| `skipped` | Not sent: the endpoint was disabled or removed at the time |

### `GET /v1/events`

Newest first. Query parameters: `status`, `type`, `message_id`, `limit` (1–100, default 50) and
`before` (the `next_before` of the previous page).

```json
{
  "events": [
    {
      "id": "5f0c8e0e-4a36-4a52-9d0a-0d3a6a1b7f10",
      "type": "message.sent",
      "status": "failed",
      "message_id": "1a41a96c-dbf3-4b85-8757-2a0524deae03",
      "attempts": 12,
      "replays": 0,
      "next_attempt_at": null,
      "last_http_status": 503,
      "last_error": "HTTP 503",
      "delivered_at": null,
      "created_at": "2026-11-28T10:00:00.123Z",
      "updated_at": "2026-11-28T15:07:12.456Z"
    }
  ],
  "next_before": null
}
```

### `GET /v1/events/{id}`

One event, with the `payload` that is sent and its `deliveries` (the log of every attempt:
`attempt`, `replay`, `success`, `http_status`, `error`, `started_at`, `finished_at`).

### `POST /v1/events/{id}/replay`

Sends one event again, now, with a fresh set of attempts, whatever its status (`409
event_in_delivery` only while a delivery of it is in progress). The delivery has the same
`X-Msgproxy-Event-Id` and body as before, plus `X-Msgproxy-Replay`. A pause the endpoint was in
ends. Answers the event (`status: "pending"`). Needs an enabled endpoint.

### `POST /v1/events/replay`

Sends many events again, oldest first.

```bash
# Everything the endpoint never got since it went down:
curl -sS -X POST "$MP/v1/events/replay" -H "Authorization: Bearer $MP_KEY" \
  -H 'Content-Type: application/json' -d '{"since": "2026-11-28T09:00:00Z"}'
# -> {"replayed": 412, "more": false, "next_after": null}
```

| Field | Type | |
|---|---|---|
| `statuses` | array | Which events: any of `failed`, `skipped`, `delivered`, `pending`. Default `["failed", "skipped"]`: those the endpoint never got. Add `delivered` when the receiver lost events it had acknowledged. |
| `type` | string | Only this event type |
| `message_id` | uuid | Only this message's events |
| `since`, `until` | RFC 3339 | Only events created in this range |
| `limit` | integer | 1–1000 per call, default 1000 |
| `after` | uuid | Continue after this event: the `next_after` of the previous call |

`more: true` means more events match after the last one scheduled: call again with the same
body plus `"after": <next_after>`. Paging goes by position, so each matching event is replayed
once per pass, even when replayed events are delivered again between the calls.

```json
{ "replayed": 1000, "more": true, "next_after": "8b1f0c1e-2d0a-4c58-9d3e-51a1f2a0c9aa" }
```

## `GET /v1/audit-logs`

What was done with the tenant's account, newest first: who (`actor`), what (`action`), on what
(`target`), when, from which address, in which request. Query parameters: `action`, `limit`
(1–100, default 50), `before` (the `next_before` of the previous page).

```json
{
  "records": [
    {
      "id": 4211,
      "at": "2026-11-28T10:00:00.123Z",
      "actor": { "type": "api_key", "id": "0d0c…", "name": "mpk_4f6c1a2b" },
      "action": "message.create",
      "target": { "type": "message", "id": "1a41a96c-dbf3-4b85-8757-2a0524deae03" },
      "detail": { "to": "8801712345678", "pool": "default", "session": null, "idempotency_key": "order-1042" },
      "ip": "203.0.113.50",
      "request_id": "req-42"
    }
  ],
  "next_before": null
}
```

| `actor.type` | Who | `actor.name` |
|---|---|---|
| `api_key` | A client | The key's prefix (`mpk_` + 8 characters), never the key |
| `operator` | Someone at the msgproxy CLI | Their user name |
| `system` | msgproxy itself | The component (`recovery`, `circuit-breaker`) |
| `user` | A person in the dashboard | Their e-mail address |

Actions a tenant sees: `message.create`, `webhook.set`, `webhook.rotate_secret`,
`webhook.delete`, `event.replay`, `events.replay` (clients and operators); `tenant.create`,
`session.create`, `session.start`, `session.pairing_code`, `session.delete` (clients);
`tenant.set_plan`, `key.create`, `key.revoke`, `session.assign`, `session.unassign` (operators);
`session.recovery_started`, `session.recovery_start`, `session.recovered`,
`session.recovery_abandoned`, `session.webhook_registered` (system); and what people do in the
dashboard ([app-api.md](app-api.md#audit-log)), under the same actions and `webhook.test`,
`messages.export`. Only requests that changed something are recorded: a
refused request, a read, or a retry that returned an existing message leaves no record. Message
text, API keys and webhook secrets are never written to the log; of a webhook URL only the
origin (`https://host`) is, because a path or query may carry a token.

## `GET` and `POST /v1/hooks/meta/{node}`

Not for clients: Meta posts the webhooks of a `meta-cloud` node here, and verifies the URL
with a `GET` when it is entered in the Meta app
([operations.md](operations.md#the-official-cloud-api)). msgproxy answers the verification
only for the node's verify token, accepts only notifications signed with the app's secret
(`X-Hub-Signature-256`), and answers `200` to every valid one.

## `POST /v1/hooks/openwa/{node}`

Not for clients: wa-gateway posts its webhooks here, up to 1 MiB each. That is OpenWA's own
limit for a webhook (`WEBHOOK_MAX_PAYLOAD_BYTES`, 1 MiB by default; media that would not fit
is left out of the webhook and described instead). Do not raise it on a node: msgproxy answers
`413` to anything larger, and the gateway drops a webhook after a few refused attempts.

With `public_url` set in the configuration, msgproxy registers this webhook itself on every
session a tenant uses, repairs it when it was changed, and removes it when the session is
unassigned ([architecture.md](architecture.md#node-webhook-registration)). Nothing needs doing
by hand.

Without `public_url`, configure it on every session msgproxy uses, with that node's
`webhook_secret`:

```bash
curl -sS -X POST "$WA/api/sessions/$SID/webhooks" -H "X-API-Key: $WA_KEY" \
  -H 'Content-Type: application/json' -d '{
    "url": "https://msgproxy.internal/v1/hooks/openwa/node-1",
    "events": ["message.ack", "message.failed", "message.received", "session.status", "session.disconnected"],
    "secret": "<the node webhook_secret>",
    "retryCount": 3
  }'
```

msgproxy rejects (`401`) any request whose `X-OpenWA-Signature` is not the HMAC-SHA256 of the
raw body with that secret, applies each `X-OpenWA-Idempotency-Key` once, and answers `200`.
When msgproxy has a private address, set `SSRF_ALLOWED_HOSTS` on the wa-gateway node to its
host name, because OpenWA refuses private webhook targets by default.

## Health

| Route | Answers |
|---|---|
| `GET /healthz` | `200 ok` while the process runs |
| `GET /metrics` | Prometheus metrics, for the bearer of `metrics.token`; `404` when no token is configured ([operations.md](operations.md#metrics)) |
| `GET /readyz` | `200 ok` when PostgreSQL answers; `503` otherwise, and `503 draining` from the moment the instance is asked to stop |
