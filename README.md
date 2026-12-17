# msgproxy

An API layer in front of [wa-gateway](https://github.com/rtlbd/wa-gateway) (OpenWA) and of
Meta's official WhatsApp Cloud API. Clients send a WhatsApp message **without choosing a
number**; msgproxy picks a healthy session (linked device connected, recently seen, not cooling
down, within its send budget), sends it, follows delivery, and fails over to another number only
when the gateway proves nothing was sent, so a message is never delivered twice.

Numbers of the official API are sessions like linked devices: put them in a pool of their own
and send marketing, large volumes and templates to that pool
([operations.md](docs/operations.md#the-official-cloud-api)).

```
client ──▶ msgproxy ──▶ wa-gateway node 1 (sessions…)
           health        wa-gateway node 2
           routing       wa-gateway node N
           queue (PostgreSQL)
```

```bash
curl -sS -X POST https://msgproxy.example.com/v1/messages \
  -H "Authorization: Bearer $MP_KEY" -H 'Content-Type: application/json' \
  -H 'Idempotency-Key: order-1042' \
  -d '{"to": "+8801712345678", "text": "Your order #1042 is confirmed."}'
# -> 202 {"id": "…", "status": "queued", …}
```

Status: milestones 1 to 3 and 5 of [the plan](docs/plan.md).

| | |
|---|---|
| Send path | Health-based routing, sticky recipients, safe failover, OpenWA receipts |
| Tenant isolation | Per-tenant rate limit, plan quotas (messages per day / month), queue cap, fair dispatch |
| Resilience | Node circuit breaker, session recovery after a node restart, graceful shutdown |
| No duplicates | `Idempotency-Key`, optional duplicate window, at-most-once towards WhatsApp |
| Callbacks | Signed tenant webhooks with retries, a delivery log and replay; inbound messages |
| Operations | Webhook registration on the nodes, Prometheus metrics, nodes added and drained at runtime |
| Self-service | Tenants create sessions (placed on the least-loaded node) and link them by QR or pairing code |
| Accountability | Audit log of API, CLI and system actions |
| Providers | wa-gateway (linked devices) and Meta's official Cloud API (templates), chosen by pool |

The SaaS layer is under way: accounts, workspaces and their members, with the App's pages in
[`web/`](web) ([docs/dashboard.md](docs/dashboard.md)); billing and the rest of the dashboard
come next.

## Run it with Docker

```bash
cp .env.example .env                  # set POSTGRES_PASSWORD
cp config.minimal.toml config.toml    # the node's address, key and webhook secret
chmod 644 config.toml
mkdir certs                           # the Cloudflare origin certificate: fullchain.pem, privkey.pem
./nginx/cloudflare-ips.sh             # Cloudflare's addresses, for nginx
docker compose -f compose.prod.yaml up -d   # nginx on 80 and 443 (behind Cloudflare), msgproxy, PostgreSQL

MP="docker compose -f compose.prod.yaml exec msgproxy msgproxy"
$MP tenant create acme
$MP key create --tenant acme          # prints the API key once
$MP session list                      # the node's sessions; assign one with `session assign`
```

The image is `ghcr.io/rtlbd/msgproxy`, published for every release tag. Cloudflare's settings,
upgrades and every setting: [docs/operations.md](docs/operations.md#behind-cloudflare). Backups
(encrypted, to an S3-compatible bucket such as Cloudflare R2, restorable to any moment of the last
7 days) and restores: [Backups and restore](docs/operations.md#backups-and-restore).

## Documentation

| | |
|---|---|
| [docs/plan.md](docs/plan.md) | Goals, decisions, milestones, risks |
| [docs/dashboard.md](docs/dashboard.md) | The SaaS dashboard plan: App, Console, billing, what is not in v1 |
| [docs/architecture.md](docs/architecture.md) | Data model, health score, routing, **delivery semantics** |
| [docs/api.md](docs/api.md) | HTTP API reference |
| [docs/app-api.md](docs/app-api.md) | The dashboard's accounts API: sign-up, login, workspaces, members |
| [docs/operations.md](docs/operations.md) | Deploy, configure, CLI, backups, sizing, development |
| [docs/networking.md](docs/networking.md) | Private networking (WireGuard) between msgproxy and its nodes |

## Quick start (development)

```bash
docker compose up -d --wait                                   # PostgreSQL for tests
export DATABASE_URL=postgres://postgres:postgres@127.0.0.1:55432/postgres
cargo test                                                    # unit + integration tests
cp config.example.toml config.toml                            # point a node at your wa-gateway
cargo run -- --config config.toml serve
```

Built with the Rust version in [`rust-toolchain.toml`](rust-toolchain.toml) (rustup installs it).
CI runs rustfmt, clippy with warnings denied, the tests against PostgreSQL 17, cargo-deny and the
Docker build ([`.github/workflows/ci.yml`](.github/workflows/ci.yml)).
