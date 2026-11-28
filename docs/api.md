# msgproxy API (v1)

Base URL: wherever `msgproxy serve` listens (default `:8080`). JSON in, JSON out.

## Authentication

Every `/v1` route except the OpenWA webhook needs a tenant API key:

```
Authorization: Bearer mpk_<64 hex characters>
```

Create keys with `msgproxy key create --tenant <name>`; the key is printed once. A missing,
malformed, unknown or revoked key answers `401`.

## Errors

```json
{ "error": { "code": "invalid_recipient", "message": "`to` must be a phone number …" } }
```

| Status | `code` | When |
|---|---|---|
| `401` | `unauthorized` | No valid API key |
| `404` | `not_found` | Unknown message, route or node |
| `422` | `invalid_body` | Not JSON, missing `to`/`text`, or an unknown field |
| `422` | `invalid_recipient` | `to` is not an international phone number |
| `422` | `invalid_text` | `text` empty or longer than 4096 characters |
| `422` | `invalid_pool` | `pool` not `[a-z0-9][a-z0-9-]{0,62}` |
| `422` | `invalid_routing` | Both `session` and `pool` given |
| `422` | `unknown_session` | `session` is not one of the tenant's sessions |
| `422` | `invalid_ttl` | `ttl_seconds` outside 30–43200 |
| `422` | `invalid_idempotency_key` | Not 1–255 printable ASCII characters |
| `422` | `idempotency_key_reused` | The key was used for a different request |
| `500` | `internal` | Logged on the server |

## `POST /v1/messages`

Queues a text message. msgproxy chooses the session, unless you name one.

```bash
curl -sS -X POST "$MP/v1/messages" \
  -H "Authorization: Bearer $MP_KEY" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: order-1042-confirmation' \
  -d '{"to": "+8801712345678", "text": "আপনার অর্ডার #1042 নিশ্চিত হয়েছে।"}'
```

| Field | Type | |
|---|---|---|
| `to` | string, required | Phone number in international format. `+`, spaces, `-`, `.`, `(`, `)` are ignored: `+880 1712-345678` → `8801712345678`. 8–15 digits, not starting with `0`. |
| `text` | string, required | 1–4096 characters, not only whitespace. |
| `session` | uuid | Send only through this session (an `id` from `GET /v1/sessions`). The message waits for it; it never moves to another number. |
| `pool` | string | Choose among the tenant's sessions in this pool. Default `default`. Not with `session`. |
| `ttl_seconds` | integer | Give up after this long. 30–43200, default from the server (`limits.message_ttl_secs`, 3600). |

`Idempotency-Key` (optional header): retrying with the same key and the same request returns the
same message with `200` instead of queueing another. "The same request" compares the normalised
`to`, `text`, `session`, `pool` and `ttl_seconds`. A different request with a used key answers
`422 idempotency_key_reused`. Keys are scoped to the tenant and never expire.

**`202 Accepted`** (new) or **`200 OK`** (idempotent replay), with the message:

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
  "created_at": "2026-11-28T10:00:00.123Z",
  "updated_at": "2026-11-28T10:00:00.123Z",
  "sent_at": null,
  "expires_at": "2026-11-28T11:00:00.123Z"
}
```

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
| `unknown` | It **may** have been sent: the gateway could not tell. Check the chat before sending it again with a new key. | yes |

`delivered` and `read` need the OpenWA webhook (see below). A message that stays `sent` was
accepted by the gateway; receipts may simply not have arrived.

`session.phone` is the WhatsApp number that sent (or will retry) the message.

## `GET /v1/sessions`

The tenant's sessions with their health, every pool:

```json
{
  "sessions": [
    {
      "id": "96082fc6-af35-476a-90db-74b977eb66d3",
      "node": "node-1",
      "remote_id": "f0aa6102-6781-45c8-a637-5879a893b288",
      "pool": "default",
      "name": "sales-01",
      "phone": "8801712345678",
      "status": "ready",
      "engine_loaded": true,
      "eligible": true,
      "score": 97,
      "reasons": [],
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
`day_budget_exhausted`, `idle`, `node_not_configured`. The rules and the score are in
[architecture.md](architecture.md#session-health).

## `POST /v1/hooks/openwa/{node}`

Not for clients: wa-gateway posts its webhooks here. Configure it on every session msgproxy
uses, with that node's `webhook_secret`:

```bash
curl -sS -X POST "$WA/api/sessions/$SID/webhooks" -H "X-API-Key: $WA_KEY" \
  -H 'Content-Type: application/json' -d '{
    "url": "https://msgproxy.internal/v1/hooks/openwa/node-1",
    "events": ["message.ack", "message.failed", "session.status", "session.disconnected"],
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
| `GET /readyz` | `200 ok` when PostgreSQL answers, `503` otherwise |
