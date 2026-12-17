# msgproxy: dashboard and SaaS plan

The plan for milestone M4 ([plan.md](plan.md#m4-saas)): turning msgproxy from an API and a CLI
into a self-service product. A customer signs up, links a WhatsApp number, gets an API key and
pays, without the operator doing anything. The operator runs the whole service from a console
instead of `docker compose exec … msgproxy …`.

Status: phases 1 to 4 are built. Phase 1: accounts, logins with optional two-factor login,
workspaces, members and invitations. Phase 2: each workspace's overview, numbers with QR and
pairing-code linking, the message log with each message's page and CSV export, inbound
messages, test messages, API keys, the webhook endpoint with its delivery log and replay, usage
and the audit log ([app-api.md](app-api.md#workspace-pages)), with the App's pages for all of it
in `web/` ([operations.md](operations.md#the-app-web)). Phase 3: the operator Console
([console-api.md](console-api.md), [operations.md](operations.md#the-console)): operators made
at the CLI with two-factor login required, the overview, tenants (plan, suspend, reinstate,
delete), plans, nodes, numbers, messages with an audited text reveal, failing webhooks with
replay, the whole audit log, operators, and "view as tenant"; the CLI's logic is shared with it
(`src/ops.rs`). Phase 4, billing ([app-api.md](app-api.md#billing),
[console-api.md](console-api.md#billing), [operations.md](operations.md#billing)): prices per
plan, currency and interval set by the operator, a trial for each new workspace, subscriptions
whose job reminds, marks unpaid ones past due and suspends them after a grace period, invoices
with gapless numbers and a printable page, payment through SSLCommerz (BDT) and Stripe (USD)
hosted checkouts validated server-side, bank transfers marked paid in the Console, refunds
recorded, revenue per month, and the public pricing page. Data (phase 5) comes next. The
decisions taken so far, as defaults an operator can change, are [at the end](#decisions).

## Two applications, one backend

| | **App** (customers) | **Console** (operator) |
|---|---|---|
| Who | A tenant's people: owner, admins, developers, viewers | The people who run msgproxy |
| Where | `app.<domain>` | `console.<domain>`, behind Cloudflare Access or an IP allowlist |
| Sees | One workspace at a time (its own data only) | Everything: every tenant, node, session, message |
| Replaces | Asking the operator for keys, numbers and plan changes | The CLI (`tenant`, `plan`, `key`, `session`, `node`, `webhook`, `audit`) |

Both are front ends to msgproxy. The delivery path (queue, dispatcher, poller, webhooks) does not
change: the dashboard only reads what is there and calls the same `store` functions the API and
CLI call.

```
browser ──▶ nginx (Cloudflare) ──┬─▶ static files of the App / Console (SPA)
                                 └─▶ msgproxy
                                       /v1/...        API keys (unchanged, for customers' code)
                                       /app/v1/...    cookie session, a user in a workspace
                                       /console/v1/.. cookie session, an operator, 2FA required
                                       /billing/...   payment providers' callbacks
```

## Words

| Word | Means | Today |
|---|---|---|
| **User** | A person with an e-mail and a password who logs in | New |
| **Workspace** | What a customer pays for and sends from: numbers, keys, messages, a plan | The existing `tenants` row, unchanged. "Workspace" is only the UI's name for it. |
| **Member** | A user in a workspace, with a role | New |
| **Operator** | A user with access to the Console | New (today: whoever has a shell) |

One user can be in several workspaces (an agency with several clients, or staging and
production); one workspace has several users. This is the "projects" of the M4 list.

## What the App has (v1)

### Sign-up and account
- Sign up with e-mail and password; the e-mail is verified before anything can be sent.
- Log in, log out, forgot password, change password.
- Optional two-factor login (TOTP: Google Authenticator and the like), with recovery codes.
- "Sign in with Google": optional, see [open decisions](#open-decisions).
- Sign-up creates a workspace on the **trial** plan and makes the user its owner.

### Workspace switcher and members
- Switch between workspaces; create another one.
- Invite by e-mail, with a role; remove members; transfer ownership.

| Role | Can |
|---|---|
| Owner | Everything, including billing and deleting the workspace. Exactly one. |
| Admin | Everything except billing, ownership and deletion |
| Developer | API keys, webhooks, sending test messages, reading everything |
| Viewer | Reading only: numbers, messages, usage |

### Overview (the home page)
- Today and this month: messages accepted, sent, delivered, read, failed, unknown.
- Quota bars: day and month used out of the plan's limit; messages waiting out of the queue cap.
- Numbers at a glance: how many are ready, and any that need attention (disconnected, restricted,
  low quality), with the reason in words.
- Webhook endpoint state: healthy, failing, paused.
- A chart of messages per day over 30 days, by final status.

### Numbers (sessions)
- The list, from `GET /v1/sessions`: phone, name, pool, provider, status, health score and the
  reasons it is or is not eligible, translated into plain words (`cooling_down` → "Resting after
  a failed send, back in 2 min").
- **Add a number** (only where the plan's `max_sessions` allows): create, then link with the QR
  code shown live (refreshed while it is open) or with a pairing code typed on the phone. The
  page follows the session until it is `ready`.
- Restart (`start`) and delete a number the workspace created. Numbers the operator assigned are
  shown read-only, as the API already treats them.
- Official API numbers (Cloud API) are shown with their quality rating; they are added by the
  operator in v1.
- Pools: shown read-only in v1 ([decisions](#decisions)); the CLI's `session assign` sets
  them.

### Messages (the log)
- Search and filter: recipient, status, number, date range, idempotency key, message id.
- A message's page: the request, every attempt (number, time, outcome), the status history
  (`queued → sending → sent → delivered → read`), its webhook events and their deliveries, with
  a **replay** button.
- The text is shown only to Admin and Owner; others see the length and the first characters.
- Inbound messages (replies from recipients) in their own tab, if the workspace receives them.
- Export of the filtered list as CSV.
- Kept for the plan's retention period ([below](#retention-export-and-deletion)), then gone.

### Send a test message
- A form: recipient, text (or a template on an official number), optional pool or number. It
  calls the same code as `POST /v1/messages`, counts against the quota, and the result opens in
  the message's page. Shows the matching `curl` beside it.

### API keys
- Create (name, the key shown once with a copy button), list (name, prefix, created by,
  created at, last used), revoke.

### Webhooks and events
- The endpoint: URL, the event types, enable or disable, rotate the signing secret (shown once),
  send a test event.
- The delivery log: every request to the endpoint, its HTTP status, time taken, the response's
  first bytes.
- Replay one event, or everything that failed since a given time (`POST /v1/events/replay`).

### Usage and billing
- The current plan, its limits, what is used, when the period renews.
- Change plan (upgrade at once; downgrade at the end of the period).
- Pay: SSLCommerz (cards, bKash, Nagad, Rocket, internet banking) in Bangladesh, Stripe abroad.
- Invoices and receipts as PDF; billing name, address, BIN/VAT number.
- What happens when a payment fails: a reminder, a grace period, then the workspace is
  **suspended** (sends refused with `402 payment_required`; reading, paying and exporting still
  work). Nothing is deleted until the retention period after suspension runs out.

### Audit log
- What the workspace's users and keys did (`GET /v1/audit-logs`, plus the new dashboard
  actions), filterable by actor and action.

### Settings
- Workspace name, the default pool, time zone for charts (the quota periods stay UTC: the
  [API](api.md#limits) defines them that way).
- Its data (admins and the owner, the **Data** page): how long message texts are kept, exports,
  and deleting the workspace (owner only, typed confirmation, a grace period; see
  [below](#retention-export-and-deletion)).

### API docs
- Every member's page (`/w/{id}/api`): a quick start and every client route of [api.md](api.md),
  each with its fields, an example answer and the errors worth handling, and examples in curl,
  Go, Rust and PHP. The examples carry the workspace's own API address (`app.api_url`), its
  numbers and pools, and, for developers, its webhook URL. Routes for adding numbers show only
  when the plan allows it. A section on checking webhook signatures, with code in each language.
- **The key in the examples.** "Open API docs with this key" on a new key, or pasting a key,
  fills it into every example. A key is shown once and stored as a hash, so an existing key's
  "Docs" button can only name it and ask for it to be pasted (a key that does not start with
  its prefix is refused). The key stays in the tab's memory: never in the URL, history state,
  storage or a request to msgproxy; reloading, logging in or out forgets it. On screen it is
  masked, the Copy buttons copy it whole.
- A test fails when api.md documents a route the page does not have.

## What the Console has (v1)

Everything the CLI does today, with a page instead of a command, and more visibility.

| Page | Shows and does |
|---|---|
| **Overview** | Queue depth and age of the oldest message, sends per minute by outcome, nodes with an open circuit, numbers not ready, webhook endpoints paused. The same figures as `/metrics`, for people without Grafana. |
| **Tenants** | List with plan, status (trial, active, past due, suspended, being deleted, deleted), usage, numbers, last send. A tenant's page: members, numbers, keys (prefixes only), messages, invoices, audit. Change plan, extend a trial, suspend, reinstate, delete, cancel a deletion. |
| **Deletions** | Workspaces their owner asked to delete, with when their data goes; cancel one during its grace period. |
| **Plans** | `plan list/set/delete` with prices: rate limit, burst, day and month quotas, queue cap, max numbers, retention, price per currency and interval, whether it is offered on the pricing page. |
| **Nodes** | `node list/add/remove/enable/disable/reset`: provider, address, sessions out of capacity, circuit state and its history, last good poll. Add a Cloud API account. |
| **Numbers** | Every session on every node: owner, pool, health and reasons, assign and unassign, unassigned sessions waiting for an owner. |
| **Messages** | Every tenant's messages, the same detail page as the App. Bodies hidden unless the operator asks to see one (and that is audited). |
| **Webhooks** | Endpoints failing or paused, across tenants; replay on a tenant's behalf. |
| **Billing** | Payments, failed payments, refunds, revenue per month, manual payments (bank transfer) marked paid. |
| **Audit** | The whole audit log, every actor kind. |
| **Operators** | Who may log in to the Console. 2FA is mandatory. |
| **View as tenant** | Open the App as a tenant sees it, read-only, with a banner, for support. Every use is audited and shown to the tenant in its audit log. |

## What is not in v1

Each of these is a product of its own; they are left out on purpose so v1 ships.

| Not in v1 | Why, and what instead |
|---|---|
| **Shared inbox / chat UI** (agents answering customers) | A CRM is a different product. Inbound messages already reach the tenant's webhook. |
| **Bulk campaigns / broadcasts** (upload a CSV, send to all) | The biggest risk to linked-device numbers is a ban for bulk sending. When it comes, it goes through official API numbers and templates only. The API already sends at any volume for those who need it. |
| **Contact book, groups, tags** | Recipients are numbers in requests; msgproxy stores no address book beyond sticky routing. |
| **Chatbot / flow builder, auto-replies** | Belongs in the tenant's own system, fed by the inbound webhook. |
| **Template management** (create and submit templates to Meta) | Done in Meta's Business Manager for now ([plan.md](plan.md#m5-providers) lists it under "not yet"). |
| **Media messages** | The send path has text and templates only. |
| **Tenants adding Cloud API accounts themselves** (Embedded Signup) | Needs Meta's Tech Provider status; the operator adds them in v1. |
| **White-label / resellers** (own domain and logo for an agency's clients) | Later, on top of workspaces. |
| **Mobile apps** | The App is responsive and works in a phone's browser. |
| **SSO (SAML), SCIM** | Enterprise; later. |
| **Per-message pricing / prepaid credit wallet** | v1 sells plans (monthly quotas). Credits can come later if customers ask. |
| **Languages other than English in the UI** | Bangla next, once the text settles. |

## Backend changes

### New tables (one migration each, through the `add-migration` rules)

| Table | Holds |
|---|---|
| `users` | E-mail (unique, case-folded), password hash (argon2id), verified at, TOTP secret (sealed like node keys, under `MSGPROXY_SECRET_KEY`), recovery code hashes, operator flag, disabled at |
| `memberships` | `(user, tenant) → role` |
| `invitations` | Tenant, e-mail, role, token hash, expires at, accepted at |
| `user_sessions` | Login sessions: token hash, user, created, last seen, expires, address, user agent. Revocable ("log out everywhere"). |
| `email_tokens` | Verification and password-reset tokens (hash, kind, expires, used) |
| `subscriptions` | Tenant, plan, provider, provider's id, status (`trialing`, `active`, `past_due`, `suspended`, `cancelled`), current period, cancel at period end |
| `invoices` | Number, tenant, amount, currency, VAT, status, period, PDF location |
| `payments` | One row per attempt with a provider: amount, status, the provider's transaction id |
| `payment_events` | Provider callbacks already processed (de-duplication, as `webhook_events` does for nodes) |
| `message_stats_daily` | Counts per tenant, UTC day and final status, so charts do not scan `messages` |
| `exports` | A workspace's export: who asked, status and lease (a job), the gzip file (in the database or a directory), its counts, when its link expires |
| `workspace_deletions` | A workspace being deleted: who asked, when its data goes, the standing it gets back if the deletion is cancelled |

Changes to existing tables: `tenants` gets `display_name` (the slug `name` stays), `status` and
`trial_ends_at`; `plans` gets prices, `retention_days` and `public`; `api_keys` gets
`created_by` and `last_used_at` (written at most once a minute per key); `messages` and
`tenant_events` get `redacted_at` (the text was cleared by the retention job).

### New API surfaces

- `/app/v1/…`: the same shape as `/v1`, authenticated by a session cookie plus the workspace in
  the path (`/app/v1/workspaces/{id}/messages`), checked against the user's role. Where a `/v1`
  route exists, the handler is shared and only authentication differs.
- `/console/v1/…`: operators only; every call writes the audit log as the operator (as the CLI
  does with `MSGPROXY_OPERATOR`).
- `/billing/sslcommerz/ipn`, `/billing/stripe/webhook`: signed callbacks, de-duplicated, applied
  in one transaction with the subscription change.
- `402 payment_required` on `POST /v1/messages` for a suspended workspace; a trial past its end
  is suspended the same way.

### Security

| | |
|---|---|
| Cookies | `HttpOnly`, `Secure`, `SameSite=Lax`, host-only; the token is random, only its hash is stored |
| CSRF | A per-session token in a header on every state-changing call, and the `Origin` checked |
| Passwords | argon2id; breached-password check (k-anonymity) optional; login rate-limited per address and per account |
| 2FA | TOTP; mandatory for operators, optional for customers (an owner can require it for the workspace) |
| Console | Separate host, behind Cloudflare Access or an IP allowlist, on top of its own login |
| Secrets shown once | API keys, webhook signing secrets, recovery codes |
| Tenant isolation | Every `/app` query takes the workspace from the membership check, never from the request body |
| Audit | Logins, failed logins, every change, every "view as tenant", every message body an operator opens |

### E-mail

Verification, password reset, invitations, payment receipts, payment failed, trial ending,
number disconnected (optional per workspace). Sent through an SMTP provider from an outbox table
with retries, like tenant webhooks.

## Retention, export and deletion

Built in phase 5 ([app-api.md](app-api.md#data), [operations.md](operations.md#data)).

- **Retention.** A plan's `retention_days` (new plans: 90; plans made before phase 5 and
  `none`: kept as long as the workspace) is how long texts are kept. A job (`[data]`, every
  5 minutes on every instance, rows claimed with `SKIP LOCKED`, at most
  `retention_max_batches` batches a run) clears `messages.body`, a template's parameters and the
  text of `message.received` events older than that, and sets `redacted_at`. Only finished
  messages (`sent`, `delivered`, `read`, `failed`, `unknown`) are touched, so the dispatcher
  never meets a queued message without its text; an inbound event still being delivered to the
  webhook keeps its text until it is delivered or given up. Recipients, statuses, attempts,
  `message_stats_daily` (whose recount counts rows, not texts) and billing records stay. The
  App shows "text removed" for a cleared message.
- **Export.** The owner asks for an export of the workspace's messages, events and audit log;
  a background job (leases, so any instance builds it and a crashed one's is taken over) writes
  one gzip file of JSON lines, in the database or in `data.export_dir`, and e-mails a link to
  the Data page. The link carries no token: the file is downloaded only by the owner or an
  admin of that workspace, logged in, for 24 hours; then the job deletes it.
- **Deleting a workspace.** The owner types its short name; at once the workspace is
  `deleting` (`/v1` and the App refuse to send with `409 workspace_deleting`; reading, exports
  and cancelling still work), queued messages are no longer sent (its numbers are released at
  once: those it created are deleted on their nodes through the existing path, the operator's
  are unassigned) and the owner is e-mailed. After `data.deletion_grace_days` (7) a job deletes
  its data in batches; invoices, payments and refunds stay, under a stub of the tenant
  (`deleted`, its name replaced) when there are any. Until the purge starts, the owner or an
  operator can cancel: the workspace gets its standing back (active or suspended), not its
  numbers. An operator's immediate delete (`tenant delete`, the Console) keeps the invoices the
  same way.
- **Deleting an account.** A person who owns no workspace deletes their account from the
  Account page, with their e-mail address, password and (if on) a two-factor code. It happens at
  once: their logins end, they leave every workspace (each audit log records it) and the
  workspaces' audit records keep their id and e-mail as they were.

## Front end

| | |
|---|---|
| Stack | TypeScript, React, Vite, React Router; Tailwind CSS with the App's own small components (`web/src/ui`), no component library; TanStack Query for the API |
| Build | Static files, served by the existing nginx ([`nginx/app.conf`](../nginx/app.conf)); no Node server in production |
| Where it lives | `web/` in this repository, one package: `web/src/app` (the App), `web/src/ui` (shared components), `web/src/api` (the `/app/v1` client); `web/src/console` (the Console, a second page of the same build: `console.html`, on its own host). Built and checked in CI (`web` job) next to the Rust checks |
| Look | Bottle green and paddy-field grey-green, jute yellow for focus and the one thing that matters on a page, brick for what breaks; Bricolage Grotesque for headings, Hind Siliguri for text (it has Bangla, for when the UI is translated). The sign-in pages show a message's statuses, `queued` to `read`. The Console has the same parts in a night frame lit in jute, and "view as tenant" sits under a striped read-only band, so nobody takes one for the other. |
| Accessibility | Every control reachable by keyboard with a visible focus ring; errors announced (`role="alert"`) and tied to their field; animations off with `prefers-reduced-motion`; works from 320 px wide |
| Live data | Polling every few seconds where it matters (QR linking, a number's status, the overview); server-sent events later if polling proves too heavy |
| Responsive | Works on a phone, since many customers will open it there. Below 64 rem wide (`lg`) the rail becomes a drawer over the page (Escape or a tap beside it closes it) and a tab bar along the bottom holds the pages used most (App: Overview, Messages, Numbers, Send or Usage, More; Console: Overview, Tenants, Nodes, Messages, More), clear of the phone's safe areas. Below 40 rem (`sm`) every table (`Table` in `web/src/ui`) shows each row as a card, each cell labelled with its column's heading; a column whose heading only screen readers read (actions) takes the card's width, and `stack={false}` keeps a table of numbers in columns. A list shown as a preview on a longer page (a tenant's latest messages and audit records, a webhook's deliveries) shows its first rows on a phone, with "Show N more" for the rest (`phoneRows`). The Console's four status figures sit two by two on a phone. The message log's rarer filters fold behind "More filters". |

## Phases

| Phase | Delivers | Depends on |
|---|---|---|
| **1. Accounts** | Users, sign-up, e-mail verification, login, 2FA, workspaces and members, `/app/v1` authentication, the App's shell. **Built** ([app-api.md](app-api.md), `web/`). | An SMTP provider |
| **2. App core** | Overview, numbers with QR linking, messages log and detail, test send, API keys, webhooks and replay, usage, audit. **Built**, with the daily stats rollup (moved here from phase 5: the overview's chart needs it). | Phase 1 |
| **3. Console** | Every CLI action as a page, overview, view as tenant. **Built** ([console-api.md](console-api.md), `web/console.html`), with `tenants.status` (suspended tenants answer `402`). Prices, trials and billing states wait for phase 4; the Console's message list needs a tenant (or a message id), so it reads `messages` through the tenant's index. | Phase 1 |
| **4. Billing** | Plans with prices, trial, SSLCommerz and Stripe, invoices, suspension, the public pricing page. **Built** ([app-api.md](app-api.md#billing), [console-api.md](console-api.md#billing), [operations.md](operations.md#billing)), tested against mocked providers; live merchant accounts are the operator's to configure. The subscription's plan is the tenant's `plan`; invoices outlive their tenant since phase 5. | Phase 2; merchant accounts |
| **5. Data** | Retention, the workspace export, workspace deletion. **Built** ([app-api.md](app-api.md#data), [console-api.md](console-api.md#data), [operations.md](operations.md#data)), with account deletion; invoices and payments now outlive their tenant. Deferred: see [below](#deferred-from-phase-5). | Phase 2 |
| **Launch** | Landing page, terms of service and acceptable-use policy (opt-in only, no spam), privacy policy, status page | All of the above |

Phases 2 and 3 can run side by side once phase 1 is in.

## Decisions

Taken, each a default an operator changes without a new release:

| Decision | Default | Where it is changed |
|---|---|---|
| Prices | None in the code: a price per plan, currency (BDT, USD) and interval (month, year), set by the operator; only `public` plans are offered | `plan set --price BDT:month:1500 --public true`, the Console's Plans |
| Trial | 14 days on `app.workspace_plan` for every workspace made in the App; the Console extends one that never paid | `billing.trial_days`, `app.workspace_plan` |
| Renewal | Manual each period through hosted checkouts, SSLCommerz in BDT and Stripe in USD; no card is stored and nothing renews by itself; a bank transfer is marked paid by an operator in the Console | `[billing]`, `[billing.sslcommerz]`, `[billing.stripe]` |
| Late payment | A reminder 3 days before a trial or period ends; past due when it ends unpaid; suspended (sends `402`) 7 days later; a payment reinstates it at once | `billing.reminder_days`, `billing.grace_days` |
| Plan changes | During a trial or while unpaid: at once. While paid: a dearer plan at once once the prorated difference is paid; anything else at the period's end | — |
| Payments that do not match | An amount, currency or plan that does not match the invoice, or SSLCommerz's risk flag, puts the payment in review for an operator to accept or refund | The Console's Billing |
| VAT | None unless set; added to every invoice and printed with the seller's BIN | `billing.vat_percent`, `billing.seller_*` |
| Suspension | By an operator, with a reason; new messages answer `402`, reading keeps working | `tenant suspend` / `reinstate`, the Console |
| Operators | Made at the CLI only, two-factor login required, the Console on its own host | `user operator grant` / `revoke`, `[console]` |
| Sign in with Google | Not in v1 | — |
| Pools in the App | Read-only: shown, set by the operator (`session assign`) | — |
| Who may add numbers | Every plan, as many as its `max_sessions` (0: none) | `plan set --max-sessions` |
| Message bodies | Kept for the plan's retention; shown to admins and the owner only | `plan set --retention-days`, the Console's Plans |
| Retention | 90 days on a new plan; plans that existed before phase 5 keep texts until changed | `plan set --retention-days N\|none` |
| Deletion grace period | 7 days; cancellable by the owner or an operator until the purge starts | `data.deletion_grace_days` |
| Export link | 24 hours, downloadable by the owner and admins only, after logging in | `data.export_link_hours` |
| Size of a workspace export | 1 000 000 rows of each kind; past that the file says it was cut short | `data.export_max_rows` |
| Daily counts | Recounted every minute for the last 3 days | `[stats]` |
| Size of the messages CSV | 100 000 messages | `app.export_max_rows` |

## Deferred from phase 5

| Not built | Why, and what instead |
|---|---|
| A token in the export's e-mailed link | The link opens the Data page; the download needs the owner's or an admin's login, so a forwarded e-mail gives nothing away. |
| Restoring numbers when a deletion is cancelled | Self-service numbers were deleted on their nodes at once (sending had to stop); the owner adds them again. |
| A grace period for account deletion | An account owns no workspace when it is deleted, so nothing of a customer's is lost; it happens at once. |
| Clearing texts in the operator's copies (e-mail outbox, logs) | The outbox holds no message texts; logs never contain them. |
| Retention per workspace | Retention is the plan's; a workspace needing another one gets its own plan. |

## Open decisions

1. **Pricing**: the plans, their limits and prices in BDT and USD; how long the trial runs and
   how many messages and numbers it allows.
2. **Billing in Bangladesh**: SSLCommerz alone (it carries bKash and Nagad) is built, with manual
   renewal; bKash's own tokenized checkout for automatic renewal remains open.
3. **Sign in with Google**: at launch or later.
4. **Pools in the App**: let a workspace move its numbers between pools, or keep pools an
   operator setting.
5. **Who may add numbers**: every plan (with a small `max_sessions`), or paid plans only, given
   the ban risk on linked-device numbers.
6. **Domain names** for the App, the Console and the API.
7. **Message bodies**: keep them at all on the smallest plans, or store only metadata.
