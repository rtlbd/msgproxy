// The client of /console/v1 (docs/console-api.md). It is the App's client pointed at the
// Console: the same CSRF handling and errors, and "view as tenant" reuses the App's pages with
// the workspace path `/view/{id}`, read-only.

import { api, query } from "../api/client";
import type {
  AuditPage,
  BillingDetails,
  BillingStatus,
  Currency,
  Interval,
  Invoice,
  Payment,
  Price,
  Subscription,
  AuditRecord,
  Member,
  Message,
  MessageDetail,
  NumberView,
  Usage,
  User,
  WorkspaceDeletion,
} from "../api/types";

export const CONSOLE_BASE = "/console/v1";

/** Points the shared client at the Console. Called once, before anything renders. */
export function pointAtConsole() {
  api.configure({ base: CONSOLE_BASE, workspaces: "/view", readOnly: true });
}

/** `deleting`: in its grace period; `deleted`: only its invoices and payments are left. */
export type TenantStatus = "active" | "suspended" | "deleting" | "deleted";

export interface Tenant {
  id: string;
  name: string;
  display_name: string;
  plan: string;
  status: TenantStatus;
  status_reason: string | null;
  status_changed_at: string | null;
  created_at: string;
  messages_today: number;
  messages_month: number;
  numbers: number;
  members: number;
  last_message_at: string | null;
  /** The subscription's status; null when the tenant is not billed. */
  billing_status?: BillingStatus | null;
}

export interface ConsoleMessage extends Message {
  tenant_id: string;
  text_length: number;
}

export interface TenantPage {
  tenant: Tenant;
  usage: Usage;
  members: (Pick<Member, "user_id" | "email" | "name" | "role" | "joined_at">)[];
  numbers: NumberView[];
  keys: { id: string; name: string; prefix: string; created_at: string; created_by: string | null; last_used_at: string | null }[];
  messages: ConsoleMessage[];
  webhook: {
    url: string;
    state: string;
    consecutive_failures: number;
    paused_until: string | null;
    last_error: string | null;
    last_success_at: string | null;
  } | null;
  audit: AuditRecord[];
  /** Its deletion, while it is being deleted. */
  deletion?: WorkspaceDeletion | null;
  /** The trial, while the tenant has never paid; null otherwise. */
  trial: { ends_at: string; extendable: boolean } | null;
  billing: {
    subscription: Subscription;
    details: BillingDetails;
    invoices: Invoice[];
    payments: Payment[];
  } | null;
}

export interface ConsolePayment extends Payment {
  tenant: { id: string; name: string };
  invoice_number: string;
  provider_payment: string | null;
  provider_session: string | null;
}

export interface RevenueMonth {
  month: string;
  currency: Currency;
  payments: number;
  gross: number;
  refunds: number;
  net: number;
}

export interface PaymentQuery {
  tenant?: string;
  status?: string;
  provider?: string;
  before?: string;
}

export interface Plan {
  name: string;
  requests_per_minute: number | null;
  burst: number | null;
  messages_per_day: number | null;
  messages_per_month: number | null;
  max_queued: number | null;
  max_sessions: number | null;
  /** Days message texts are kept; null: as long as the tenant exists. */
  retention_days: number | null;
  tenants: number;
  public: boolean;
  prices: Price[];
}

export const LIMITS = [
  ["requests_per_minute", "Requests a minute"],
  ["burst", "Burst"],
  ["messages_per_day", "Messages a day"],
  ["messages_per_month", "Messages a month"],
  ["max_queued", "Messages waiting"],
  ["max_sessions", "Numbers"],
] as const;

export type LimitKey = (typeof LIMITS)[number][0];
/** A plan change: absent keeps, null removes, a number sets. */
export type PlanChange = Partial<Record<LimitKey, number | null>> & {
  public?: boolean;
  retention_days?: number | null;
  /** Prices to set (an amount) or remove (null); those not named are kept. */
  prices?: { currency: Currency; interval: Interval; amount: number | null }[];
};

/** The prices a plan form shows: each currency, monthly and yearly. */
export const PRICE_SLOTS = [
  ["BDT", "month"],
  ["BDT", "year"],
  ["USD", "month"],
  ["USD", "year"],
] as const satisfies readonly (readonly [Currency, Interval])[];

