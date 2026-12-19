// The client of /app/v1. Every request is same-origin (the login cookie is sent by the
// browser); every change carries X-CSRF-Token, the csrf_token of the login or of GET /me.

import type {
  ApiKey,
  BillingDetails,
  DataExport,
  DataPage,
  DeletionStarted,
  BillingPage,
  Checkout,
  Currency,
  Interval,
  Invoice,
  Payment,
  PlanChangeResult,
  Legal,
  Pricing,
  Subscription,
  AuditPage,
  DeliveryPage,
  Endpoint,
  InboundPage,
  Message,
  MessageDetail,
  MessageFilters,
  MessagePage,
  NumberView,
  Numbers,
  Overview,
  SendTest,
  Usage,
  WebhookInfo,
  WebhookTest,
  WorkspaceEvent,
  Invitation,
  LoginResult,
  Me,
  Member,
  Role,
  TwoFactorSetup,
  User,
  Workspace,
} from "./types";
import { forgetAllKeys } from "../lib/heldKey";

export const BASE = "/app/v1";

/** Where the client sends requests, and how a workspace's pages are addressed. The App uses the
 * defaults; the Console's "view as tenant" sends the same pages to `/console/v1/view/{id}`. */
export interface Endpoints {
  base: string;
  /** The path of a workspace, before its id: `/workspaces` in the App, `/view` in the Console. */
  workspaces: string;
  /** Pages hide what changes something (and the CSV export) when true. */
  readOnly: boolean;
}

/** An error answer of the API (`{"error": {"code", "message"}}`), or a failure to reach it. */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  /** Seconds, from Retry-After, for the answers that pass (429). */
  readonly retryAfter: number | null;

  constructor(status: number, code: string, message: string, retryAfter: number | null = null) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.retryAfter = retryAfter;
  }
}

export function isApiError(e: unknown, code?: string): e is ApiError {
  return e instanceof ApiError && (code === undefined || e.code === code);
}

type Method = "GET" | "POST" | "PUT" | "PATCH" | "DELETE";

export interface ClientOptions {
  fetch?: typeof fetch;
}

export class Client {
  private csrf: string | null = null;
  private readonly fetchFn: typeof fetch;
  /** Called when a request needs a fresh CSRF token (it fetches GET /me). */
  private refreshing: Promise<void> | null = null;
  private endpoints: Endpoints = { base: BASE, workspaces: "/workspaces", readOnly: false };

  constructor(options: ClientOptions = {}) {
    this.fetchFn = options.fetch ?? ((...args) => fetch(...args));
  }

  /** Points the client elsewhere (the Console does, once, at start). */
  configure(endpoints: Partial<Endpoints>) {
    this.endpoints = { ...this.endpoints, ...endpoints };
  }

  get base(): string {
    return this.endpoints.base;
  }

  /** Whether the pages are a read-only view (the Console's "view as tenant"). */
  get readOnly(): boolean {
    return this.endpoints.readOnly;
  }

  /** The path of a workspace (`/workspaces/{id}`), relative to the base. */
  ws(id: string) {
    return `${this.endpoints.workspaces}/${enc(id)}`;
  }

  setCsrf(token: string | null) {
    this.csrf = token;
  }

  get csrfToken(): string | null {
    return this.csrf;
  }

  async request<T>(
    method: Method,
    path: string,
    body?: unknown,
    extra: { headers?: Record<string, string>; retried?: boolean } = {},
  ): Promise<T> {
    const retried = extra.retried ?? false;
    const headers: Record<string, string> = { Accept: "application/json", ...extra.headers };
    if (body !== undefined) headers["Content-Type"] = "application/json";
    if (method !== "GET" && this.csrf) headers["X-CSRF-Token"] = this.csrf;
    let response: Response;
    try {
      response = await this.fetchFn(this.endpoints.base + path, {
        method,
        headers,
        body: body === undefined ? undefined : JSON.stringify(body),
        credentials: "same-origin",
      });
    } catch {
      throw new ApiError(0, "network", "msgproxy could not be reached");
    }
    if (response.status === 403 && method !== "GET" && !retried) {
      // A stale CSRF token (the login changed in another tab): take the current one, once.
      const error = await readError(response);
      if (error.code !== "csrf") throw error;
      await this.refreshCsrf();
      return this.request<T>(method, path, body, { ...extra, retried: true });
    }
    if (!response.ok) throw await readError(response);
    if (response.status === 204) return undefined as T;
    const text = await response.text();
    return (text ? JSON.parse(text) : undefined) as T;
  }

  private async refreshCsrf() {
    this.refreshing ??= this.me()
      .then(() => undefined)
      .finally(() => {
        this.refreshing = null;
      });
    await this.refreshing;
  }

  // ---- the person ----------------------------------------------------------------------------

