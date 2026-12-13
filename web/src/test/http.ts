// A fake /app/v1 for tests: routes by method and path, records every request.

import { vi } from "vitest";

export interface Recorded {
  method: string;
  path: string;
  headers: Record<string, string>;
  body: unknown;
}

interface Answer {
  status?: number;
  body?: unknown;
  headers?: Record<string, string>;
}
type Handler = (req: Recorded) => Answer;

export function fakeApi(routes: Record<string, Handler | Answer>) {
  const calls: Recorded[] = [];
  const fetchMock = vi.fn(async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = typeof input === "string" ? input : input.toString();
    const path = url.replace(/^\/(app|console)\/v1/, "");
    const method = (init?.method ?? "GET").toUpperCase();
    const headers = Object.fromEntries(
      Object.entries((init?.headers ?? {}) as Record<string, string>).map(([k, v]) => [k.toLowerCase(), v]),
    );
    const req: Recorded = {
      method,
      path,
      headers,
      body: typeof init?.body === "string" ? JSON.parse(init.body) : undefined,
    };
    calls.push(req);
    const route = routes[`${method} ${path}`];
    if (!route) {
      return json(404, { error: { code: "not_found", message: `no fake for ${method} ${path}` } });
    }
    const answer = typeof route === "function" ? route(req) : route;
    return json(answer.status ?? 200, answer.body, answer.headers);
  });
  vi.stubGlobal("fetch", fetchMock);
  return { calls, fetchMock };
}

export function json(status: number, body?: unknown, headers: Record<string, string> = {}) {
  return new Response(status === 204 || body === undefined ? null : JSON.stringify(body), {
    status,
    headers: { "Content-Type": "application/json", ...headers },
  });
}

export function apiError(status: number, code: string, message = code, headers?: Record<string, string>) {
  return { status, body: { error: { code, message } }, headers };
}

export const ana = {
  id: "u-ana",
  email: "ana@example.com",
  name: "Ana",
  email_verified: true,
  two_factor_enabled: false,
};

export const acme = {
  id: "w-acme",
  name: "acme",
  display_name: "Acme Ltd",
  plan: "default",
  role: "owner" as const,
  created_at: "2026-12-10T09:30:00Z",
};

export function meBody(overrides: Record<string, unknown> = {}) {
  return { user: ana, csrf_token: "csrf-1", recovery_codes_left: null, workspaces: [acme], ...overrides };
}