export function priceKey(currency: Currency, interval: Interval) {
  return `${currency}:${interval}`;
}

/** `1500.5` as minor units (150050); null for empty; undefined when it is no amount. */
export function parseAmount(text: string): number | null | undefined {
  const t = text.trim().replace(/[\s,_]/g, "");
  if (t === "") return null;
  if (!/^\d+(\.\d{1,2})?$/.test(t)) return undefined;
  const [whole, frac = ""] = t.split(".");
  const n = Number(whole) * 100 + Number(frac.padEnd(2, "0"));
  return Number.isSafeInteger(n) ? n : undefined;
}

/** Minor units as the form shows them: 150050 as `1500.50`. */
export function amountText(minor: number) {
  return `${Math.floor(minor / 100)}.${String(minor % 100).padStart(2, "0")}`;
}

/** The price changes of a plan form: only what differs from `before`. */
export function priceChanges(
  fields: Record<string, string>,
  before?: Plan,
): { prices: NonNullable<PlanChange["prices"]> } | { error: string } {
  const prices: NonNullable<PlanChange["prices"]> = [];
  for (const [currency, interval] of PRICE_SLOTS) {
    const amount = parseAmount(fields[priceKey(currency, interval)] ?? "");
    if (amount === undefined) {
      return { error: `${currency} ${interval === "month" ? "monthly" : "yearly"}: an amount such as 1500 or 1500.50, or empty for none.` };
    }
    const was = before?.prices.find((p) => p.currency === currency && p.interval === interval)?.amount ?? null;
    if (amount !== was) prices.push({ currency, interval, amount });
  }
  return { prices };
}

export interface NodeInfo {
  name: string;
  source: "config" | "database" | "unusable";
  in_use: "yes" | "disabled" | "no";
  provider: string;
  sessions: number;
  assigned_sessions: number;
  max_sessions: number | null;
  circuit: "closed" | "open" | "probing";
  consecutive_failures: number;
  circuit_open_until: string | null;
  circuit_trips: number;
  circuit_opened_at: string | null;
  failing_since: string | null;
  last_success_at: string | null;
  last_failure_at: string | null;
  last_error: string | null;
  polled: boolean;
}

export interface NodeAdd {
  name: string;
  provider: "openwa" | "meta-cloud";
  base_url?: string;
  api_key: string;
  webhook_secret?: string;
  account_id?: string;
  verify_token?: string;
  max_sessions?: number;
  replace?: boolean;
  check?: boolean;
}

export interface NodeAdded {
  created: boolean;
  answered: [number, string] | null;
  secret_kept: boolean;
  secret_generated: boolean;
  verify_token: string | null;
}

export interface SessionInfo {
  id: string;
  node: string;
  remote_id: string;
  tenant_id: string | null;
  pool: string;
  name: string | null;
  phone: string | null;
  status: string;
  eligible: boolean;
  score: number;
  reasons: string[];
  explanations: { code: string; text: string }[];
  webhook: string;
  provider: string;
  quality: string | null;
  self_service: boolean;
}

export interface Overview {
  at: string;
  queue: { queued: number; sending: number; due: number; oldest_due_secs: number };
  sends: {
    from: string;
    minutes: { minute: string; by_outcome: Record<string, number> }[];
    totals: Record<string, number>;
  };
  nodes: { total: number; open: NodeInfo[]; disabled: NodeInfo[] };
  numbers: { assigned: number; ready: number; not_ready: SessionInfo[]; unassigned: number };
  webhooks: { paused: number; failing: number; events_pending: number; events_delivering: number };
  tenants: { total: number; suspended: number };
  backups: {
    state: BackupState;
    problems: BackupProblem[];
    last_backup_at: string | null;
    /** A restore no operator has gone through the checklist of yet. */
    restore_to_review: string | null;
  };
}

/** `off`: not set up; `failing`: a restore would lose data or fail; `warning`: see to it. */
export type BackupState = "ok" | "warning" | "failing" | "off";

/** What a state means, in a sentence. */
export const BACKUP_STATE_TITLE: Record<BackupState, string> = {
  ok: "Backups are working",
  warning: "Backups are written, with something to see to",
  failing: "Backups need attention now",
  off: "Backups are off",
};

