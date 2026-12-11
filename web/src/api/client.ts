// The client of /app/v1. Every request is same-origin (the login cookie is sent by the
// browser); every change carries X-CSRF-Token, the csrf_token of the login or of GET /me.

import type {
  Invitation,
  LoginResult,
  Me,
  Member,
  Role,
  TwoFactorSetup,
  User,
  Workspace,
} from "./types";

export const BASE = "/app/v1";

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

type Method = "GET" | "POST" | "PATCH" | "DELETE";

export interface ClientOptions {
  fetch?: typeof fetch;
}

export class Client {
  private csrf: string | null = null;
  private readonly fetchFn: typeof fetch;
  /** Called when a request needs a fresh CSRF token (it fetches GET /me). */
  private refreshing: Promise<void> | null = null;

  constructor(options: ClientOptions = {}) {
    this.fetchFn = options.fetch ?? ((...args) => fetch(...args));
  }

  setCsrf(token: string | null) {
    this.csrf = token;
  }

  get csrfToken(): string | null {
    return this.csrf;
  }

  async request<T>(method: Method, path: string, body?: unknown, retried = false): Promise<T> {
    const headers: Record<string, string> = { Accept: "application/json" };
    if (body !== undefined) headers["Content-Type"] = "application/json";
    if (method !== "GET" && this.csrf) headers["X-CSRF-Token"] = this.csrf;
    let response: Response;
    try {
      response = await this.fetchFn(BASE + path, {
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
      return this.request<T>(method, path, body, true);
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
    return { kind: "logged_in", user: answer.user, csrf_token: answer.csrf_token };
  }

  async loginTwoFactor(challenge: string, code: string): Promise<LoginResult> {
    const answer = await this.request<{ user: User; csrf_token: string }>(
      "POST",
      "/login/two-factor",
      { challenge, code: code.trim() },
    );
    this.csrf = answer.csrf_token;
    return { kind: "logged_in", user: answer.user, csrf_token: answer.csrf_token };
  }

  async logout() {
    await this.request<void>("POST", "/logout");
    this.csrf = null;
  }

  async logoutEverywhere() {
    await this.request<void>("POST", "/logout/everywhere");
    this.csrf = null;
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
    return this.request<Workspace>("GET", `/workspaces/${enc(id)}`);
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
    return (await this.request<{ members: Member[] }>("GET", `/workspaces/${enc(id)}/members`))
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
