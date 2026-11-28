# Operating msgproxy

## Requirements

- PostgreSQL 13 or newer (`gen_random_uuid()` is built in from 13; CI tests 17).
- One or more wa-gateway nodes, reachable from msgproxy over HTTP(S), with an OpenWA API key of
  role `operator` (or `admin`) on each.
- The image `msgproxy` (from this repository's `Dockerfile`) or the binary (`cargo build --release`).

## Run with Docker Compose

```yaml
# compose.yaml on the msgproxy host
services:
  postgres:
    image: postgres:17-alpine
    environment:
      POSTGRES_USER: msgproxy
      POSTGRES_PASSWORD: ${POSTGRES_PASSWORD:?}
      POSTGRES_DB: msgproxy
    volumes: [pgdata:/var/lib/postgresql/data]
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U msgproxy -d msgproxy"]
      interval: 5s
      retries: 10

  msgproxy:
    image: msgproxy:latest          # build with: docker build -t msgproxy:latest .
    depends_on:
      postgres: { condition: service_healthy }
    environment:
      MSGPROXY_DATABASE_URL: postgres://msgproxy:${POSTGRES_PASSWORD}@postgres:5432/msgproxy
    volumes:
      - ./config.toml:/etc/msgproxy/config.toml:ro
    ports: ["127.0.0.1:8080:8080"]  # put TLS (nginx, Cloudflare) in front for clients
    stop_grace_period: 50s          # > shutdown.drain_delay_secs + shutdown.grace_secs
    read_only: true
    security_opt: [no-new-privileges:true]
    cap_drop: [ALL]

volumes:
  pgdata:
```

The image runs as a non-root user (uid 65532), so `config.toml` must be readable by it
(`chmod 644`, or `640` with group 65532). It contains node secrets: keep the host directory private.

`msgproxy serve` applies pending migrations at start; `msgproxy migrate` does only that.
Several instances can run against one database (the queue uses row locks).

## First setup

```bash
MP="docker compose exec msgproxy /usr/local/bin/msgproxy"

$MP tenant create acme
$MP key create --tenant acme --name billing-service     # prints mpk_… once

# Sessions appear after the first poll (health.poll_interval_secs). List and assign them:
$MP session list
$MP session assign --node node-1 --session <OpenWA session id> --tenant acme
$MP session assign --node node-1 --session <another> --tenant acme --pool marketing
```

Then register msgproxy's webhook on every assigned session on its node, as in
[api.md](api.md#post-v1hooksopenwanode). Without it, messages still send and fail over; only
`delivered`/`read` receipts and instant status changes are missing (the poller still catches
status changes within `poll_interval_secs`).

Other commands:

| Command | Does |
|---|---|
| `tenant list` | Tenants and their plans |
| `tenant set-plan <tenant> <plan>` | Moves a tenant to a plan (effective on its next request) |
| `tenant usage <tenant>` | Plan, messages today and this month, messages waiting |
| `plan list` | Plans, their limits and how many tenants are on each |
| `plan set <name> [limits]` | Creates a plan or changes its limits ([Plans](#plans-rate-limits-and-quotas)) |
| `plan delete <name>` | Deletes a plan no tenant is on |
| `key revoke <prefix>` | Revokes a key by its first 12 characters (`mpk_` + 8) |
| `session unassign --node … --session …` | Stops using a session and drops its sticky contacts |
| `node list` | Nodes with their circuit state, failures and last error |
| `node reset <name>` | Closes a node's circuit by hand |
| `webhook set --tenant … --url … [--events a,b] [--disabled]` | Sets a tenant's webhook endpoint; prints the signing secret when it creates it |
| `webhook show` / `rotate-secret` / `remove --tenant …` | Shows, re-keys or removes it |
| `webhook replay --tenant … [--event <id>] [--status …] [--type …] [--since …] [--until …] [--limit n] [--after <id>]` | Sends events again (default: `failed` and `skipped`), at most 1000 per run; when more match it prints the `--after` to continue with |
| `audit list [--tenant …] [--action …] [--limit n]` | The audit log, newest first |
| `healthcheck [--url …]` | Exit status of `GET /healthz`; used by the image's `HEALTHCHECK` |

Every command that changes something writes an audit record with the operator's name: the user
who ran `sudo`, else the logged-in user. In a container there is often no such user: pass
`--operator <name>` or set `MSGPROXY_OPERATOR`, for example
`docker compose exec -e MSGPROXY_OPERATOR=$USER msgproxy …`.

## Plans: rate limits and quotas

A plan is a named set of limits; every tenant is on one. `none` means "no limit".

| Limit | Option | What it bounds |
|---|---|---|
| Request rate | `--requests-per-minute`, `--burst` | API requests of the tenant (all keys together). `--burst` is how many may come at once; default a tenth of the rate. |
| Daily quota | `--messages-per-day` | Messages accepted per UTC day |
| Monthly quota | `--messages-per-month` | Messages accepted per UTC calendar month |
| Queue cap | `--max-queued` | Messages of the tenant waiting (queued or sending) at once |

```bash
$MP plan set starter --requests-per-minute 300 --messages-per-day 1000 --messages-per-month 20000 --max-queued 2000
$MP plan set pro --requests-per-minute 3000 --messages-per-month 300000
$MP plan set pro --messages-per-day none        # change one limit; the others stay
$MP tenant set-plan acme pro
$MP tenant usage acme
```

A limit that is not given keeps its value (for a new plan: no limit). Changes apply to the next
request of every tenant on the plan; no restart. A quota of `0` suspends sending for the
plan's tenants without touching their sessions or keys.

The migration creates the plan **`default`** and puts every existing tenant on it: 3000 requests
a minute with a burst of 300, at most 10 000 messages waiting, no message quota. That is far
above normal use (a tenant would need 150 sessions at the default per-session budget to send
3000 messages a minute), but it is a limit that did not exist before: raise it with
`plan set default …` if a tenant legitimately needs more, **before** upgrading traffic-heavy
installations (the plan can be changed with the new binary's CLI while the old one still
serves).

The request rate is counted in each msgproxy instance: with two instances behind a load balancer
a tenant can use up to twice its rate. Quotas and the queue cap are exact, whatever the number
of instances.

Refusals are not written to the audit log; they are logged at `info`
(`message refused: quota used up`, `…: queue full`) and at `debug` (`rate limited`).

## Configuration

A TOML file, `--config` / `MSGPROXY_CONFIG` (default `/etc/msgproxy/config.toml`). Unknown keys are
rejected, and the whole file is validated at start. Template: [`config.example.toml`](../config.example.toml).

| Key | Default | |
|---|---|---|
| `listen` | `0.0.0.0:8080` | HTTP listen address |
| `database_url` | none | `postgres://…`. `MSGPROXY_DATABASE_URL` overrides it. Required. |
| **`[dispatcher]`** | | |
| `workers` | `4` | Concurrent dispatcher loops in this process (1–256) |
| `batch_size` | `16` | Messages one worker claims and sends concurrently (1–1000) |
| `idle_poll_ms` | `500` | Pause when the queue is empty |
| `lease_secs` | `60` | How long a claimed message stays with its worker. Must be ≥ every node's `timeout_secs` + 5. |
| `retry_base_ms` | `1000` | First retry delay of an ambiguous attempt; doubles per attempt |
| `retry_max_secs` | `60` | Longest retry delay |
| `max_attempts` | `10` | Attempts after which an unpinned message fails (`too_many_attempts`) |
| **`[health]`** | | |
| `poll_interval_secs` | `10` | How often every node's session list is read |
| `stale_after_secs` | `60` | A session not seen for this long is not used. Must exceed `poll_interval_secs`. |
| `cooldown_base_secs` | `30` | Cooldown after a session's first failure; doubles per consecutive failure |
| `cooldown_max_secs` | `900` | Longest cooldown |
| `max_idle_secs` | `0` | When > 0, a session whose OpenWA `lastActive` is older is not used |
| **`[limits]`** | | |
| `per_session_per_minute` | `20` | Sends per session in any 60 s |
| `per_session_per_day` | `1000` | Sends per session in any 24 h |
| `message_ttl_secs` | `3600` | Default message lifetime (30–43200) |
| `dedupe_window_secs` | `0` | When > 0 (at most 86400): an identical request without an `Idempotency-Key`, repeated by the same tenant within this many seconds, returns the earlier message. Off by default because some senders repeat a text on purpose. |
| **`[circuit_breaker]`** | | |
| `failure_threshold` | `3` | Failures in a row (failed polls, refused connections) that open a node's circuit |
| `open_secs` | `30` | How long the circuit stays open before the node is probed; doubles each time in a row |
| `open_max_secs` | `600` | Longest open period |
| **`[recovery]`** | | |
| `restart_sessions` | `"after_node_outage"` | When msgproxy starts a session again: `after_node_outage` (sessions that were ready until their node stopped answering), `always` (any assigned, linked session that is down without an engine), `never` |
| `max_attempts` | `5` | Start requests per session before msgproxy gives up |
| `retry_base_secs` | `30` | Delay before the second start request; doubles per attempt |
| `starts_per_poll` | `2` | Sessions started per node per poll |
| **`[webhooks]`** | | |
| `workers` | `2` | Delivery workers in this process (0–64; 0 delivers nothing from this instance) |
| `batch_size` | `16` | Events one worker claims and delivers concurrently |
| `timeout_secs` | `10` | Per-request timeout towards a tenant's endpoint (1–120) |
| `max_attempts` | `12` | Deliveries tried before an event is `failed` |
| `retry_base_secs` | `30` | Delay before the second delivery; doubles per attempt |
| `retry_max_secs` | `3600` | Longest delay between deliveries |
| `retention_days` | `30` | Finished events older than this are deleted (0: never). Replay works within it. |
| `allow_http` | `false` | Accept `http://` endpoints |
| `allow_private_addresses` | `false` | Deliver to private, loopback and link-local addresses. **Leave off unless every tenant is trusted**: it lets a tenant make msgproxy call hosts inside your network. |
| **`[audit]`** | | |
| `retention_days` | `365` | Audit records older than this are deleted (0: never) |
| **`[shutdown]`** | | |
| `drain_delay_secs` | `0` | Seconds `/readyz` answers 503 before the listener closes (0–300). Set it to a little more than your load balancer's health-check interval. |
| `grace_secs` | `40` | Seconds in-flight requests, sends and deliveries get to finish (1–3600). Keep it above every node's `timeout_secs` + 5. |
| **top level** | | |
| `trusted_proxy_hops` | `0` | Reverse proxies in front of msgproxy that append the client address to `X-Forwarded-For` (1 for one nginx). 0 records the connection's address in the audit log. Setting it without such a proxy lets clients forge the recorded address. |
| **`[[nodes]]`** | | one block per wa-gateway node |
| `name` | none | Stable id, `[a-z0-9-]`. Sessions are stored by it: never rename a node in use. |
| `base_url` | none | e.g. `https://wa-node-1.internal`, without `/api` |
| `api_key` | none | OpenWA key (`operator` or `admin`) |
| `webhook_secret` | none | The `secret` of this node's webhooks to msgproxy, ≥ 16 characters |
| `timeout_secs` | `30` | Per-request timeout towards the node |

Logging: `MSGPROXY_LOG` (an `EnvFilter`, default `info`, e.g. `msgproxy=debug,info`) and
`MSGPROXY_LOG_FORMAT=json` (the image's default). Logs go to stderr. Secrets are never logged
(`Debug` of the configuration redacts them).

Webhook deliveries connect directly: `HTTP_PROXY` / `HTTPS_PROXY` are ignored for them, because a
proxy would resolve names itself and defeat the private-address filter.

## Deploying without losing work

`msgproxy serve` stops in three steps on `SIGTERM` (see
[architecture.md](architecture.md#graceful-shutdown)): `/readyz` turns 503, the listener closes
and workers finish what is on the wire, and after `shutdown.grace_secs` the rest is abandoned
to its leases.

- **Give the process time.** Docker kills a container 10 s after `SIGTERM` unless told
  otherwise; that is shorter than a node's 30 s timeout, so a send in flight would be cut off
  and end `unknown`. Set `stop_grace_period` (compose) or `terminationGracePeriodSeconds`
  (Kubernetes) to at least `drain_delay_secs + grace_secs + 5`: `50s` with the defaults.
- **Behind a load balancer**, point its health check at `/readyz` and set `drain_delay_secs`
  above its check interval, so it stops routing before the listener closes. `/healthz` stays
  `200` until the process exits (it is the liveness check).
- **Rolling update with two instances**: start the new one, wait for its `/readyz`, then stop
  the old one. Both can serve at once; migrations take a lock, so only one applies them.
- What the log says at the end: `stopped: everything in flight finished`, or `stopped after the
  grace period: …` when something was abandoned (it is retried safely after `lease_secs`).
- A second `SIGTERM` exits immediately.

## When a node goes down

Nothing needs doing. After `circuit_breaker.failure_threshold` failures msgproxy stops asking the
node (`node list` shows `open`; its sessions show `node_circuit_open`), sends through other
nodes' sessions, and probes with a poll every `open_secs` (doubling). When the node answers
again the circuit closes, and sessions that were up before the outage and came back
`disconnected` are started again (`POST /api/sessions/{id}/start`), a few per poll. Watch it
with `session list` (`recovering`) and `audit list --action session.recovered`.

msgproxy's key on the node needs OpenWA's `operator` role for the start call (the same role
sending needs). If the nodes run with OpenWA's `AUTO_START_SESSIONS=true` they restart their own
sessions and msgproxy finds nothing to do; set `restart_sessions = "never"` if you would rather
it never tried. Sessions that need a QR scan or an action on the phone are reported
(`session.recovery_abandoned`) and left for a person.

## Tenant webhooks

Tenants set their endpoint themselves (`PUT /v1/webhook`, [api.md](api.md#webhooks)), or an
operator does it for them (`webhook set`). Useful when a tenant reports missing events:

```bash
$MP webhook show --tenant acme                       # failures in a row, pause, last error
$MP webhook replay --tenant acme                     # everything failed or skipped
$MP webhook replay --tenant acme --status delivered --since 2026-11-28T09:00:00Z
```

Events are kept for `webhooks.retention_days`; only within that time can they be replayed.

## Sizing

Each message costs a handful of small queries. PostgreSQL holds the queue, so its latency bounds
throughput: with the defaults, one instance sends up to `workers × batch_size` (64) messages
concurrently. Per-session budgets, not msgproxy, are normally the limit: 20 sessions × 20 per
minute = 400 messages a minute.

Accepting a message is one transaction of about six statements (the message, two usage
counters, the queue count when the plan has a cap, the audit record); a status change for a
tenant with a webhook endpoint adds three.

`tenant_events`, its delivery log, `audit_log` and the duplicate window prune themselves hourly
(`webhooks.retention_days`, `audit.retention_days`). `message_attempts` grows with every send.
Until message retention lands (M4), prune it periodically, keeping at least the last 24 hours
(the day budget reads it):

```sql
DELETE FROM message_attempts WHERE started_at < now() - interval '30 days';
```

## Upgrading

Pull or build the new image and restart. Migrations are forward-only and run at start; take a
database backup first.

Upgrading from the first release (migration `0001` only) to this one:

- Migrations `0002`–`0008` add tables and columns, and two indexes on `messages` that are built
  `CONCURRENTLY` (no write lock; on a large table they take a moment). If such a build is
  interrupted it leaves an invalid index: `msgproxy serve` warns about it at start, and
  `REINDEX INDEX CONCURRENTLY <name>` repairs it.
- Every tenant is put on the `default` plan, which has a rate limit and a queue cap
  ([Plans](#plans-rate-limits-and-quotas)). Check they suit your tenants.
- Set `stop_grace_period` as above; the old default of 10 s is too short for a clean stop.
- Nothing else changes until you use it: no tenant has a webhook endpoint, the duplicate window
  is off, and session recovery only acts after a node outage.
- The old and the new version can serve side by side during the switch.

## Development

```bash
docker compose up -d --wait                        # PostgreSQL on 127.0.0.1:55432
export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/postgres
cargo test                                         # unit + integration tests
cargo clippy --all-targets -- -D warnings
cargo deny check
```

Integration tests (`tests/flows.rs`) create a fresh database per test and mock the OpenWA node
with wiremock.
