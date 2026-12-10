# msgproxy: plan

msgproxy is an API layer in front of one or more [wa-gateway](https://github.com/rtlbd/wa-gateway)
(OpenWA) nodes. Clients send a message to msgproxy without naming a WhatsApp number; msgproxy picks
a **healthy** session (linked device connected, recently seen, not cooling down, within its send
budget), sends through it, follows delivery, and fails over to another number when that is safe.

It is built to become a SaaS: every row belongs to a tenant from the first migration, and the
number of sessions is limited only by how many wa-gateway nodes are attached.

## Goals

1. **Send without choosing a number.** `POST /v1/messages {to, text}` and msgproxy routes it.
2. **Never send a message twice.** Fail over only when the gateway proves nothing was sent;
   otherwise retry on the same session with the same idempotency key, which OpenWA resolves.
3. **See readiness at a glance.** Every session's health, score and the reason it is or is not
   eligible is visible through the API.
4. **Unlimited sessions.** Many nodes, many sessions per node, one control plane.
5. **Multi-tenant from day one.** Tenants, API keys, number pools and quotas.

## Non-goals (for now)

- Running WhatsApp engines itself. wa-gateway does that; msgproxy only talks to its HTTP API.
- Media and groups. Text to phone numbers first (and templates, through the official API);
  the rest follows the same path.
- A web UI. The API and CLI come first; a dashboard is part of the SaaS milestone.

## Decisions

| Topic | Decision | Why |
|---|---|---|
| Language | Rust (edition 2024, latest stable toolchain pinned in `rust-toolchain.toml`) | One static binary, predictable latency, strong typing for the delivery state machine |
| HTTP | axum + tower-http | The standard async stack on tokio |
| Storage | PostgreSQL via sqlx, migrations embedded in the binary | One durable store for state, queue and audit; transactions make the queue safe |
| Queue | PostgreSQL `FOR UPDATE SKIP LOCKED` | No extra service for the MVP; several msgproxy instances can share it. Redis/NATS can replace it later behind the same interface |
| Gateway client | reqwest (rustls) | HTTPS to nodes without OpenSSL |
| Health input | Polling `GET /api/sessions` on every node, plus signed OpenWA webhooks | Polling needs no inbound reachability from the nodes and catches missed events; webhooks bring delivery receipts and status changes immediately |
| Idempotency towards OpenWA | `Idempotency-Key: mp-<message id>` on every send | OpenWA keys idempotency per session and key for 24 h; a retry on the same session can never double-send |
| Secrets | Config file (nodes) + environment (`MSGPROXY_DATABASE_URL`); nodes added at runtime have their keys sealed in the database (AES-256-GCM under `MSGPROXY_SECRET_KEY`); API keys stored as SHA-256 | A database dump alone opens no node key; client keys cannot be recovered from it |
| Config | TOML file | Readable, typed, validated at start |

## Milestones

### M1: core send path (this first PR)

- [x] Project skeleton: one crate (library + binary), toolchain pin, CI (fmt, clippy
      `-D warnings`, tests against PostgreSQL, cargo-deny, Docker build), Dockerfile, dev compose file.
- [x] Schema: tenants, API keys, sessions, sticky contacts, messages, attempts, webhook dedupe.
- [x] CLI: `serve`, `migrate`, `tenant create|list`, `key create|revoke`,
      `session list|assign|unassign`, `healthcheck`.
- [x] Session poller: syncs status, `engineLoaded`, `lastActive`, phone, restriction.
- [x] Health engine: eligibility rules and a 0–100 score with human-readable reasons.
- [x] Router: sticky recipient → session, else best eligible session in the tenant's pool,
      per-session per-minute and per-day budgets.
- [x] Dispatcher: queue claim with leases, send, outcome classification, safe failover,
      pinned retries for ambiguous outcomes, expiry.
- [x] API: `POST /v1/messages` (with `Idempotency-Key`), `GET /v1/messages/{id}`,
      `GET /v1/sessions`, `/healthz`, `/readyz`.
- [x] OpenWA webhook receiver: HMAC-SHA256 verification, de-duplication, `message.ack`,
      `message.failed`, `session.status`, `session.disconnected`.
- [x] Tests: unit tests for health, routing, classification, signatures; integration tests
      against a real PostgreSQL and a mocked OpenWA node; a manual run against a real
      wa-gateway node (session sync, a real `400` refusal classified as not sent, signed
      `test` and `session.status` webhooks verified).

### M2: client callbacks and operations

- [x] Tenant webhooks for status changes (`sent → delivered → read | failed | unknown`),
      signed, retried, with a delivery log, and **replay** of lost or failed events.
- [x] Tenant rate limiting (per-tenant token bucket), queue cap and fair dispatch, so one
      tenant cannot harm the others.
- [x] Per-tenant quotas by plan (messages per day and month), with usage counters.
- [x] Node circuit breaker: no requests to a node that does not answer.
- [x] Session recovery after a node restart.
- [x] Message idempotency end to end: client keys, an optional duplicate window, gateway
      keys, event ids.
- [x] Audit log: API, CLI and system actions.
- [x] Graceful shutdown: in-flight sends finish, unstarted work is released.
- [x] Inbound messages (`message.received`) forwarded to the owning tenant.
- [x] Automatic registration of msgproxy's webhook on every assigned session.
- [x] Prometheus metrics (`/metrics`): queue depth, send outcomes, session health.

### M3: many nodes

- [x] Nodes in the database (add, change, disable, remove at runtime), per-node health and
      capacity.
- [x] Placement: create new sessions on the least-loaded node; QR / pairing-code passthrough.
- [x] Private networking guide (WireGuard) between msgproxy and nodes
      ([networking.md](networking.md)).

### M4: SaaS

The detailed plan, with what is in and out of v1: [dashboard.md](dashboard.md).

- Self-service signup, projects, plan management in the API (plans and quotas exist from M2;
  they are managed with the CLI).
- Billing (SSLCommerz / bKash for Bangladesh, Stripe abroad).
- Dashboard: link numbers, see health, message log, API keys.
- Data retention policy, per-tenant export and deletion.

### M5: providers

- [x] Provider abstraction: `openwa` and `meta-cloud` (the official WhatsApp Cloud API). A
      node has a provider; a business account's phone numbers are sessions like any other, so
      the provider is chosen by the pool (or the tenant) the numbers are assigned to.
- [x] Sending through the Cloud API without ever sending twice, although it has no idempotency
      key: an uncertain attempt is never repeated and is settled by Meta's webhook.
- [x] Message templates (`POST /v1/messages` with `template`), Meta's webhooks (statuses and
      inbound messages), number health from the account (status, quality, health status).