export interface BackupProblem {
  level: "failing" | "warning";
  text: string;
}

/** A job of the backup service: the daily backup, or a test restore. */
export interface BackupRun {
  id: number;
  kind: "backup" | "verify";
  started_at: string;
  finished_at: string;
  ok: boolean;
  cluster: string | null;
  base_name: string | null;
  dump_name: string | null;
  dump_bytes: number | null;
  detail: string | null;
}

export interface Backups {
  at: string;
  state: BackupState;
  problems: BackupProblem[];
  service: {
    started_at: string;
    bucket: string;
    keep_days: number;
    backup_at: string;
    verify_day: number;
    verify_possible: boolean;
    heartbeat: boolean;
    check_ok: boolean | null;
    check_detail: string | null;
    check_at: string | null;
  } | null;
  archiver: {
    mode: string;
    archived_count: number;
    last_archived_wal: string | null;
    last_archived_at: string | null;
    failed_count: number;
    last_failed_wal: string | null;
    last_failed_at: string | null;
  };
  database_bytes: number;
  last_backup: BackupRun | null;
  last_verify: BackupRun | null;
  window: { from: string; to: string } | null;
  runs: BackupRun[];
  restored: Restored | null;
  request: BackupRequest | null;
}

/** The newest `msgproxy after-restore`, and what is left to check after it. */
export interface Restored {
  at: string;
  by: string | null;
  messages_unknown: number;
  tenants: number;
  logins_ended: number;
  data_until: string | null;
  per_tenant: { tenant_id: string; name: string | null; messages: number }[];
  backed_up_since: boolean;
  reviewed: { at: string; by: string | null } | null;
}

/** A backup asked for in the Console ("Back up now"). */
export interface BackupRequest {
  id: number;
  requested_at: string;
  requested_by_name: string | null;
  started_at: string | null;
  finished_at: string | null;
  ok: boolean | null;
  run_id: number | null;
  detail: string | null;
}

export interface RestorePlan {
  mode: "moment" | "newest" | "dump";
  /** RFC 3339, UTC: with `moment`. */
  at?: string;
  /** A dump's name, or `latest`: with `dump`. */
  dump?: string;
  /** Keep a copy of the data directory as it is now (the default). */
  keepCopy: boolean;
}

/** The command that restores as planned, for the server (docs/operations.md, "Restoring"). */
export function restoreCommand(plan: RestorePlan): string {
  const args = ["ops/backup/restore.sh", "--key", "backup-private.asc"];
  if (plan.mode === "moment" && plan.at) args.push("--to", plan.at.replace(/\.\d+Z$/, "Z"));
  if (plan.mode === "dump") args.push("--dump", plan.dump || "latest");
  if (!plan.keepCopy) args.push("--no-copy");
  return `export WALG_PGP_KEY_PASSPHRASE='…'   # the private key's passphrase\n${args.join(" ")}`;
}

export interface TroubledEndpoint {
  tenant_id: string;
  tenant_name: string;
  url: string;
  state: "failing" | "paused";
  consecutive_failures: number;
  paused_until: string | null;
  last_success_at: string | null;
  last_failure_at: string | null;
  last_error: string | null;
  failed_events: number;
}

export interface Operator {
  id: string;
  email: string;
  name: string;
  operator_since: string | null;
  two_factor_enabled: boolean;
  disabled: boolean;
  last_seen_at: string | null;
}

export interface ConsoleMe {
  user: User;
  operator: true;
  csrf_token: string;
  app_url: string | null;
}

export interface ConsoleAuditRecord extends AuditRecord {
  tenant_id?: string | null;
  tenant_name: string | null;
}

export interface MessageQuery {
  tenant?: string;
  id?: string;
  recipient?: string;
  status?: string;
  before?: string;
}

const enc = encodeURIComponent;

