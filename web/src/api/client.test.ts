import { afterEach, describe, expect, it, vi } from "vitest";
import { ApiError, Client } from "./client";
import { apiError, fakeApi, json, meBody } from "../test/http";

afterEach(() => vi.unstubAllGlobals());

describe("Client", () => {
  it("sends the CSRF token of /me with changes, and never with reads", async () => {
    const { calls } = fakeApi({
      "GET /me": { body: meBody() },
      "PATCH /me": { status: 204 },
    });
    const client = new Client();
    await client.me();
    await client.updateMe("Ana B.");
    expect(calls[0]!.headers["x-csrf-token"]).toBeUndefined();
    expect(calls[1]!.headers["x-csrf-token"]).toBe("csrf-1");
    expect(calls[1]!.body).toEqual({ name: "Ana B." });
  });

  it("takes the CSRF token from the login answer", async () => {
    const { calls } = fakeApi({
      "POST /login": { body: { user: meBody().user, csrf_token: "csrf-login" } },
      "POST /logout": { status: 204 },
    });
    const client = new Client();
    const result = await client.login("ana@example.com", "pw");
    expect(result.kind).toBe("logged_in");
    await client.logout();
    expect(calls[1]!.headers["x-csrf-token"]).toBe("csrf-login");
    expect(client.csrfToken).toBeNull();
  });

  it("turns a two-factor answer into a challenge, and the code step into a login", async () => {
    const { calls } = fakeApi({
      "POST /login": { body: { two_factor_required: true, challenge: "mpc_1", expires_in: 300 } },
      "POST /login/two-factor": { body: { user: meBody().user, csrf_token: "csrf-2fa" } },
    });
    const client = new Client();
    const first = await client.login("ana@example.com", "pw");
    expect(first).toEqual({ kind: "two_factor", challenge: "mpc_1", expires_in: 300 });
    expect(client.csrfToken).toBeNull();
    await client.loginTwoFactor("mpc_1", " 123456 ");
    expect(calls[1]!.body).toEqual({ challenge: "mpc_1", code: "123456" });
    expect(client.csrfToken).toBe("csrf-2fa");
  });

  it("reads the error's code, message and Retry-After", async () => {
    fakeApi({
      "POST /login": apiError(429, "too_many_attempts", "too many attempts: try again in 42 s", {
        "Retry-After": "42",
      }),
    });
    const error = await new Client().login("a@b.c", "x").catch((e: unknown) => e);
    expect(error).toBeInstanceOf(ApiError);
    expect(error).toMatchObject({ status: 429, code: "too_many_attempts", retryAfter: 42 });
  });

  it("reports a proxy's error page as unavailable, and no answer at all as network", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => new Response("<html>Bad gateway</html>", { status: 502 })));
    await expect(new Client().me()).rejects.toMatchObject({ code: "unavailable", status: 502 });
    vi.stubGlobal("fetch", vi.fn(async () => Promise.reject(new TypeError("Failed to fetch"))));
    await expect(new Client().me()).rejects.toMatchObject({ code: "network", status: 0 });
  });

  it("retries a change once with a fresh token when the CSRF token is stale", async () => {
    let csrf = "old";
    const { calls } = fakeApi({
      "GET /me": () => ({ body: meBody({ csrf_token: csrf }) }),
      "POST /logout/everywhere": (req) =>
        req.headers["x-csrf-token"] === "new" ? { status: 204 } : apiError(403, "csrf"),
    });
    const client = new Client();
    await client.me();
    csrf = "new";
    await client.logoutEverywhere();
    expect(calls.map((c) => `${c.method} ${c.path}`)).toEqual([
      "GET /me",
      "POST /logout/everywhere",
      "GET /me",
      "POST /logout/everywhere",
    ]);
  });

  it("does not retry other refusals", async () => {
    const { calls } = fakeApi({ "DELETE /workspaces/w/members/u": apiError(403, "owner") });
    await expect(new Client().removeMember("w", "u")).rejects.toMatchObject({ code: "owner" });
    expect(calls).toHaveLength(1);
  });

  it("escapes path segments", async () => {
    const { calls } = fakeApi({});
    await new Client().workspace("a/b?c").catch(() => undefined);
    expect(calls[0]!.path).toBe("/workspaces/a%2Fb%3Fc");
  });

  it("returns nothing for 204 and the body otherwise", async () => {
    vi.stubGlobal("fetch", vi.fn(async () => json(200, { workspaces: [] })));
    expect(await new Client().workspaces()).toEqual([]);
  });
});
