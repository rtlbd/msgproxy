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
| `tenant list` | Tenants |
| `key revoke <prefix>` | Revokes a key by its first 12 characters (`mpk_` + 8) |
| `session unassign --node … --session …` | Stops using a session and drops its sticky contacts |
| `healthcheck [--url …]` | Exit status of `GET /healthz`; used by the image's `HEALTHCHECK` |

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
| **`[[nodes]]`** | | one block per wa-gateway node |
| `name` | none | Stable id, `[a-z0-9-]`. Sessions are stored by it: never rename a node in use. |
| `base_url` | none | e.g. `https://wa-node-1.internal`, without `/api` |
| `api_key` | none | OpenWA key (`operator` or `admin`) |
| `webhook_secret` | none | The `secret` of this node's webhooks to msgproxy, ≥ 16 characters |
| `timeout_secs` | `30` | Per-request timeout towards the node |

Logging: `MSGPROXY_LOG` (an `EnvFilter`, default `info`, e.g. `msgproxy=debug,info`) and
`MSGPROXY_LOG_FORMAT=json` (the image's default). Logs go to stderr. Secrets are never logged
(`Debug` of the configuration redacts them).

## Sizing

Each message costs a handful of small queries. PostgreSQL holds the queue, so its latency bounds
throughput: with the defaults, one instance sends up to `workers × batch_size` (64) messages
concurrently. Per-session budgets, not msgproxy, are normally the limit: 20 sessions × 20 per
minute = 400 messages a minute.

`message_attempts` grows with every send. Until retention lands (M4), prune it periodically,
keeping at least the last 24 hours (the day budget reads it):

```sql
DELETE FROM message_attempts WHERE started_at < now() - interval '30 days';
```

## Upgrading

Pull or build the new image and restart. Migrations are forward-only and run at start; take a
database backup first.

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