export const consoleApi = {
  me: () => api.request<ConsoleMe>("GET", "/me").then((me) => {
    api.setCsrf(me.csrf_token);
    return me;
  }),
  logout: async () => {
    await api.request<void>("POST", "/logout");
    api.setCsrf(null);
  },
  overview: () => api.request<Overview>("GET", "/overview"),
  backups: () => api.request<Backups>("GET", "/backups"),
  backupNow: () => api.request<{ request: BackupRequest }>("POST", "/backups/now"),
  reviewRestore: () => api.request<{ restored: Restored }>("POST", "/backups/restore/review"),

  tenants: async () => (await api.request<{ tenants: Tenant[] }>("GET", "/tenants")).tenants,
  tenant: (id: string) => api.request<TenantPage>("GET", `/tenants/${enc(id)}`),
  setTenantPlan: (id: string, plan: string) =>
    api.request<{ tenant: Tenant }>("POST", `/tenants/${enc(id)}/plan`, { plan }),
  suspend: (id: string, reason: string) =>
    api.request<{ changed: boolean; tenant: Tenant }>(
      "POST",
      `/tenants/${enc(id)}/suspend`,
      reason.trim() ? { reason: reason.trim() } : {},
    ),
  reinstate: (id: string) =>
    api.request<{ changed: boolean; tenant: Tenant }>("POST", `/tenants/${enc(id)}/reinstate`),
  deleteTenant: (id: string, confirm: string) =>
    api.request<{ name: string; numbers_deleted: number; numbers_unassigned: number }>(
      "DELETE",
      `/tenants/${enc(id)}`,
      { confirm },
    ),
  replayFailed: (tenantId: string, since: string) =>
    api.request<{ replayed: number; more: boolean }>("POST", `/tenants/${enc(tenantId)}/events/replay`, {
      since,
    }),

  deletions: () =>
    api.request<{ deletions: ConsoleDeletion[]; grace_days: number }>("GET", "/deletions"),
  cancelDeletion: (id: string) =>
    api.request<{ status: TenantStatus }>("DELETE", `/tenants/${enc(id)}/deletion`),

  plans: async () => (await api.request<{ plans: Plan[] }>("GET", "/plans")).plans,
  setPlan: (name: string, change: PlanChange) => api.request<Plan>("PUT", `/plans/${enc(name)}`, change),
  deletePlan: (name: string) => api.request<void>("DELETE", `/plans/${enc(name)}`),

  nodes: () => api.request<{ nodes: NodeInfo[]; can_add: boolean }>("GET", "/nodes"),
  addNode: (node: NodeAdd) => api.request<NodeAdded>("POST", "/nodes", node),
  removeNode: (name: string, force: boolean) =>
    api.request<{ removed: string; assigned_sessions: number }>(
      "DELETE",
      `/nodes/${enc(name)}${force ? "?force=true" : ""}`,
    ),
  nodeAction: (name: string, action: "enable" | "disable" | "reset") =>
    api.request<{ node: NodeInfo | null }>("POST", `/nodes/${enc(name)}/${action}`),

  sessions: (filters: { unassigned?: boolean; tenant?: string; node?: string } = {}) =>
    api.request<{ sessions: SessionInfo[]; tenants: { id: string; name: string }[] }>(
      "GET",
      `/sessions${query({
        unassigned: filters.unassigned === undefined ? undefined : String(filters.unassigned),
        tenant: filters.tenant,
        node: filters.node,
      })}`,
    ),
  assign: (body: { node: string; session: string; tenant_id: string; pool?: string }) =>
    api.request<{ id: string }>("POST", "/sessions/assign", body),
  unassign: (node: string, session: string) =>
    api.request<{ id: string }>("POST", "/sessions/unassign", { node, session }),

  messages: (q: MessageQuery) =>
    api.request<{ messages: ConsoleMessage[]; next_before: string | null }>(
      "GET",
      `/messages${query({ ...q })}`,
    ),
  message: (id: string) =>
    api.request<MessageDetail & { tenant: { id: string; name: string } }>("GET", `/messages/${enc(id)}`),
  openText: (id: string) =>
    api.request<{ text: string | null; template: unknown }>("POST", `/messages/${enc(id)}/text`),

  webhooks: async () =>
    (await api.request<{ endpoints: TroubledEndpoint[] }>("GET", "/webhooks")).endpoints,

  audit: (filters: { tenant?: string; action?: string; actor_type?: string; reads?: boolean }, before?: number | null) =>
    api.request<AuditPage & { records: ConsoleAuditRecord[] }>(
      "GET",
      `/audit-logs${query({
        tenant: filters.tenant,
        action: filters.action,
        actor_type: filters.actor_type,
        reads: filters.reads ? "true" : undefined,
        before: before == null ? undefined : String(before),
      })}`,
    ),

  payments: (q: PaymentQuery) =>
    api.request<{ payments: ConsolePayment[]; next_before: string | null }>(
      "GET",
      `/billing/payments${query({ ...q })}`,
    ),
  acceptPayment: (id: string) =>
    api.request<{ payment: Payment }>("POST", `/billing/payments/${enc(id)}/accept`, {}),
  refund: (id: string, amount: number, reason: string) =>
    api.request<{ payment: Payment }>("POST", `/billing/payments/${enc(id)}/refunds`, {
      amount,
      ...(reason.trim() ? { reason: reason.trim() } : {}),
    }),
  revenue: (months = 12) =>
    api.request<{ from: string; months: RevenueMonth[] }>("GET", `/billing/revenue${query({ months: String(months) })}`),
  invoices: async (q: { tenant?: string; status?: string }) =>
    (
      await api.request<{ invoices: (Invoice & { tenant: { id: string; name: string | null } })[] }>(
        "GET",
        `/billing/invoices${query({ ...q })}`,
      )
    ).invoices,
  bankPayment: (invoiceId: string, reference: string) =>
    api.request<{ payment: Payment }>("POST", `/billing/invoices/${enc(invoiceId)}/bank-payment`, {
      reference: reference.trim(),
    }),
  invoicePrintUrl: (invoiceId: string) => `${CONSOLE_BASE}/billing/invoices/${enc(invoiceId)}/print`,
  extendTrial: (tenantId: string, days: number) =>
    api.request<{ subscription: Subscription }>("POST", `/tenants/${enc(tenantId)}/trial`, { days }),

  operators: async () => (await api.request<{ operators: Operator[] }>("GET", "/operators")).operators,
};