- Not yet: media messages, creating and managing templates through msgproxy, tracking the
  24-hour customer-service window, reading Meta's account alerts.

## Risks

| Risk | Mitigation |
|---|---|
| WhatsApp bans numbers (wa-gateway is not the official API) | Per-session budgets and warm-up, opt-in only in the terms of service, the M5 official-API provider |
| Duplicate sends on failover | The delivery semantics in [architecture.md](architecture.md#delivery-semantics): fail over only on proven-not-sent outcomes |
| A node is down for long | Its circuit opens after a few failures and its sessions become ineligible; other nodes take unpinned messages; pinned (ambiguous) messages end as `unknown` at their deadline instead of being re-sent elsewhere; when it returns, its sessions are started again |
| One tenant overloads the service | Per-tenant rate limit, quota and queue cap; tenants take turns in the dispatcher and in webhook delivery |
| A tenant's webhook URL points inside the operator's network | Only public addresses are connected to, checked on the resolved address at every delivery; no redirects, no proxy |
| OpenWA API changes | All OpenWA specifics live in `src/openwa.rs` and are covered by tests that pin the observed behaviour |
| The Cloud API has no idempotency key | An attempt whose outcome is not known is never repeated; Meta's status webhook, which carries msgproxy's id of the message, settles it, and without one the message ends `unknown` |
| Meta changes its API or its error codes | All Cloud API specifics live in `src/meta.rs` and `src/meta_hooks.rs`; the Graph API version is pinned per deployment (`meta_cloud.api_version`); an unknown answer is treated as uncertain, never as "not sent" |

Design details: [architecture.md](architecture.md). API: [api.md](api.md). Running it:
[operations.md](operations.md).
