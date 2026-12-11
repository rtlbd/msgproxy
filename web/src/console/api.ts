// The client of /console/v1 (docs/console-api.md). It is the App's client pointed at the
// Console: the same CSRF handling and errors, and "view as tenant" reuses the App's pages with
// the workspace path `/view/{id}`, read-only.

import { api, query } from "../api/client";
import type {
  AuditPage,
  AuditRecord,
  Member,
  Message,
  MessageDetail,
  NumberView,
  Usage,
  User,
} from "../api/types";

export const CONSOLE_BASE = "/console/v1";

/** Points the shared client at the Console. Called once, before anything renders. */
export function pointAtConsole() {
  api.configure({ base: CONSOLE_BASE, workspaces: "/view", readOnly: true });
}

export type TenantStatus = "active" | "suspended";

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
  trial: null;
}

export interface Plan {
  name: string;
  requests_per_minute: number | null;
  burst: number | null;
  messages_per_day: number | null;
  messages_per_month: number | null;
  max_queued: number | null;
  max_sessions: number | null;
  tenants: number;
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
export type PlanChange = Partial<Record<LimitKey, number | null>>;

export interface NodeInfo {
  name: string;
  source: "config" | "database" | "unusable";
  in_use: "yes" | "disabled" | "no";
  provider: string;
  sessions: number;
  assigned_sessions: number;
  max_sessions: number | null;
  circuit: "closed" | "open" | "half_open";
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

/** Seconds as `4 s`, `3 min`, `2 h`. */
export function duration(secs: number) {
  if (secs < 60) return `${Math.round(secs)} s`;
  if (secs < 3600) return `${Math.round(secs / 60)} min`;
  return `${Math.round(secs / 3600)} h`;
}