/** The limit as people read it. */
export function limitText(n: number | null) {
  return n === null ? "no limit" : n.toLocaleString();
}

/** The figures a plan form holds as text: empty is no limit. Returns the change or an error. */
export function planChange(
  fields: Partial<Record<LimitKey, string>>,
  before?: Plan,
): { change: PlanChange } | { error: string } {
  const change: PlanChange = {};
  for (const [key, label] of LIMITS) {
    const raw = (fields[key] ?? "").trim();
    const value = raw === "" ? null : Number(raw.replace(/[\s,_]/g, ""));
    if (value !== null && (!Number.isInteger(value) || value < 0)) {
      return { error: `${label}: a whole number, 0 or more, or empty for no limit.` };
    }
    if (!before || before[key] !== value) change[key] = value;
  }
  if (change.burst != null && (change.requests_per_minute ?? before?.requests_per_minute ?? null) === null) {
    return { error: "Burst needs a limit of requests a minute." };
  }
  return { change };
}

/** The longest retention a plan can have, as msgproxy checks it. */
export const MAX_RETENTION_DAYS = 3650;

/** A plan form's retention (empty: forever) as a change: only when it differs from `before`. */
export function retentionChange(
  text: string,
  before?: Plan,
): { retention_days?: number | null } | { error: string } {
  const raw = text.trim().replace(/[\s,_]/g, "");
  const value = raw === "" ? null : Number(raw);
  if (value !== null && (!Number.isInteger(value) || value < 1 || value > MAX_RETENTION_DAYS)) {
    return { error: `Texts kept: 1 to ${MAX_RETENTION_DAYS} days, or empty to keep them.` };
  }
  if (before && before.retention_days === value) return {};
  return { retention_days: value };
}

export function retentionText(days: number | null) {
  return days === null ? "forever" : days === 1 ? "1 day" : `${days.toLocaleString()} days`;
}

/** A pending deletion as the Console lists it. */
export interface ConsoleDeletion extends WorkspaceDeletion {
  name: string;
  display_name: string;
}

/** Seconds as `4 s`, `3 min`, `2 h`. */
export function duration(secs: number) {
  if (secs < 60) return `${Math.round(secs)} s`;
  if (secs < 3600) return `${Math.round(secs / 60)} min`;
  return `${Math.round(secs / 3600)} h`;
}
