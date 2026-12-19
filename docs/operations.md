# Operating msgproxy

## Requirements

- PostgreSQL 13 or newer (`gen_random_uuid()` is built in from 13; CI tests 17).
- One or more wa-gateway nodes, reachable from msgproxy over HTTP(S), with an OpenWA API key of
  role `operator` (or `admin`) on each.
- The image `msgproxy` (from this repository's `Dockerfile`) or the binary (`cargo build --release`).

## Run with Docker Compose

The repository has what one host behind Cloudflare needs: `compose.prod.yaml` (msgproxy, its
PostgreSQL, and nginx in front), `.env.example`, `config.minimal.toml` and `nginx/`.

```bash
cp .env.example .env && chmod 600 .env   # set POSTGRES_PASSWORD (openssl rand -hex 24)
cp config.minimal.toml config.toml       # set the node's address, key and webhook secret
chmod 644 config.toml                    # see below
mkdir certs                              # the Cloudflare origin certificate (below)
./nginx/cloudflare-ips.sh                # Cloudflare's addresses, for nginx (below)
docker compose -f compose.prod.yaml up -d
docker compose -f compose.prod.yaml ps   # running (healthy); backups: see Backups and restore
```

| File | |
|---|---|
| `compose.prod.yaml` | PostgreSQL 17 with a volume (with WAL-G, built from `ops/backup`); its backups (`backup`, [Backups and restore](#backups-and-restore)); msgproxy; nginx (`imzami/nginx`) on ports 80 and 443. All restarted unless stopped, read-only, without capabilities, logs rotated. msgproxy itself is on `127.0.0.1:8080` of the host only. |
| `.env` | `POSTGRES_PASSWORD` (required). Optional: `MSGPROXY_VERSION` (an image version; default `latest`), `MSGPROXY_SECRET_KEY` (only for nodes added with `node add`), `MSGPROXY_BIND` (msgproxy without nginx; default `127.0.0.1:8080`), `NGINX_IMAGE` (default `imzami/nginx:latest`), the backups' `BACKUP_*`. Not committed; keep it private. |
| `config.toml` | From `config.minimal.toml` (one node, `trusted_proxy_hops = 1` for nginx, everything else by default) or `config.example.toml` (every setting). Not committed. |
| `nginx/msgproxy.conf` | The site: only Cloudflare may connect; HTTP redirected to HTTPS; everything on HTTPS passed to msgproxy with the client's real address. |
| `nginx/cloudflare-ips.sh` | Writes Cloudflare's address ranges to `nginx/cloudflare/` (not committed). |
| `certs/` | `fullchain.pem` and `privkey.pem`: the Cloudflare origin certificate. Not committed. |

The image runs as a non-root user (uid 65532), so `config.toml` must be readable by it
(`chmod 644`, or `640` with group 65532); otherwise the container stops at once with
`Permission denied`. It contains node secrets: keep the host directory private.

### Behind Cloudflare

```
client ──HTTPS──▶ Cloudflare ──HTTPS──▶ nginx :443 ──HTTP──▶ msgproxy :8080
```

**What nginx does** (`nginx/msgproxy.conf`):

- **Only Cloudflare may connect.** A connection from any address that is not Cloudflare's gets
  `403`, on port 80 and 443, and never reaches msgproxy: somebody who finds the server's own
  address cannot go around Cloudflare. (Docker publishes ports past `ufw`, so a host firewall
  rule would not do this; nginx's own check does.)
- **The client's real address.** nginx takes it from `CF-Connecting-IP`, and believes that
  header only on a connection from Cloudflare. msgproxy gets it as the one entry of
  `X-Forwarded-For`, whatever the request itself said: `trusted_proxy_hops = 1`, as in
  `config.minimal.toml` (not 2: nginx passes the client only, not Cloudflare's address).
- **One id per request**: the client's `X-Request-Id` if it sent one, else Cloudflare's ray id
  (`CF-Ray`). The same id is in Cloudflare's, nginx's and msgproxy's logs. nginx's access log is
  JSON: the client, the Cloudflare address it came through, the country, the ray id, status and
  times.
- msgproxy keeps its own limits: authentication, the per-tenant rate limit and each route's size
  limit (64 KiB for the API, 1 MiB for a gateway's webhooks, 3 MiB for Meta's). nginx refuses
  bodies over 4 MiB and keeps `/metrics` off the internet (Prometheus scrapes `127.0.0.1:8080`).
  It has no per-address limit of its own: one client server sends a whole tenant's traffic.
  Cloudflare's rate-limiting rules can add one.
- When the msgproxy container is replaced, nginx finds its new address within 10 s without a
  restart; while msgproxy is down, it answers `502` at once (Cloudflare shows its own error page
  for that). A request that failed on its way to msgproxy is never sent again by nginx: without
  an `Idempotency-Key`, that could queue a message twice.

**Cloudflare's addresses.** `./nginx/cloudflare-ips.sh` downloads the lists Cloudflare
publishes (`https://www.cloudflare.com/ips-v4/` and `/ips-v6/`) and writes them for nginx. It
replaces the files only with lists that look right: a failed download, or a page that is not a
list, leaves them as they were and the script fails. nginx does not start without them
(`open() "/etc/nginx/cloudflare/realip.conf" failed`). Cloudflare adds ranges rarely, and
announces it; refresh weekly from cron, which also loads them into the running nginx:

```bash
17 4 * * 1  /srv/msgproxy/nginx/cloudflare-ips.sh --reload
```

**In Cloudflare's dashboard:**

| Setting | Value | Why |
|---|---|---|
| DNS | The name's record **proxied** (orange cloud) | Otherwise clients reach the server directly and get `403`. |
| DNS | An `A` record; no proxied `AAAA` to this server unless Docker has IPv6 | Cloudflare may reach the origin over IPv6. Docker hands IPv6 connections to an IPv4-only container through its own proxy, which replaces the source address: nginx then sees Docker's, not Cloudflare's, and answers `403`. |
| SSL/TLS, encryption mode | **Full (strict)** | Cloudflare verifies the origin certificate. *Flexible* sends plain HTTP to port 80, which redirects to HTTPS, which comes back as HTTP: a redirect loop. |
| SSL/TLS, Origin Server | Create an **origin certificate** for the name, PEM | Save the certificate as `certs/fullchain.pem` and the key as `certs/privkey.pem` (below). It is valid for up to 15 years, and trusted by Cloudflare only, which is all it needs. |
| Edge Certificates | Always Use HTTPS: on | Clients are redirected at the edge already. |
| Security | **Bot Fight Mode off**, no "Under Attack" mode, no JavaScript or captcha challenge for `/v1/*` | These challenge clients that are not browsers. Every client of msgproxy is a program: client servers, Meta's webhooks, the gateways. A challenged request never reaches msgproxy. Use a WAF custom rule that skips them for `/v1/` if other rules are on. |
| Caching | No "Cache Everything" rule for this name | API answers must never come from a cache. (Cloudflare does not cache JSON by default.) |

The origin certificate's key must be readable by nginx's user (uid 101):

```bash
chgrp 101 certs/privkey.pem && chmod 640 certs/privkey.pem && chmod 644 certs/fullchain.pem
docker compose -f compose.prod.yaml exec nginx nginx -s reload    # after replacing them
```

**Stronger, optional: Authenticated Origin Pulls.** Cloudflare can present a client certificate
on every connection to the origin, so that only Cloudflare's connections for *your* account are
accepted. Download Cloudflare's origin pull CA (Cloudflare's documentation, "Authenticated
Origin Pulls") to `certs/cloudflare-origin-pull-ca.pem`, switch the feature on (SSL/TLS, Origin
Server), and uncomment the two `ssl_client_certificate` / `ssl_verify_client` lines in
`nginx/msgproxy.conf`.

**Firewall.** Open TCP 80 and 443. nginx refuses everything that is not Cloudflare; a cloud
provider's firewall that allows only Cloudflare's ranges is a good second line. msgproxy's own
port is on the host's loopback, PostgreSQL on Docker's network.

**Webhook addresses.** Meta's callback URL is `https://<name>/v1/hooks/meta/<node>`, through
Cloudflare. Gateways can use the same address (`public_url = "https://<name>"`), or reach
msgproxy directly over WireGuard (`MSGPROXY_BIND`, [networking.md](networking.md)).

**When something is wrong:**

| What you see | Usually |
|---|---|
| Everything answers `403` | The request did not come from Cloudflare's addresses: the DNS record is not proxied, Cloudflare reaches the origin over IPv6 through Docker's proxy (above), or the lists are old (run `./nginx/cloudflare-ips.sh --reload`). |
| Cloudflare `526` / `525` | The origin certificate is missing, expired or not for this name, or the mode is not Full (strict) with an origin certificate. |
| Cloudflare `521` / `522` | nginx is not running or not reachable on 443 (`docker compose -f compose.prod.yaml ps`, the firewall). |
| Cloudflare `502` / `504` | nginx is up but msgproxy is not (`docker compose -f compose.prod.yaml logs msgproxy`). |
| "Too many redirects" | The encryption mode is Flexible. |
| Clients get an HTML challenge page | Bot Fight Mode or a challenge rule (above). |

**Without Cloudflare**, the site needs three changes: remove the two `if ($from_cloudflare = 0)`
blocks and the Cloudflare section at the top of `nginx/msgproxy.conf`, set `X-Forwarded-For` to
`$proxy_add_x_forwarded_for`, and use a publicly trusted certificate (Let's Encrypt) instead of
an origin certificate.

`msgproxy serve` applies pending migrations at start; `msgproxy migrate` does only that.
Several instances can run against one database (the queue uses row locks).

### The image

`ghcr.io/rtlbd/msgproxy` is published by `.github/workflows/release.yml` for every release tag
([Releasing](#releasing)): `:0.2.0` for the release, `:0.2` and `:latest` moving with it. Pin a
version in `.env` (`MSGPROXY_VERSION=0.2.0`) to upgrade when you choose to:

```bash
docker compose -f compose.prod.yaml pull --ignore-buildable && docker compose -f compose.prod.yaml up -d --build
```

(`--ignore-buildable` and `--build`: the PostgreSQL image is built on the host from
`ops/backup`, not pulled.)

A package on ghcr.io starts out private. Either make it public (the package's settings on
GitHub), or log the host in once with a token that may read packages:
`docker login ghcr.io -u <user>` (a personal access token with `read:packages`).

To run a build of your own instead of a published one:
`docker build -t ghcr.io/rtlbd/msgproxy:latest .` on the host.

## First setup

```bash
MP="docker compose -f compose.prod.yaml exec msgproxy msgproxy"
# A variable set in your shell does not reach the container. Where a command below is given
# one (a node's API key, your name for the audit log), pass it with -e:
#   docker compose -f compose.prod.yaml exec -e MSGPROXY_OPERATOR=$USER \
#     -e MSGPROXY_NODE_API_KEY=… msgproxy msgproxy node add …

$MP tenant create acme
$MP key create --tenant acme --name billing-service     # prints mpk_… once

# Sessions appear after the first poll (health.poll_interval_secs). List and assign them:
$MP session list
$MP session assign --node node-1 --session <OpenWA session id> --tenant acme
$MP session assign --node node-1 --session <another> --tenant acme --pool marketing
```

msgproxy needs its webhook on every assigned session, on the session's node, to learn about
`delivered`/`read` receipts, instant status changes and inbound messages. Set **`public_url`**
(the address the nodes reach msgproxy at) and msgproxy registers it itself, keeps it in order
and removes it when a session is unassigned:

```toml
public_url = "https://msgproxy.internal"
```

`msgproxy session list` shows `registered`, or the node's refusal, per session. A node refuses a
private address unless its `SSRF_ALLOWED_HOSTS` lists msgproxy's host name; a registration that
failed is tried again every `registration.retry_secs`. Without `public_url`, register the
webhook by hand as in [api.md](api.md#post-v1hooksopenwanode). Without any webhook, messages
still send and fail over; only receipts, inbound messages and instant status changes are
missing (the poller still catches status changes within `poll_interval_secs`).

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
| `node list` | Nodes with their source, load (`sessions/max`), circuit state, failures and last error |
| `node add <name> --base-url … --api-key … [--max-sessions n]` | Adds a node while msgproxy runs ([Nodes at runtime](#nodes-at-runtime)) |
| `node add <name> --provider meta-cloud --account-id … --api-key … --webhook-secret …` | Adds a WhatsApp Business Account of the official Cloud API ([below](#the-official-cloud-api)) |
| `node disable <name>` / `node enable <name>` | Takes a node out of use (drains it) and back |
| `node remove <name> [--force]` | Removes a node that was added with `node add` |
| `node reset <name>` | Closes a node's circuit by hand |
| `webhook set --tenant … --url … [--events a,b] [--disabled]` | Sets a tenant's webhook endpoint; prints the signing secret when it creates it |
| `webhook show` / `rotate-secret` / `remove --tenant …` | Shows, re-keys or removes it |
| `webhook replay --tenant … [--event <id>] [--status …] [--type …] [--since …] [--until …] [--limit n] [--after <id>]` | Sends events again (default: `failed` and `skipped`), at most 1000 per run; when more match it prints the `--after` to continue with |
| `audit list [--tenant …] [--action …] [--limit n]` | The audit log, newest first |
| `healthcheck [--url …]` | Exit status of `GET /healthz`; used by the image's `HEALTHCHECK` |

Every command that changes something writes an audit record with the operator's name: the user
who ran `sudo`, else the logged-in user. In a container there is often no such user: pass
`--operator <name>` or set `MSGPROXY_OPERATOR`, for example
`docker compose -f compose.prod.yaml exec -e MSGPROXY_OPERATOR=$USER msgproxy …`.

## Plans: rate limits and quotas

A plan is a named set of limits; every tenant is on one. `none` means "no limit".

| Limit | Option | What it bounds |
|---|---|---|
| Request rate | `--requests-per-minute`, `--burst` | API requests of the tenant (all keys together). `--burst` is how many may come at once; default a tenth of the rate. |
| Daily quota | `--messages-per-day` | Messages accepted per UTC day |
| Monthly quota | `--messages-per-month` | Messages accepted per UTC calendar month |
| Queue cap | `--max-queued` | Messages of the tenant waiting (queued or sending) at once |
| Sessions | `--max-sessions` | Sessions the tenant may have, its own and those assigned to it. **0 (the default for a new plan, and for every plan made before this existed): the tenant cannot create sessions itself.** |
| Retention | `--retention-days` | Days message texts are kept (1–3650; `none`: as long as the tenant). **90 for a new plan; plans made before this existed keep texts until it is set** ([Data](#data)). |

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

Prices and the pricing page are part of a plan too ([Billing](#billing)):

```bash
$MP plan set starter --price BDT:month:1500 --price USD:month:15 --price BDT:year:15000 --public true
$MP plan set starter --price USD:month:none     # removes one price; the others stay
$MP plan list                                   # PUBLIC and PRICES columns
```

`--price CURRENCY:INTERVAL:AMOUNT` (repeatable) takes `BDT` or `USD`, `month` or `year`, and an
amount in the currency's unit with at most two decimals; `none` removes it. `--public true`
offers the plan on the pricing page and in the App's plan list; a plan without `--public` is
still usable for tenants an operator puts on it.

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
| **`[stats]`** | | the dashboard's daily counts ([below](#the-dashboards-daily-counts)) |
| `interval_secs` | `60` | How often the recent days are counted again (10–3600) |
| `recount_days` | `3` | How many UTC days, today included, each run counts again (1–90) |
| **`[shutdown]`** | | |
| `drain_delay_secs` | `0` | Seconds `/readyz` answers 503 before the listener closes (0–300). Set it to a little more than your load balancer's health-check interval. |
| `grace_secs` | `40` | Seconds in-flight requests, sends and deliveries get to finish (1–3600). Keep it above every node's `timeout_secs` + 5. |
| **`[registration]`** | | only with `public_url` |
| `recheck_secs` | `3600` | How often a registration that is in order is looked at again on its node (≥ 60) |
| `retry_secs` | `300` | Delay before a failed registration is tried again (≥ 10) |
| `per_poll` | `5` | Sessions handled per node per poll (1–100) |
| **`[metrics]`** | | |
| `token` | none | The bearer token for `GET /metrics`, at least 16 characters. Not set: the route answers 404. |
| **top level** | | |
| `secret_key` | none | 64 hexadecimal characters; seals the secrets of nodes added with `node add`. `MSGPROXY_SECRET_KEY` overrides it. Needed only for such nodes. |
| `public_url` | none | Where the nodes reach msgproxy: `http(s)://host[:port]`, no path. Set: msgproxy registers its webhook on every session a tenant uses. |
| `trusted_proxy_hops` | `0` | Reverse proxies in front of msgproxy that append the client address to `X-Forwarded-For` (1 for one nginx, as in `compose.prod.yaml` and `config.minimal.toml`, also behind Cloudflare: that nginx passes only the client's address). 0 records the connection's address in the audit log. Setting it without such a proxy lets clients forge the recorded address. |
| **`[[nodes]]`** | | one block per node: a wa-gateway host, or a business account of the Cloud API |
| `name` | none | Stable id, `[a-z0-9-]`. Sessions are stored by it: never rename a node in use. |
| `provider` | `openwa` | `openwa` (a wa-gateway host) or `meta-cloud` ([the official Cloud API](#the-official-cloud-api)) |
| `base_url` | none | `openwa`: e.g. `https://wa-node-1.internal`, without `/api`. `meta-cloud`: not needed (`https://graph.facebook.com`) |
| `api_key` | none | `openwa`: an OpenWA key (`operator` or `admin`). `meta-cloud`: an access token for the business account |
| `webhook_secret` | none | The key this node's webhooks to msgproxy are signed with, ≥ 16 characters. `openwa`: the `secret` of the node's webhooks. `meta-cloud`: the App Secret of the Meta app |
| `timeout_secs` | `30` | Per-request timeout towards the node |
| `max_sessions` | none | `openwa` only: sessions the node should hold at most; new sessions are placed elsewhere once it is full |
| `account_id` | none | `meta-cloud`: the WhatsApp Business Account id |
| `verify_token` | none | `meta-cloud`: what Meta must present when it verifies the webhook URL, ≥ 16 characters; your choice |
| `api_version` | `meta_cloud.api_version` | `meta-cloud`: the Graph API version for this account |
| **`[meta_cloud]`** | | for `meta-cloud` nodes |
| `api_version` | `v25.0` | The Graph API version. Meta keeps a version for about two years; move to a newer one before it is removed |
| `poll_interval_secs` | `60` | How often an account's phone numbers are read (30–3600). Meta allows about 200 such calls per hour and account; all instances share one reading |
| `stale_after_secs` | `300` | A number not seen for this long is not used (> `poll_interval_secs`) |
| `confirm_secs` | `120` | How long an attempt whose answer was lost waits for Meta's webhook before the message ends `unknown` (10–3600) |
| `per_number_per_minute` | `600` | Sends through one number in any 60 s (1–10000). Meta's own limit is 80 per second by default |
| **`[app]`** | | the dashboard's accounts API ([below](#the-dashboard)) |
| `enabled` | `false` | `/app/v1` exists only when true |
| `name` | `msgproxy` | The service's name as people see it, e.g. in their authenticator app (no `:`) |
| `url` | none | Where people open the dashboard: `http(s)://host[:port]`, no path. Required when enabled. Links in e-mails point there; a browser request from another origin is refused. |
| `signup` | `true` | Whether anyone may create an account |
| `workspace_plan` | `default` | The plan of a workspace created in the dashboard. It must exist (`plan set`). |
| `max_owned_workspaces` | `3` | Workspaces one person may own (1–100) |
| `session_days` | `30` | How long a login lasts (1–365) |
| `cookie_secure` | `true` | Send the login cookie over HTTPS only. Turn off only for local development over HTTP. |
| `attempts_per_minute` | `20` | Requests a minute per client address to sign-up, login and password reset, in each instance (2–100000) |
| `api_url` | none | Where programs reach `/v1`, `http(s)://host[:port]`. Only shown: the App's examples (`curl`) use it. Not set: they use the App's own origin. |
| `export_max_rows` | `100000` | Messages in one CSV export of the message log (1–10000000); the export is streamed a page at a time |
| **`[email]`** | | required when `app.enabled` |
| `from` | none | The sender, e.g. `msgproxy <no-reply@example.com>` |
| `smtp_url` | none | `smtps://user:password@host:465` (TLS) or `smtp://user:password@host:587?tls=required` (STARTTLS). `MSGPROXY_SMTP_URL` overrides it. |
| `log_only` | `false` | Write e-mails to the log instead of sending them (development; bodies at `debug` level) |
| **`[console]`** | | the operator Console ([below](#the-console)) |
| `enabled` | `false` | `/console/v1` exists only when true; needs `app.enabled` |
| `url` | `app.url` | Where operators open the Console, `http(s)://host[:port]`, no path. A change from another origin is refused. |
| `session_hours` | `12` | How long a Console login lasts (1–720) |

Logging: `MSGPROXY_LOG` (an `EnvFilter`, default `info`, e.g. `msgproxy=debug,info`) and
`MSGPROXY_LOG_FORMAT=json` (the image's default). Logs go to stderr. Secrets are never logged
(`Debug` of the configuration redacts them).

Webhook deliveries connect directly: `HTTP_PROXY` / `HTTPS_PROXY` are ignored for them, because a
proxy would resolve names itself and defeat the private-address filter.

## Nodes at runtime

Nodes in `config.toml` need a restart to change. A node can also be added while msgproxy runs:

```bash
export MSGPROXY_SECRET_KEY=$(openssl rand -hex 32)      # once; give it to every instance

MSGPROXY_NODE_API_KEY=… $MP node add node-3 --base-url http://10.77.0.13:2785 --max-sessions 40
# In Docker: the secret key is the service's (`MSGPROXY_SECRET_KEY` in `.env`; run
# `docker compose -f compose.prod.yaml up -d` after setting it), and the node's key is
# passed into the container:
#   docker compose -f compose.prod.yaml exec -e MSGPROXY_NODE_API_KEY=… msgproxy \
#     msgproxy node add node-3 --base-url http://10.77.0.13:2785 --max-sessions 40
$MP node list
# NODE    SOURCE    IN USE  SESSIONS  CIRCUIT  …
# node-1  config    yes     38/40     closed
# node-3  database  yes     0/40      closed
```

- `node add` calls the node first (`GET /api/sessions`) and refuses one that does not answer
  (`--no-check` skips that). Running instances use the node within one poll interval.
- The key must be an OpenWA key of role `operator` that is **not restricted to certain
  sessions**: creating a session needs that.
- The node's API key and webhook secret are stored in the database **sealed** with
  `MSGPROXY_SECRET_KEY`. Keep that key out of the database's backups and give the same one to
  every instance; an instance without it logs `node from the database unusable` and carries on
  with the nodes of its file. There is no re-keying command yet: to change the key, remove the
  nodes and add them again.
- Without `--webhook-secret`, msgproxy makes one up, which is all that is needed when it
  registers the webhooks itself (`public_url`).
- `node add --replace` changes a node (its address, key, timeout, size). Its webhook secret
  stays as it is unless `--webhook-secret` names a new one. **A new secret is a change with a
  gap**: msgproxy checks webhooks against the new secret within one poll interval, while each
  of the node's sessions keeps signing with the old one until its webhook is registered again
  (`registration.per_poll` sessions per poll, with `public_url`; by hand otherwise). Receipts
  and inbound messages of a session are refused (`401`) in between, and the gateway drops a
  webhook after its retries. Change a webhook secret when the node is quiet. The same holds for
  `webhook_secret` of a node in `config.toml`.
- The address must be a plain `http(s)://host[:port]`: no credentials in it (the key is
  `--api-key`), no query. A sealed key opens only for the address it was added with, so an
  address changed directly in the database makes the node unusable rather than send its key
  elsewhere: change it with `node add --replace`.
- A name the database already knows from a configuration file (this instance's, or another's
  that polled it) is refused without `--replace`.
- `node disable` drains a node before maintenance: nothing is sent through it and no session is
  placed on it, while its state stays visible. `node enable` puts it back. Both, `node reset`
  and `session assign` work from a shell without `MSGPROXY_SECRET_KEY` too.
- `node remove` refuses while tenants have sessions on the node (`--force` overrides; they
  become `node_not_configured`).
- Passing a key in an environment variable keeps it out of the shell history and the process
  list; `--api-key` works too.

`max_sessions` is what placement keeps to; set the gateway's own `MAX_CONCURRENT_SESSIONS` to
the same number, as the hard limit.

Private addressing between msgproxy and the nodes: [networking.md](networking.md).

## The official Cloud API

A WhatsApp Business Account on Meta's Cloud API is a node of provider `meta-cloud`; its phone
numbers are its sessions. Use it for traffic that should not go through linked devices:
marketing, large volumes, anything that needs templates.

**At Meta** (business.facebook.com and developers.facebook.com):

1. A Meta app with the WhatsApp product, and a WhatsApp Business Account with at least one
   phone number that is registered for the Cloud API and has an approved display name.
2. A **system user** with access to the account and an **access token** with the permissions
   `whatsapp_business_messaging` and `whatsapp_business_management`. Tokens can expire: renew
   it before it does (below).
3. Note the **WhatsApp Business Account id**, and the app's **App Secret** (App settings,
   Basic).

**In msgproxy**, in `config.toml` (see `config.example.toml`) or at runtime:

```bash
# (In Docker, pass the two variables with `docker compose exec -e …`, as under "First setup".)
MSGPROXY_NODE_API_KEY='EAAG…' MSGPROXY_NODE_WEBHOOK_SECRET='<app secret>' \
  $MP node add meta-1 --provider meta-cloud --account-id 102290129340398
# node meta-1 answers: 2 phone number(s)
# verify token: 5b0c…            ← printed once; Meta is given it in the next step
```

**Back at Meta**, in the app's WhatsApp configuration:

4. Callback URL: `https://<public address of msgproxy>/v1/hooks/meta/meta-1`. Verify token:
   the one from above (or the `verify_token` you put in the file). Meta calls the URL at once;
   msgproxy must be running and reachable from the internet over HTTPS with a valid
   certificate.
5. Subscribe the **`messages`** field. Nothing else is needed.
6. The app must be subscribed to the business account (it is, when the number was added
   through the app's own setup; otherwise `POST /<account id>/subscribed_apps` with the token).

**Then** assign the numbers, as any session, by their phone number id:

```bash
$MP session list                                   # the account's numbers, PROVIDER meta-cloud
$MP session assign --node meta-1 --session 106540352242922 --tenant acme --pool official
```

A tenant chooses the official API by the pool it sends to (`"pool": "official"`); a tenant
whose only numbers are official ones uses nothing else. Keep official numbers and linked
devices in **separate pools** unless you mean a text to go through either.

What to know when running it:

- **Never twice.** The Cloud API cannot be asked "did you get this?", and has no idempotency
  key. When the answer to a send is lost, msgproxy does not send again: it waits
  `meta_cloud.confirm_secs` for Meta's webhook to report the message, and otherwise ends it
  `unknown`. That is why the webhook (steps 4 and 5) is not optional: without it every lost
  answer becomes an `unknown` message, and no message ever becomes `delivered`.
- **The 24-hour window.** A free-form text is only delivered within 24 hours of the recipient's
  last message to that number. Outside it Meta accepts the text and then fails it
  (`meta 131047`); send a template instead ([api.md](api.md#templates)). Templates are created
  and approved at Meta, not through msgproxy.
- **A number's standing.** `session list` shows each number's status and quality rating as Meta
  reports them, once a minute. A number that is not `CONNECTED` (or `FLAGGED`), not registered
  for the Cloud API, or blocked by Meta is not used; a lower rating puts a number behind the
  tenant's others.
- **Limits are Meta's.** msgproxy sends at most `meta_cloud.per_number_per_minute` through a
  number and keeps no daily count. When Meta refuses for a rate or messaging limit, the number
  is cooled down and another one is tried.
- **Renewing the token.** In `config.toml`: change `api_key` and restart. For a node added with
  `node add`: `MSGPROXY_NODE_API_KEY='<new token>' $MP node add meta-1 --provider meta-cloud
  --account-id … --replace`; the App Secret and the verify token stay as they are. A token
  that stopped working shows as the node failing (`node list`: `HTTP 401 190 …`), and its
  circuit opens until a good token is in place.
- **Several accounts of one app.** A Meta app has one callback URL. Point it at any one of the
  nodes of that app: msgproxy applies each notification to the node of the account it is
  about. Accounts of different apps need their own URL (their own node name in it).
- **What is not there for these nodes:** `max_sessions`, tenant-created sessions, QR codes,
  restarts and webhook registration. They are things a gateway's sessions need.
- **Not verified against Meta's live service.** This provider was built from Meta's published
  API description and documentation and tested against a stand-in for the Graph API. Try it
  with a test number first, and watch `session list`, `node list` and a first message end to
  end.

## Letting tenants add numbers

```bash
$MP plan set team --max-sessions 5
$MP tenant set-plan acme team
```

The tenant then creates and links sessions itself ([api.md](api.md#sessions)); each one is
placed on the node with the fewest sessions. `$MP tenant usage acme` shows how many it has.
Sessions you assign with `session assign` count towards the same limit and stay yours to manage:
the tenant cannot link, restart or delete them. That holds for a session a tenant created,
too, once you unassign it or assign it to another tenant: from then on it is yours.

Nothing a tenant starts is left half done on a node. A creation whose answer from the node was
lost is cleaned up by the poller (audit action `session.unfinished_removed`; the log says `a
session whose creation was never finished was deleted on the node`), and a deletion taken by an
instance without access to the node is finished by one that has. Sessions named `mp-…` on a
node are msgproxy's: do not create sessions with such names by hand.

## The dashboard

The accounts API of the dashboard ([app-api.md](app-api.md)) is off until it is configured:

```toml
[app]
enabled = true
url = "https://app.example.com"     # where people open the dashboard

[email]
from = "msgproxy <no-reply@example.com>"
# smtp_url in MSGPROXY_SMTP_URL (it holds a password): smtps://user:password@smtp.example.com
```

- **One origin.** Serve the dashboard's pages and `/app/v1` from `app.url`: nginx sends
  `/app/v1/` to msgproxy and everything else to the dashboard's files. The login cookie is
  sent to `/app` on that host only.
- **The plan.** Workspaces created in the dashboard start on `app.workspace_plan` (`default`):
  set its limits before opening sign-up (`$MP plan set default …`).
- **E-mail.** Sign-up, password resets and invitations send e-mail through an outbox in the
  database, with retries for about an hour; a message's text (with its single-use link) is
  deleted once it is sent or given up. Without a mail server, `email.log_only = true` writes them
  to the log instead: for development only, since nobody can verify an address then.
- **Two-factor login** needs `secret_key` (`MSGPROXY_SECRET_KEY`), the key that already seals
  the secrets of nodes added at runtime: it seals every authenticator's secret too. Keep it
  safe and unchanged: without it, or with another, nobody with two-factor login on can log in.
- **Several instances** share everything except the per-address request limit, which each
  instance keeps for itself.
- Expired logins and links, and e-mails older than 30 days, are deleted every 10 minutes.

A workspace is a tenant: it shows in `tenant list`, and the CLI manages its plan, keys and
sessions as before. Keys created in the dashboard show in `key list` too; who created them is
in the audit log (`key.create`, actor `user`).

### The dashboard's daily counts

The overview's chart and its counts by status come from `message_stats_daily`: messages per
workspace, UTC day (of `created_at`) and current status. It is a **periodic rollup**, not kept
on the send path: every `stats.interval_secs` (60) one instance, under a PostgreSQL advisory
lock, counts the last `stats.recount_days` (3) days again from `messages` in one transaction.
Sending is never slowed by it, and a message's later status (delivered, read) is picked up on
the next run. The numbers on the overview are therefore up to a minute old (the page says when
they were counted); the day's and month's quota use come from `tenant_usage` and are exact.

Days older than `recount_days` keep the counts of their last run. After a restore, after
deleting messages by hand, or to fill the table the first time on a database with history:

```bash
$MP stats recount --days 30     # counts the last 30 days again (1–3660)
```

It is safe while msgproxy runs: a run that finds another one going does nothing.

### Last use of API keys

`api_keys.last_used_at` is written after a request has been answered, at most once a minute per
key and instance, outside the request: it never holds up `/v1`. It can lag by a minute.

### The App (web/)

The dashboard's pages are a single-page application in `web/` (TypeScript, React, Vite,
Tailwind CSS, TanStack Query): sign-up, verification, login with two-factor, password reset,
account settings, workspaces, members and invitations, and each workspace's overview, numbers,
messages, inbound messages, test sends, API keys, API docs, webhook, usage and audit log. It is built to static files; there is no
Node server in production. It needs nothing but `/app/v1` on the same origin.

**Develop.** Node 22 or later:

```bash
# msgproxy with the dashboard on, for local use over HTTP (dev.toml):
#   [app]  enabled = true, url = "http://localhost:5173", cookie_secure = false
#   [email] log_only = true            (the links are in the log at debug level)
#   secret_key = "…"                   (openssl rand -hex 32; for two-factor login)
cargo run -- --config dev.toml serve

cd web
npm ci
npm run dev        # http://localhost:5173, sends /app/v1 to msgproxy on 127.0.0.1:8080
```

`MSGPROXY_URL` points the dev server elsewhere. `app.url` must be the address the browser
opens (`http://localhost:5173`): msgproxy refuses changes from any other origin. With
`email.log_only`, run msgproxy with `MSGPROXY_LOG=info,msgproxy=debug` to see the e-mails' links.

**Check**, as CI does (the `web` job):

```bash
npm ci && npm run licenses && npm run typecheck && npm run lint && npm test && npm run build
```

`npm test` runs the unit and component tests (Vitest, jsdom); they fake `/app/v1` and need no
server. One of them fails when [app-api.md](app-api.md) documents an error code the App has no
message for. `npm run licenses` is the npm side of `deny.toml`: what the built App contains must
be permissive (the fonts are OFL-1.1); build tools may also be MPL-2.0 (lightningcss, which Vite
needs) since none of them reach `dist/`.

The build has a second page, the operator Console (`console.html`, at `/console/` in
development): see [The Console](#the-console).

**Deploy.** `npm run build` writes `web/dist`. Serve it with the API on one origin:
[`nginx/app.conf`](../nginx/app.conf) serves the files on the App's host, sends `/app/v1/` to
msgproxy, answers every other path with `index.html` (the e-mailed links are
`/verify-email#token=…`, `/reset-password#token=…` and `/invitation#token=…`), caches the hashed
files in `/assets/` for good and `index.html` never, and sets a strict Content-Security-Policy.
With Compose:

1. Set the App's host in `nginx/app.conf` (`server_name`), and `[app] url` in `config.toml` to
   `https://` that host. The certificate in `./certs` must cover it.
2. `cd web && npm ci && npm run build`
3. Uncomment the two App lines of the `nginx` service in `compose.prod.yaml` and
   `docker compose -f compose.prod.yaml up -d`.

A new build of the App is a new `web/dist`; nginx serves it at once, without a restart.

**The privacy policy and the terms.** The App has both, at `/privacy` and `/terms`, linked from
sign-up (which states that creating an account accepts them), from every page before logging in
and from the pricing page. The text is fixed in `web/src/app/pages/legal.tsx`; the facts that
differ between deployments come from `GET /app/v1/legal`: who runs the service and where to
write (`[legal]` in `config.toml`), how long messages, events, the audit log, logins, e-mails,
exports and backups are kept (the retention settings and each public plan's `retention_days`),
the trial and the payment providers. Change a retention and the pages follow.

Before launch:

1. Set `[legal]`: at least `operator`, `contact_email` and `jurisdiction`
   ([config.example.toml](../config.example.toml)). Unset, the pages say "the operator of
   msgproxy" and give no address to write to.
2. Have a lawyer review the text for your jurisdiction and your customers' (Bangladesh's data
   protection law, the GDPR for customers in the EU, …). It is written from what msgproxy does,
   not as legal advice. Edit `legal.tsx` and its `LEGAL_UPDATED` date together; the policy
   promises an e-mail before a change that matters takes effect.

## The Console

The operator Console ([console-api.md](console-api.md)) does from a browser what the CLI does:
tenants (plan, suspend, reinstate, delete), plans, nodes, numbers, every tenant's messages,
failing webhooks with replay, the whole audit log, and "view as tenant" (the App, read-only).
It is off until configured:

```toml
[console]
enabled = true                          # needs [app] enabled
url = "https://console.example.com"     # default: app.url
```

**Operators** are App accounts with the operator flag, given at the CLI only:

```bash
$MP user list                              # every account: verified, two-factor, operator
$MP user operator grant ops@example.com    # warns when their two-factor login is off
$MP user operator revoke ops@example.com   # their Console logins end at once
$MP user disable ops@example.com           # no login at all, every login ends; `enable` undoes it
```

An operator must turn on two-factor login in the App (Account, Two-factor login) before the
Console lets them in, so `secret_key` is needed. Everything that is not a logged-in operator
gets `404` from the Console's routes: it does not show that it is there. Every call is in the
audit log as the operator (actor `operator`, with the user's id): changes under the CLI's
actions, reads as `console.read`, a look at a tenant's pages as `tenant.view_as` and an opened
message text as `message.text_viewed` in that tenant's own log.

**Suspending a tenant** (`$MP tenant suspend acme --reason "…"`, or the Console) refuses its
new messages with `402 payment_required` (a retry of a message accepted before, with its
`Idempotency-Key`, still gets its first answer: that message is sent) until `$MP tenant reinstate acme`; reading, keys and
webhooks keep working and queued messages are still sent. `$MP tenant delete acme --confirm
acme` deletes a suspended tenant with its keys, messages, events, members and audit records:
the numbers it created are deleted on their nodes, those assigned to it are unassigned.

**Deploy.** The Console is built with the App (`web/dist/console.html`, see [The App](#the-app-web)).
Serve it on its own host, behind Cloudflare Access or an IP allowlist on top of its own login:
[`nginx/console.conf`](../nginx/console.conf) serves the Console's page for every path, sends
`/console/v1/` to msgproxy, and nothing of the App's API; `nginx/msgproxy.conf` answers
`/console/` with `404` on the API's host, so the Console's API cannot be reached around that
guard. Its login cookie is sent to
`/console` on that host only. Set its host in `server_name` and `[console] url` (the
certificate in `./certs` must cover it), and uncomment its line in `compose.prod.yaml` next to
the App's. In development the Vite server serves both: the Console is at
`http://localhost:5173/console/` (with `console.url` left out, it shares `app.url`).


## Billing

Workspaces pay for their plan in the App ([app-api.md](app-api.md#billing)): a trial when the
workspace is made, then one period at a time through a hosted checkout (SSLCommerz in BDT, Stripe
in USD) or by bank transfer. Nothing renews by itself and no card is stored. Off until
`[billing] enabled = true`, which needs the App (`[app]` with `url`). Tenants made with the CLI,
or before billing was turned on, have no subscription and are never billed or suspended by it.

### What an operator configures

1. **Prices**: none are in the code. `plan set NAME --price BDT:month:1500 --price USD:month:15
   --public true` for each plan to sell, or the Console's Plans page. The trial runs on
   `app.workspace_plan`; give that plan prices too, or workspaces cannot pay to stay on it.
2. **The invoice's seller** (`seller_name`, `seller_address`, `seller_tax_id`: your BIN) and
   `vat_percent` (0 by default; 15 adds 15 % VAT to every invoice).
3. **Bank transfer** (optional): `bank_transfer`, the account details shown in the App. The
   owner asks for an invoice there and uses its number as the reference; an operator marks it
   paid in the Console (Billing, Open invoices) when the money arrives.
4. **SSLCommerz** (BDT): a store from SSLCommerz (a sandbox store from
   developer.sslcommerz.com first). `[billing.sslcommerz]` with `store_id`, and the store
   password in `MSGPROXY_SSLCOMMERZ_STORE_PASSWORD` (or `store_password`); `sandbox = true`
   uses `sandbox.sslcommerz.com`, `false` the live `securepay.sslcommerz.com`. In the merchant
   panel, set the IPN URL to `https://<app host>/billing/sslcommerz/ipn`. msgproxy sends the
   success, fail and cancel addresses with each session.
5. **Stripe** (USD): `[billing.stripe]` with the secret key in `MSGPROXY_STRIPE_SECRET_KEY`
   (`sk_test_…` or a restricted `rk_test_…` with Checkout Sessions write; `sk_live_…` only with
   `live = true`, and a test key is refused with `live = true`, so a mix-up does not start). In
   the Stripe dashboard, add a webhook endpoint `https://<app host>/billing/stripe/webhook` with
   the events `checkout.session.completed`, `checkout.session.async_payment_succeeded`,
   `checkout.session.async_payment_failed` and `checkout.session.expired`; its signing secret
   (`whsec_…`) goes in `MSGPROXY_STRIPE_WEBHOOK_SECRET`.
6. **The callbacks' address**: `billing.callback_url` (default `app.url`) must reach msgproxy at
   `/billing/`: `nginx/app.conf` passes `/billing/` on the App's host. The providers call it
   from the internet, so it cannot sit behind Cloudflare Access.

Secrets are never logged: the configuration's debug output shows `<redacted>`, and errors from
SSLCommerz's API are logged without the address (which carries the store password). Keep them in
`.env` (`MSGPROXY_…`), not in `config.toml`. A provider without its section is simply not
offered.

### How a payment counts

- **SSLCommerz**: the IPN (`POST /billing/sslcommerz/ipn`) and the browser coming back
  (`/billing/sslcommerz/return/{payment}/success|fail|cancel`, then a redirect to the App) are
  never trusted as they are. msgproxy asks SSLCommerz's validation API about the `val_id`, and
  applies the payment only if it is `VALID` (or `VALIDATED`), for this transaction, with the
  invoice's amount and currency. A failure or cancellation is confirmed with SSLCommerz's
  transaction query before the payment is marked so.
- **Stripe**: only the webhook counts. Its `Stripe-Signature` is checked (HMAC-SHA256 with the
  signing secret, at most `tolerance_secs` (300) old; `400` otherwise), the session must be the
  one msgproxy opened for the payment, paid, with the invoice's amount and currency.
- A callback seen before changes nothing (`payment_events`, written in the same transaction as
  the payment). Applying a payment, the invoice and the subscription's new period (and lifting a
  suspension that billing made, never an operator's) is one transaction. Billing's suspensions
  carry a reason starting `billing: `; one an operator made (with their own reason) stays, even
  on a tenant billing had suspended before and the operator had reinstated.
- What does not match (amount, currency, a plan that no longer exists, an invoice voided
  meanwhile, SSLCommerz's risk flag) is not applied: the payment waits in **review**. In the
  Console, Billing, filter Payments by "Needs review": accept it (it then pays its invoice), or
  refund it in the provider's dashboard and record the refund.

### The billing job

Every `interval_secs` (60) each instance takes due subscriptions with `FOR UPDATE SKIP LOCKED`,
so several instances never handle one twice, and moves each one step, in one transaction with its
audit record and e-mail:

| When | Then |
|---|---|
| `reminder_days` (3) before a trial or paid period ends | E-mail the owner (and the billing address) once |
| A trial or period ends unpaid | `past_due`; e-mail that a payment is due. Sending goes on. |
| A paid period ends on a plan priced 0 | The next period starts by itself (`billing.renewed`) |
| `grace_days` (7) after the end, still unpaid | `suspended`: the tenant's sends answer `402 payment_required`; reading, paying and exporting work. E-mail. |
| A subscription cancelled for its period's end | `cancelled` at the end, and suspended the same way |

A payment makes the subscription `active` at once and lifts the suspension it caused. Trials can
be extended from the Console (the tenant's page) for a workspace that never paid.

### Invoices and receipts

Invoice numbers (`INV-000042`) come from one counter in the database, taken in the invoice's
transaction: no gaps, no duplicates. An invoice keeps the seller, the buyer (the billing details
at the time), the period, the VAT rate and amounts. The App and the Console print it as an HTML
page (`…/invoices/{id}/print`); the browser's Print saves it as PDF, and once paid the same page
is the receipt. Invoices, payments and refunds outlive their tenant: deleting a tenant keeps
them under a stub tenant ([Data](#data)).

### Testing without merchant accounts

The integration tests (`tests/billing.rs`) run both providers against local mocks (wiremock):
valid, forged, duplicate, wrong-amount and risky callbacks, the job's states, suspension and
reinstatement. To try the flows by hand, use SSLCommerz's sandbox store and Stripe's test mode
(`stripe listen --forward-to localhost:8080/billing/stripe/webhook` prints a `whsec_` for a
local run); `base_url` and `api_base` point msgproxy at another address for both.
## Data

How long message texts are kept, workspace exports, and deleting workspaces and accounts
([app-api.md](app-api.md#data) for what people see). One job runs it on every instance, every
`data.interval_secs` (300); a second worker builds exports. Both share the work through row
locks (`FOR UPDATE SKIP LOCKED`) and leases, so any number of instances can run them, and each
run's work is bounded.

```toml
[data]
interval_secs = 300          # how often the retention, purge and expiry job runs
retention_batch = 1000       # rows cleared per statement
retention_max_batches = 50   # statements per run, over all tenants (round robin)
deletion_grace_days = 7      # between a workspace's deletion and the purge of its data
purge_batch = 2000           # rows deleted per statement while purging
purge_max_batches = 50       # statements per run
export_dir = "/var/lib/msgproxy/exports"   # optional; without it exports are kept in the database
export_link_hours = 24       # how long a ready export can be downloaded
export_max_rows = 1000000    # messages, events and audit records, each, per export
export_poll_secs = 5         # how often the export worker looks for work
```

**Retention.** A plan's `retention_days` (`plan set --retention-days 30`, or the Console's
Plans; `none` keeps texts) is applied to its tenants' finished messages (`sent`, `delivered`,
`read`, `failed`, `unknown`) and their `message.received` events once they are older than that
many days: `messages.body` becomes empty, a template keeps only its name and language, an
inbound event's `text` (and its quoted message's) becomes `null`, and `redacted_at` is set.
Nothing else changes: statuses, attempts, `message_stats_daily`, usage and invoices stay. A
message still queued or being sent is never touched, so the dispatcher always has its text, and
an event is cleared only once its delivery to the webhook has ended. The job reads through the
partial indexes `messages_retention` and `tenant_events_retention` (rows not yet cleared), so a
run costs the rows it clears, whatever the table's size. A first run on a large database clears
the backlog over several runs (`retention_max_batches` × `retention_batch` rows each); it logs
`retention: texts cleared`.

**Exports.** The owner asks in the App; the worker claims a queued export (5-minute lease,
renewed while it writes, taken over if an instance dies; three tries), writes gzip JSON lines
and e-mails the link. With `export_dir` the file is written there (`export-<id>.jsonl.gz`,
through a `.part` file and a rename), and **every instance must see the same directory** (a
shared volume), since any one serves the download; without it the file is a `bytea` in
`exports` (fine for small workspaces; mind the database's size). After `export_link_hours`
the job marks it `expired` and deletes the file or the data.

**Deleting a workspace.** The owner deletes a workspace in the App (typed short name): at once
it is `deleting`, sending answers `409 workspace_deleting`, its numbers are released (those it
created are deleted on their nodes by the poller, as `session delete` does; the operator's are
unassigned) and the owner is e-mailed. While it is `deleting` it gets no new number:
`POST /v1/sessions` and `session assign` answer `409 workspace_deleting`, and a number a node
was still creating for it is deleted again. `deletion_grace_days` later the job purges it in batches
(`purge_batch` rows a statement, `purge_max_batches` a run over all due workspaces; a large
workspace takes several runs), then removes the tenant: entirely when it has no invoices or
payments, otherwise it leaves a stub (status `deleted`, name `deleted-<id>`) that keeps
`invoices`, `payments` and `refunds`. Export files go with it. Until the purge starts, the
owner (the Data page) or an operator (the Console's Deletions, or the tenant's page) can cancel:
the workspace gets its standing back, not its numbers.

`tenant delete` and the Console's delete still delete at once (a suspended tenant, or one in
its grace period), and keep billing records the same way: the CLI says
`billing records kept` when it leaves a stub.

**Deleting an account.** A person who owns no workspace (nor one being deleted) deletes their
account in the App; it is immediate. Operators' accounts are refused: revoke the role first
(`user operator revoke`).

The audit log records `export.request`, `export.ready`, `export.download`, `workspace.delete`,
`workspace.delete_cancel`, `workspace.purge` (actor `system`, component `data`) and
`user.delete`.

**Rolling back** a release with this phase: the previous version ignores the new columns and
tables, but treats a `deleting` tenant as able to send (cancel pending deletions first, or
suspend those tenants), and it refuses a configuration file with a `[data]` section: remove the
section before starting it.

## Metrics

Set a token and point Prometheus at `/metrics`:

```toml
[metrics]
token = "a-long-random-string"
```

```yaml
scrape_configs:
  - job_name: msgproxy
    authorization: { credentials_file: /etc/prometheus/msgproxy.token }
    static_configs: [{ targets: ["msgproxy-1:8080", "msgproxy-2:8080"] }]
```

Counters are per instance: `sum` them. Gauges describe the shared database, so every instance
reports the same value: use `max` (or one instance).

| Metric | Type | |
|---|---|---|
| `msgproxy_messages_accepted_total` | counter | Messages accepted (`202`) |
| `msgproxy_api_refusals_total{reason}` | counter | `429`s: `rate_limited`, `quota_exceeded`, `queue_full`; `402`: `suspended` |
| `msgproxy_send_attempts_total{node,outcome}` | counter | Sends to a node: `sent`, `not_sent`, `rejected`, `ambiguous`, `unknown` |
| `msgproxy_send_duration_seconds{node}` | histogram | How long a node took to answer a send |
| `msgproxy_messages_ended_total{status}` | counter | Messages that left the queue: `sent`, `failed`, `unknown` |
| `msgproxy_receipts_total{status}` | counter | Receipts applied: `delivered`, `read`, `failed` |
| `msgproxy_inbound_messages_total{result}` | counter | Inbound messages: `forwarded`, `ignored` |
| `msgproxy_webhook_deliveries_total{result}` | counter | Requests to tenant endpoints: `delivered`, `failed`, `refused` |
| `msgproxy_node_polls_total{node,result}` | counter | Polls: `ok`, `failed`, `skipped` (circuit open) |
| `msgproxy_node_circuit_opens_total{node}` | counter | Circuit openings |
| `msgproxy_session_recovery_total{node,step}` | counter | `begun`, `start_ok`, `start_failed`, `recovered`, `abandoned` |
| `msgproxy_hook_registrations_total{node,result}` | counter | `created`, `updated`, `unchanged`, `removed`, `failed` |
| `msgproxy_queue_messages{status}` | gauge | Messages `queued` and `sending` |
| `msgproxy_queue_due_messages` | gauge | Queued messages whose attempt is due now |
| `msgproxy_queue_oldest_due_seconds` | gauge | How long the longest-waiting due message has been due |
| `msgproxy_sessions{node,status}` | gauge | Assigned sessions by the status their node reports |
| `msgproxy_sessions_eligible{node}` | gauge | Assigned sessions that could send right now |
| `msgproxy_sessions_recovering{node}` | gauge | Sessions being started again |
| `msgproxy_node_circuit_open{node}` | gauge | 1 while nothing is sent to the node |
| `msgproxy_node_consecutive_failures{node}` | gauge | Failures in a row |
| `msgproxy_node_enabled{node}` | gauge | 0 while the node is disabled |
| `msgproxy_node_sessions{node}`, `msgproxy_node_max_sessions{node}` | gauge | Sessions on the node, and its capacity when it has one |
| `msgproxy_tenant_events{status}` | gauge | Events not yet delivered: `pending`, `delivering` |
| `msgproxy_webhook_endpoints_paused` | gauge | Tenant endpoints paused after failures |
| `msgproxy_backup_failing` | gauge | 1 when a restore would lose data or fail ([Backups and restore](#backups-and-restore)) |
| `msgproxy_backup_last_success_timestamp_seconds{kind}` | gauge | When the newest `backup` and test restore (`verify`) that succeeded finished |
| `msgproxy_draining`, `msgproxy_database_up`, `msgproxy_build_info{version}` | gauge | This instance |

No series is per tenant. Worth alerting on:

```yaml
- alert: MsgproxyNodeDown          # nothing is sent through this node
  expr: max by (node) (msgproxy_node_circuit_open) == 1
  for: 2m
- alert: MsgproxyNoUsableSession   # a node with sessions, none of which can send
  expr: max by (node) (msgproxy_sessions_eligible) == 0 and max by (node) (sum by (node, instance) (msgproxy_sessions)) > 0
  for: 5m
- alert: MsgproxyQueueStuck        # due messages are not being picked up
  expr: max(msgproxy_queue_oldest_due_seconds) > 120
  for: 5m
- alert: MsgproxyUncertainSends    # sends whose outcome the gateway could not tell
  expr: sum(rate(msgproxy_send_attempts_total{outcome=~"ambiguous|unknown"}[10m])) > 0.1
  for: 10m
- alert: MsgproxyBackupFailing     # the archive fails, or no good backup in 26 hours
  expr: max(msgproxy_backup_failing) == 1
  for: 10m
```

`msgproxy_queue_oldest_due_seconds` also grows when a tenant simply has no usable session; read it
together with `msgproxy_sessions_eligible`.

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

## Backups and restore

`compose.prod.yaml` backs the database up to an S3-compatible bucket (Cloudflare R2, AWS S3, or
any other) with [WAL-G](https://github.com/wal-g/wal-g), encrypted on the host to an OpenPGP key
whose private half never is on it.

| What | When | Restores |
|---|---|---|
| WAL (every change) | As it is written; at the latest `BACKUP_ARCHIVE_TIMEOUT` (60) seconds after the last change | Any moment of the last `BACKUP_KEEP_DAYS` (7) days, with a base backup |
| Base backup (a copy of the data directory) | Daily at `BACKUP_AT` (21:30 UTC, 03:30 in Dhaka), and at once when there is none | The starting point of a restore |
| Dump (`pg_dump`, without the exports' files) | With the base backup | The database as it was then, into any PostgreSQL 17; for when the WAL cannot be used |
| Test restore (`verify`) | By hand, with the private key; weekly (`BACKUP_VERIFY_DAY`, 7 = Sunday) when the service has that key | Nothing: it restores the newest base backup and its WAL into a scratch directory and reads them, and reads the newest dump |

At most a minute of changes is lost with the host. Data is kept between 7 and 8 days (the base
backup that starts the 7-day window, and the WAL after it), then deleted, dumps included: a
privacy policy can say "backups are kept for 8 days".

Two services do it, from one image built from `ops/backup/Dockerfile` (the official
`postgres:17-alpine` with WAL-G; the data directory is the same): `postgres` archives the WAL
(`archive_command`), `backup` runs `msgproxy-backup run` (base backups, dumps, retention, test
restores, and every 5 minutes a check of the archiver). Without `BACKUP_S3_PREFIX` both say
`backups are OFF` in their logs and nothing else changes.

### Setting it up

1. **A bucket** and a key for this host alone, allowed to read and write that bucket only.
   For R2: a bucket, then an API token with "Object Read & Write" on it; the endpoint is
   `https://<account id>.r2.cloudflarestorage.com`. Turn on the bucket's versioning or object
   lock if the provider has it, so that a stolen key cannot erase the backups.

   **Nothing between the host and the bucket may change a request's headers.** WAL-G's S3
   client (aws-sdk-go-v2) signs `Accept-Encoding: identity` with the rest; an HTTPS proxy that
   rewrites it makes the service answer every request `403 Invalid signature`.
   `ops/backup/test/e2e.sh` can run against the bucket before you rely on it (its header says
   how); it uses a folder of its own and deletes it at the end.
2. **An OpenPGP key pair**, made on your own computer, not on the server:

   ```bash
   gpg --quick-gen-key 'msgproxy backups' rsa4096 encr never      # asks for a passphrase
   gpg --armor --export 'msgproxy backups' > backup-public.asc
   gpg --armor --export-secret-keys 'msgproxy backups' > backup-private.asc
   ```

   Put `backup-public.asc` next to `compose.prod.yaml` (`chmod 644`). Keep
   `backup-private.asc` and its passphrase off the server, in two places (a password manager
   and an offline copy): without them no backup can be read.
3. **`.env`** (`.env.example` lists them):

   ```bash
   BACKUP_S3_PREFIX=s3://msgproxy-backups/production
   BACKUP_S3_ENDPOINT=https://<account id>.r2.cloudflarestorage.com
   BACKUP_S3_REGION=auto
   BACKUP_S3_ACCESS_KEY_ID=…
   BACKUP_S3_SECRET_ACCESS_KEY=…
   BACKUP_PGP_PUBLIC_KEY_FILE=./backup-public.asc
   BACKUP_HEARTBEAT_URL=https://hc-ping.com/…    # optional, see below
   ```

   One prefix per deployment: two databases must never write to the same one.
4. `docker compose -f compose.prod.yaml up -d --build`. The `backup` service takes the first
   base backup and dump at once; then:

   ```bash
   docker compose -f compose.prod.yaml exec backup msgproxy-backup list    # what is there
   docker compose -f compose.prod.yaml exec backup msgproxy-backup check   # ok, or why not
   ```

5. Run a test restore now, with the private key, from your computer or the server (it changes
   nothing):

   ```bash
   docker compose -f compose.prod.yaml run --rm --no-deps \
     -v "$PWD/backup-private.asc:/etc/msgproxy-backup/private.asc:ro" \
     -e WALG_PGP_KEY_PATH=/etc/msgproxy-backup/private.asc -e WALG_PGP_KEY_PASSPHRASE \
     backup msgproxy-backup verify
   ```

   The `backup` service's weekly test restore needs the private key too. It has only the public
   one, so it logs `weekly test restore skipped` instead: run the line above yourself every week
   or so. (Giving the service the private key, by pointing `BACKUP_PGP_PUBLIC_KEY_FILE` at it,
   turns the weekly run on, but then the host can read every backup.)

**Knowing that it works.** The Console's **Backups** page shows the state (ok, warning,
failing, off) and why, the newest backup and test restore, the span a restore reaches, the
setup and the last 30 jobs; its Overview says so when backups fail or are off, and `/metrics`
has `msgproxy_backup_failing`. The backup service writes these to the database itself
(`backup_runs`, `backup_service`: each job, its own start, and its check when the result
changes), best effort: a backup never fails because they could not be written. The page only
reads, with one exception: **Back up now** asks the backup service for a backup (a row in
`backup_requests`, which it looks for every 30 seconds), for before an upgrade or a risky
change. It never restores. A test restore run by hand (`verify`, above) is recorded too, when it
can reach the database (with `run`, as above, it can).
`BACKUP_HEARTBEAT_URL` (healthchecks.io, Uptime Kuma, …) is called
after each daily backup, and with `/fail` appended when a backup, a test restore or a check
fails: set the monitor to expect one call a day. `check` fails when the archiver's last attempt
failed or the newest base backup is older than 26 hours. When the archiver fails, WAL piles up
in the data directory until the disk is full: the PostgreSQL log says why (a wrong key, an
unreachable bucket).

The bucket holds `clusters/<id>/` (a cluster's base backups and WAL; the id is PostgreSQL's
system identifier, so a database loaded from a dump, which is a new cluster, never mixes its WAL
with the old one's) and `dumps/`. The folder of a cluster that is no longer written to goes
after the same 8 days.

### Restoring

`ops/backup/restore.sh`, on the host, with the private key:

```bash
export WALG_PGP_KEY_PASSPHRASE='…'
ops/backup/restore.sh --key backup-private.asc                            # up to the newest WAL
ops/backup/restore.sh --key backup-private.asc --to 2026-12-17T08:30:00Z  # as it was then (UTC)
ops/backup/restore.sh --key backup-private.asc --dump latest              # from a dump
```

The Console's Backups page writes this command for what you choose (a moment in your time zone,
turned into UTC and checked against what the backups reach, the newest data, or a dump). It shows
what is in the bucket and asks, then:

1. stops msgproxy, the backup service and PostgreSQL;
2. copies the data directory to a volume `msgproxy_pgdata_before_restore_<time>` (not with
   `--no-copy`, for when the disk is short or the data directory is lost anyway);
3. fetches the newest base backup finished before the target and replays the WAL up to it, as a
   new timeline (or loads the dump into a new, empty database);
4. starts PostgreSQL and runs **`msgproxy after-restore --yes`**;
5. starts everything and takes a base backup of the restored database.

On a new host: install as in [Run with Docker Compose](#run-with-docker-compose), with the
same `.env`, `config.toml` and public key, then run `restore.sh` before the first `up` (it
restores into the empty volume). When it fails, msgproxy stays stopped: fix the cause (it
prints it) and run it again.

**Why `after-restore`.** A backup is older than what it replaces. A message that was `queued`
or `sending` in it may have been sent after the backup was taken, and that sending is not in the
database: sending it again could deliver it twice (OpenWA's idempotency key does not cover
another session, and the Cloud API has none). `msgproxy after-restore --yes` ends every such
message as `unknown`, with `error` "restored from a backup: it may have been sent after the
backup was taken" and a `message.unknown` event for the tenant's webhook, so none is sent again.
It also ends every login and every unused password-reset link (a login ended after the backup
would otherwise work again), recounts the daily counts, and records `database.after_restore` in
the audit log. Without `--yes` it only says what it would change. `restore.sh` runs it; after a
restore done any other way, run it before the first `msgproxy serve`, with every instance
stopped.

**After a restore**, what happened after the backup's end is gone, and some of it has to be done
again by hand. `after-restore` prints where the database ends (its newest message, audit record
and payment). The Console's Backups page shows the same as a checklist (with the workspaces whose
messages ended `unknown`, and whether a backup was taken since), and its Overview asks until an
operator marks it done (`database.restore_reviewed`):

- payments made after that: check them with SSLCommerz and Stripe, and mark them in the
  Console's Billing;
- what was undone: API keys revoked, tenants suspended, workspace deletions asked for, plan
  changes (the logs of that time, or the people who did them, tell);
- tell the tenants which hours were lost: keys made then are gone, and messages queued then
  ended `unknown`;
- `docker volume rm` the `…_before_restore_…` copy once it is no longer needed.

A restore with `--to` goes back within one database (cluster); `--cluster ID` picks one from
`msgproxy-backup list` when the bucket holds more than one (after a dump was loaded), otherwise
the one backed up last is used.

`ops/backup/test/e2e.sh` runs all of this against a local S3 server (CI runs it): a backup, a
restore up to a time, a restore from a dump, the test restore and the retention.

## Upgrading

Pull or build the new image and restart. Migrations are forward-only and run at start; take a
database backup first (`docker compose -f compose.prod.yaml exec backup msgproxy-backup now`,
[Backups and restore](#backups-and-restore)).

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

Upgrading to the release with inbound messages, webhook registration and metrics (migrations
`0009`–`0012`):

- This is the first release that accepts a database which a newer version has migrated further
  (migrations only ever add). From here on an old instance can restart in the middle of a
  rolling upgrade, and a release can be rolled back without restoring the database.
- The releases before it (migrations up to `0008`) do not have this. An instance of them that is
  already running keeps serving during the switch, but once the database is migrated it cannot
  be **started** again: it stops with `migration … was previously applied but is missing in the
  resolved migrations`. Going back across this upgrade means restoring the backup.
- `0010` and `0011` drop two indexes on `messages` (`CONCURRENTLY`, no lock) that the tenant-wise
  ones replaced.
- A tenant endpoint that takes **all** event types (the default) now also gets
  `message.received` once the node's webhook reports inbound messages. Tenants that do not want
  them name the types they want in `PUT /v1/webhook`.
- Nothing is registered on the nodes until `public_url` is set. A webhook that was registered by
  hand for the same URL is adopted, not doubled; msgproxy sets its secret to the node's
  `webhook_secret` and adds the `message.received` event.
- `/metrics` stays off until `metrics.token` is set.

- **An upgrade stops before it starts if an index is INVALID** (`not migrating: the index … is
  INVALID`). `0010` and `0011` drop the indexes that `0007` and `0008` replaced; had one of
  those two builds been interrupted, the queue would be left without an index. Run the
  `REINDEX INDEX CONCURRENTLY <name>` the message names and start again. Nothing is changed
  before that. (With no migration pending, an invalid index only gets the warning.)
- A node outage that is in progress during the upgrade is still recovered from afterwards.

Upgrading to the release with nodes at runtime and tenant-created sessions (migrations `0013`
and `0014`):

- Every existing plan gets `max_sessions = 0`: no tenant can create sessions until a plan says
  how many.
- Nodes in `config.toml` keep working unchanged. `MSGPROXY_SECRET_KEY` is needed only once a
  node is added with `node add`.
- `0014` adds a small table (`session_provisions`) and one column on `sessions`; nothing to do.

Upgrading to the release with providers (migration `0015`):

- `0015` adds columns to `nodes`, `sessions` and `messages` (no rewrite, a moment's lock).
- Nothing changes for gateways. `GET /v1/sessions` and messages have new fields (`provider`,
  `quality`, `template`).
- Configure a `meta-cloud` node only **after every instance runs this release**: an instance of
  an earlier release does not know the provider, and could take a template for a text.

Upgrading to the release with the App's workspace pages (migrations `0019`–`0024`):

- `0019` and `0023` add columns to `api_keys` and `tenant_event_deliveries` (no rewrite, a
  moment's lock); `0020` adds `message_stats_daily`.
- `0021`, `0022` and `0024` build indexes `CONCURRENTLY` (no write lock): `messages
  (tenant_id, created_at, id)`, `messages (tenant_id, recipient, created_at, id)` and
  `tenant_event_deliveries (tenant_id, id)`. On a large `messages` table they take a while;
  an interrupted build leaves an INVALID index that `REINDEX INDEX CONCURRENTLY` repairs.
- The overview's chart starts from the last `stats.recount_days` days. To show the history:
  `msgproxy stats recount --days 30` once after the upgrade.
- Requests made to endpoints before the upgrade have no `tenant_id` in
  `tenant_event_deliveries` and do not show in the App's delivery log; they still show in an
  event's own log.
- `/v1` is unchanged.

If a start during an upgrade stops with `deadlock detected`, start again. A migration that
changes more than one table (`0013` and `0015` do) takes its locks while the instances still running
take theirs, and PostgreSQL may end the migration to let them pass; nothing was changed, and
the next start applies it.

## Releasing

A release is a tag `vX.Y.Z` on a commit of `main` whose `Cargo.toml` has that version:

```bash
# 1. Set the version: `version = "0.2.0"` in Cargo.toml, then `cargo check` (it updates
#    Cargo.lock). Commit both, through a pull request as any change.
# 2. Tag the merged commit and push the tag:
git tag v0.2.0 && git push origin v0.2.0
```

`.github/workflows/release.yml` then runs the whole CI for that commit and, only if it passes,
builds the image, checks that it says `msgproxy 0.2.0`, and pushes it to ghcr.io as
`ghcr.io/rtlbd/msgproxy:0.2.0`, `:0.2` and `:latest`.

- The tag must be the version in `Cargo.toml`; a tag that is not stops before anything is built.
- A pre-release (`v0.2.0-rc.1`, with `version = "0.2.0-rc.1"`) publishes only its own version:
  `latest` and `0.2` stay where they are.
- A published version is not replaced (the workflow refuses a version that is already on
  ghcr.io): to fix a release, release the next version.
- `.github/release-tags.sh` is what decides the names; run it by hand to see what a tag would
  publish: `GITHUB_REF_NAME=v0.2.0 GITHUB_REPOSITORY=rtlbd/msgproxy .github/release-tags.sh`.
- The image is built for `linux/amd64`.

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