  async me(): Promise<Me> {
    const me = await this.request<Me>("GET", "/me");
    this.csrf = me.csrf_token;
    return me;
  }

  updateMe(name: string) {
    return this.request<void>("PATCH", "/me", { name });
  }

  signup(email: string, password: string, name?: string) {
    return this.request<{ status: string }>("POST", "/signup", {
      email,
      password,
      ...(name ? { name } : {}),
    });
  }

  verifyEmail(token: string) {
    return this.request<{ email: string; email_verified: boolean }>("POST", "/email/verify", {
      token,
    });
  }

  resendVerification() {
    return this.request<void>("POST", "/email/resend");
  }

  async login(email: string, password: string): Promise<LoginResult> {
    const answer = await this.request<
      | { user: User; csrf_token: string }
      | { two_factor_required: true; challenge: string; expires_in: number }
    >("POST", "/login", { email, password });
    if ("two_factor_required" in answer) {
      return { kind: "two_factor", challenge: answer.challenge, expires_in: answer.expires_in };
    }
    this.csrf = answer.csrf_token;
    forgetAllKeys();
    return { kind: "logged_in", user: answer.user, csrf_token: answer.csrf_token };
  }

  async loginTwoFactor(challenge: string, code: string): Promise<LoginResult> {
    const answer = await this.request<{ user: User; csrf_token: string }>(
      "POST",
      "/login/two-factor",
      { challenge, code: code.trim() },
    );
    this.csrf = answer.csrf_token;
    forgetAllKeys();
    return { kind: "logged_in", user: answer.user, csrf_token: answer.csrf_token };
  }

  async logout() {
    await this.request<void>("POST", "/logout");
    this.csrf = null;
    forgetAllKeys();
  }

  async logoutEverywhere() {
    await this.request<void>("POST", "/logout/everywhere");
    this.csrf = null;
    forgetAllKeys();
  }

  forgotPassword(email: string) {
    return this.request<void>("POST", "/password/forgot", { email });
  }

  resetPassword(token: string, password: string) {
    return this.request<void>("POST", "/password/reset", { token, password });
  }

  changePassword(current_password: string, new_password: string) {
    return this.request<void>("POST", "/password/change", { current_password, new_password });
  }

  /** Deletes the person's account at once; they must own no workspace. */
  async deleteAccount(confirm: string, password: string, code?: string) {
    await this.request<void>("POST", "/me/delete", {
      confirm,
      password,
      ...(code ? { code: code.trim() } : {}),
    });
    this.csrf = null;
  }

  // ---- two-factor login ----------------------------------------------------------------------

  twoFactorSetup(password: string) {
    return this.request<TwoFactorSetup>("POST", "/two-factor/setup", { password });
  }

  twoFactorEnable(code: string) {
    return this.request<{ recovery_codes: string[] }>("POST", "/two-factor/enable", {
      code: code.trim(),
    });
  }

  renewRecoveryCodes(password: string, code: string) {
    return this.request<{ recovery_codes: string[] }>("POST", "/two-factor/recovery-codes", {
      password,
      code: code.trim(),
    });
  }

  twoFactorDisable(password: string, code: string) {
    return this.request<void>("POST", "/two-factor/disable", { password, code: code.trim() });
  }

  // ---- workspaces ----------------------------------------------------------------------------

  async workspaces(): Promise<Workspace[]> {
    return (await this.request<{ workspaces: Workspace[] }>("GET", "/workspaces")).workspaces;
  }

  workspace(id: string) {
    return this.request<Workspace>("GET", this.ws(id));
  }

  createWorkspace(name: string, display_name?: string) {
    return this.request<Workspace>("POST", "/workspaces", {
      name,
      ...(display_name ? { display_name } : {}),
    });
  }

  updateWorkspace(id: string, display_name: string) {
    return this.request<Workspace>("PATCH", `/workspaces/${enc(id)}`, { display_name });
  }

  async members(id: string): Promise<Member[]> {
    return (await this.request<{ members: Member[] }>("GET", `${this.ws(id)}/members`))
      .members;
  }

  setRole(id: string, userId: string, role: Exclude<Role, "owner">) {
    return this.request<void>("PATCH", `/workspaces/${enc(id)}/members/${enc(userId)}`, { role });
  }

  /** Removes a member, or leaves when `userId` is the caller's own. */
  removeMember(id: string, userId: string) {
    return this.request<void>("DELETE", `/workspaces/${enc(id)}/members/${enc(userId)}`);
  }

  transferOwnership(id: string, userId: string) {
    return this.request<void>("POST", `/workspaces/${enc(id)}/owner`, { user_id: userId });
  }

  async invitations(id: string): Promise<Invitation[]> {
    return (
      await this.request<{ invitations: Invitation[] }>("GET", `/workspaces/${enc(id)}/invitations`)
    ).invitations;
  }

  invite(id: string, email: string, role: Exclude<Role, "owner">) {
    return this.request<Invitation>("POST", `/workspaces/${enc(id)}/invitations`, { email, role });
  }

  revokeInvitation(id: string, invitationId: string) {
    return this.request<void>("DELETE", `/workspaces/${enc(id)}/invitations/${enc(invitationId)}`);
  }

  acceptInvitation(token: string) {
    return this.request<Workspace>("POST", "/invitations/accept", { token });
  }

  // ---- a workspace's data: retention, exports, deletion ---------------------------------------

  dataPage(id: string) {
    return this.request<DataPage>("GET", `/workspaces/${enc(id)}/data`);
  }

  requestExport(id: string) {
    return this.request<DataExport>("POST", `/workspaces/${enc(id)}/exports`);
  }

  /** The address of a ready export's file (a download, not a fetch). */
  exportDownloadUrl(id: string, exportId: string) {
    return `${this.endpoints.base}/workspaces/${enc(id)}/exports/${enc(exportId)}/download`;
  }

  deleteWorkspace(id: string, confirm: string) {
    return this.request<DeletionStarted>("POST", `/workspaces/${enc(id)}/deletion`, { confirm });
  }

  cancelDeletion(id: string) {
    return this.request<{ status: string }>("DELETE", `/workspaces/${enc(id)}/deletion`);
  }

  // ---- a workspace's pages -------------------------------------------------------------------

  overview(id: string) {
    return this.request<Overview>("GET", `${this.ws(id)}/overview`);
  }

  usage(id: string) {
    return this.request<Usage>("GET", `${this.ws(id)}/usage`);
  }

  numbers(id: string) {
    return this.request<Numbers>("GET", `${this.ws(id)}/sessions`);
  }

  number(id: string, sessionId: string) {
    return this.request<NumberView>("GET", `${this.ws(id)}/sessions/${enc(sessionId)}`);
  }

  addNumber(id: string, pool?: string) {
    return this.request<NumberView>("POST", `${this.ws(id)}/sessions`, pool ? { pool } : {});
  }

  startNumber(id: string, sessionId: string) {
    return this.request<NumberView>("POST", `${this.ws(id)}/sessions/${enc(sessionId)}/start`);
  }

  qrCode(id: string, sessionId: string) {
    return this.request<{ qr_code: string; status: string }>(
      "GET",
      `${this.ws(id)}/sessions/${enc(sessionId)}/qr`,
    );
  }

  pairingCode(id: string, sessionId: string, phone: string) {
    return this.request<{ pairing_code: string; status: string }>(
      "POST",
      `${this.ws(id)}/sessions/${enc(sessionId)}/pairing-code`,
      { phone },
    );
  }

  deleteNumber(id: string, sessionId: string) {
    return this.request<void>("DELETE", `${this.ws(id)}/sessions/${enc(sessionId)}`);
  }

  messages(id: string, filters: MessageFilters, before?: string | null, limit = 50) {
    return this.request<MessagePage>(
      "GET",
      `${this.ws(id)}/messages${query({ ...filters, before: before ?? undefined, limit: String(limit) })}`,
    );
  }

  /** The address of the CSV export of the filtered log (a download, not a fetch). */
  exportUrl(id: string, filters: MessageFilters) {
    return `${this.endpoints.base}${this.ws(id)}/messages/export${query({ ...filters })}`;
  }

  message(id: string, messageId: string) {
    return this.request<MessageDetail>("GET", `${this.ws(id)}/messages/${enc(messageId)}`);
  }

  sendTest(id: string, message: SendTest, idempotencyKey?: string) {
    return this.request<Message>("POST", `${this.ws(id)}/messages`, message, {
      headers: idempotencyKey ? { "Idempotency-Key": idempotencyKey } : undefined,
    });
  }

  inbound(id: string, before?: string | null) {
    return this.request<InboundPage>("GET", `${this.ws(id)}/inbound${query({ before: before ?? undefined })}`);
  }

  async apiKeys(id: string): Promise<ApiKey[]> {
    return (await this.request<{ keys: ApiKey[] }>("GET", `${this.ws(id)}/keys`)).keys;
  }

  createApiKey(id: string, name: string) {
    return this.request<ApiKey>("POST", `${this.ws(id)}/keys`, { name });
  }

  revokeApiKey(id: string, keyId: string) {
    return this.request<void>("DELETE", `${this.ws(id)}/keys/${enc(keyId)}`);
  }

  webhook(id: string) {
    return this.request<WebhookInfo>("GET", `${this.ws(id)}/webhook`);
  }

  setWebhook(id: string, endpoint: { url: string; events: string[]; enabled: boolean }) {
    return this.request<Endpoint>("PUT", `${this.ws(id)}/webhook`, endpoint);
  }

  deleteWebhook(id: string) {
    return this.request<void>("DELETE", `${this.ws(id)}/webhook`);
  }

  rotateWebhookSecret(id: string) {
    return this.request<Endpoint>("POST", `${this.ws(id)}/webhook/secret`);
  }

  testWebhook(id: string) {
    return this.request<WebhookTest>("POST", `${this.ws(id)}/webhook/test`);
  }

  deliveries(id: string, success?: boolean, before?: number | null) {
    return this.request<DeliveryPage>(
      "GET",
      `${this.ws(id)}/webhook/deliveries${query({
        success: success === undefined ? undefined : String(success),
        before: before == null ? undefined : String(before),
      })}`,
    );
  }

  event(id: string, eventId: string) {
    return this.request<WorkspaceEvent>("GET", `${this.ws(id)}/events/${enc(eventId)}`);
  }

  replayEvent(id: string, eventId: string) {
    return this.request<WorkspaceEvent>("POST", `${this.ws(id)}/events/${enc(eventId)}/replay`);
  }

  replayFailed(id: string, since: string) {
    return this.request<{ replayed: number; more: boolean; next_after: string | null }>(
      "POST",
      `${this.ws(id)}/events/replay`,
      { since },
    );
  }

  auditLog(id: string, filters: { action?: string; actor_type?: string }, before?: number | null) {
    return this.request<AuditPage>(
      "GET",
      `${this.ws(id)}/audit-logs${query({ ...filters, before: before == null ? undefined : String(before) })}`,
    );
  }

  // ---- billing (the owner's) ------------------------------------------------------------------

  pricing() {
    return this.request<Pricing>("GET", "/pricing");
  }

  legal() {
    return this.request<Legal>("GET", "/legal");
  }

  billing(id: string) {
    return this.request<BillingPage>("GET", `${this.ws(id)}/billing`);
  }

  setBillingDetails(id: string, details: Partial<BillingDetails> & { currency?: Currency }) {
    return this.request<{ details: BillingDetails; currency: Currency }>(
      "PUT",
      `${this.ws(id)}/billing/details`,
      details,
    );
  }

  changePlan(id: string, plan: string, interval?: Interval) {
    return this.request<PlanChangeResult>("POST", `${this.ws(id)}/billing/plan`, {
      plan,
      ...(interval ? { interval } : {}),
    });
  }

  setCancel(id: string, cancel: boolean) {
    return this.request<{ subscription: Subscription }>("POST", `${this.ws(id)}/billing/cancel`, { cancel });
  }

  checkout(id: string, provider: string, invoiceId?: string) {
    return this.request<Checkout>("POST", `${this.ws(id)}/billing/checkout`, {
      provider,
      ...(invoiceId ? { invoice_id: invoiceId } : {}),
    });
  }

  /** The next period's invoice (issued now, or the open one), to pay by bank transfer. */
  issueInvoice(id: string) {
    return this.request<{ invoice: Invoice }>("POST", `${this.ws(id)}/billing/invoice`, {});
  }

  payment(id: string, paymentId: string) {
    return this.request<Payment>("GET", `${this.ws(id)}/billing/payments/${enc(paymentId)}`);
  }

  async invoices(id: string): Promise<Invoice[]> {
    return (await this.request<{ invoices: Invoice[] }>("GET", `${this.ws(id)}/billing/invoices`)).invoices;
  }

  /** The printable invoice (a page the browser opens, not a fetch). */
  invoicePrintUrl(id: string, invoiceId: string) {
    return `${this.endpoints.base}${this.ws(id)}/billing/invoices/${enc(invoiceId)}/print`;
  }
}

/** `?a=1&b=2` of the parameters that are set; empty when none is. */
export function query(params: Record<string, string | undefined>): string {
  const q = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) {
    if (v !== undefined && v !== "") q.set(k, v);
  }
  const s = q.toString();
  return s ? `?${s}` : "";
}

function enc(segment: string) {
  return encodeURIComponent(segment);
}

async function readError(response: Response): Promise<ApiError> {
  const retry = response.headers.get("Retry-After");
  const retryAfter = retry && /^\d+$/.test(retry) ? Number(retry) : null;
  let code = `http_${response.status}`;
  let message = response.statusText || "request failed";
  try {
    const body = (await response.json()) as { error?: { code?: string; message?: string } };
    if (body.error?.code) code = body.error.code;
    if (body.error?.message) message = body.error.message;
  } catch {
    // Not JSON: a proxy's error page, for example. The status says enough.
    if (response.status === 502 || response.status === 503 || response.status === 504) {
      code = "unavailable";
    }
  }
  return new ApiError(response.status, code, message, retryAfter);
}

export const api = new Client();
