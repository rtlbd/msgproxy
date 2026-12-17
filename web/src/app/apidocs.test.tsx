// The API docs: their examples, that they cover the API, and how a key gets into them (and
// where it never goes).

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { forgetAllKeys } from "../lib/heldKey";
import { acme, fakeApi, meBody } from "../test/http";
import { renderApp } from "../test/render";
import { SECTIONS, type DocsContext } from "./apidocs/endpoints";
import { LANGS, example, phpValue, verifyExample, type Request } from "./apidocs/examples";

const W = "/workspaces/w-acme";
const KEY = `mpk_4f6c1a2b${"0123456789abcdef".repeat(3)}abcd5678`;
const API = "https://api.example.com";

beforeEach(() => {
  localStorage.clear();
  sessionStorage.clear();
  forgetAllKeys();
});
afterEach(() => vi.unstubAllGlobals());

function as(role: "owner" | "admin" | "developer" | "viewer", limit = 0) {
  const ws = { ...acme, role };
  return {
    "GET /me": { body: meBody({ workspaces: [ws], api_url: API }) },
    [`GET ${W}`]: { body: ws },
    [`GET ${W}/sessions`]: {
      body: { sessions: [{ id: "s-1", pool: "default" }], pools: ["default", "official"], limit: { used: 1, limit }, can_manage: limit > 0 },
    },
    [`GET ${W}/webhook`]: {
      body: { endpoint: { url: "https://shop.example.com/hooks" }, state: "healthy", event_types: [] },
    },
  };
}

describe("examples", () => {
  const send: Request = {
    method: "POST",
    path: "/v1/messages",
    headers: [["Idempotency-Key", "order-1"]],
    body: { to: "+8801712345678", text: "It's ready: আপনার অর্ডার" },
  };

  it("carries the key when there is one, and reads the environment when not", () => {
    for (const { id } of LANGS) {
      const withKey = example(id, `${API}/`, send, KEY);
      expect(withKey).toContain(`${API}/v1/messages`);
      expect(withKey).toContain(KEY);
      expect(withKey).not.toContain("MSGPROXY_KEY");
      expect(withKey).toContain("order-1");
      const without = example(id, API, send, null);
      expect(without).toContain("MSGPROXY_KEY");
      expect(without).not.toContain("mpk_");
    }
  });

  it("quotes for each language", () => {
    // curl: the body in single quotes, a quote inside it closed and reopened.
    expect(example("curl", API, send, KEY)).toContain(`"text": "It'\\''s ready: আপনার অর্ডার"`);
    expect(example("curl", API, { method: "GET", path: "/v1/usage" }, null)).toBe(
      `curl -sS "${API}/v1/usage" \\\n  -H "Authorization: Bearer $MSGPROXY_KEY"`,
    );
    // Go imports only what it uses: no os without the environment, no strings without a body.
    const goGet = example("go", API, { method: "GET", path: "/v1/usage" }, KEY);
    expect(goGet).not.toMatch(/"os"|"strings"/);
    expect(example("go", API, send, null)).toMatch(/"os"[\s\S]*"strings"/);
    // Rust: json! only with a body.
    expect(example("rust", API, { method: "DELETE", path: "/v1/webhook" }, KEY)).not.toContain("serde_json");
    expect(example("rust", API, send, KEY)).toContain(".json(&json!(");
    // PHP: single-quoted strings with ' and \ escaped.
    expect(phpValue({ a: "it's \\ ok", b: [1, true, null], c: {} })).toBe(
      "[\n    'a' => 'it\\'s \\\\ ok',\n    'b' => [\n        1,\n        true,\n        null,\n    ],\n    'c' => new \\stdClass(),\n]",
    );
    expect(phpValue([])).toBe("[]");
  });

  it("has signature checks in every language", () => {
    for (const { id } of LANGS) expect(verifyExample(id)).toMatch(/sha256|hmac/i);
  });
});

describe("coverage", () => {
  it("documents every route docs/api.md documents for clients", () => {
    const doc = readFileSync(resolve(__dirname, "../../../docs/api.md"), "utf8");
    const documented = [...doc.matchAll(/^#{2,3} `(GET|POST|PUT|DELETE) (\/v1\/[^`]+)`/gm)]
      .map((m) => `${m[1]} ${m[2]}`)
      .filter((r) => !r.includes("/v1/hooks/"));
    expect(documented.length).toBeGreaterThan(15);
    const here = new Set(SECTIONS.flatMap((s) => s.endpoints.map((e) => `${e.method} ${e.path}`)));
    expect(documented.filter((r) => !here.has(r))).toEqual([]);
  });

  it("asks for the path it names", () => {
    const c: DocsContext = { sessionId: "s-1", pool: null, webhookUrl: null };
    for (const e of SECTIONS.flatMap((s) => s.endpoints)) {
      const req = e.request(c);
      expect(req.method).toBe(e.method);
      const pattern = new RegExp(`^${e.path.replace(/\{id\}/g, "[^/?]+")}(\\?.*)?$`);
      expect(req.path, e.id).toMatch(pattern);
    }
  });
});

describe("the API docs page", () => {
  it("is in every member's rail", async () => {
    fakeApi(as("viewer"));
    renderApp("/w/w-acme/usage");
    const rail = await screen.findByRole("navigation", { name: "Main" });
    expect(within(rail).getByRole("link", { name: "API docs" })).toHaveAttribute("href", "/w/w-acme/api");
  });

  it("fills in the workspace for a viewer, and never asks for its webhook", async () => {
    const { calls } = fakeApi(as("viewer"));
    renderApp("/w/w-acme/api");
    expect(await screen.findByRole("heading", { name: "API docs" })).toBeInTheDocument();
    expect(screen.getByLabelText("API address")).toHaveTextContent(API);
    const first = await screen.findByLabelText("First message, curl");
    expect(first).toHaveTextContent(`${API}/v1/messages`);
    expect(first).toHaveTextContent("$MSGPROXY_KEY");
    expect(await screen.findByLabelText("Get a number, curl")).toHaveTextContent(`${API}/v1/sessions/s-1`);
    // Adding numbers is not on this plan: those routes are left out.
    expect(screen.getByText(/does not let Acme Ltd add numbers/)).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Add a number" })).toBeNull();
    expect(screen.queryByRole("link", { name: "API keys" })).toBeNull();
    expect(calls.some((c) => c.path === `${W}/webhook`)).toBe(false);
  });

  it("shows the routes for adding numbers and the workspace's webhook to a developer", async () => {
    fakeApi(as("developer", 2));
    renderApp("/w/w-acme/api");
    expect(await screen.findByRole("heading", { name: "Add a number" })).toBeInTheDocument();
    expect(await screen.findByLabelText("Set the endpoint, curl")).toHaveTextContent("https://shop.example.com/hooks");
    expect(screen.getByLabelText("Send a template, curl")).toHaveTextContent('"pool": "official"');
  });

  it("switches every example to the language chosen, and remembers it", async () => {
    fakeApi(as("developer"));
    const user = userEvent.setup();
    renderApp("/w/w-acme/api");
    await screen.findByLabelText("First message, curl");
    await user.click(screen.getByRole("button", { name: "Rust" }));
    expect(screen.getByRole("button", { name: "Rust" })).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByLabelText("First message, Rust")).toHaveTextContent("reqwest::blocking::Client::new()");
    expect(screen.getByLabelText("Get usage, Rust")).toBeInTheDocument();
    expect(screen.queryByLabelText("Get usage, curl")).toBeNull();
    expect(localStorage.getItem("msgproxy.docs.lang")).toBe("rust");
  });

  it("takes a pasted key, hides it on screen and copies it whole", async () => {
    fakeApi(as("viewer"));
    const user = userEvent.setup();
    renderApp("/w/w-acme/api");
    const field = await screen.findByLabelText("API key");
    await user.type(field, "mpk_short");
    await user.click(screen.getByRole("button", { name: "Use in examples" }));
    expect(screen.getByText(/That is not an API key/)).toBeInTheDocument();

    await user.clear(field);
    await user.type(field, KEY);
    await user.click(screen.getByRole("button", { name: "Use in examples" }));
    const shown = await screen.findByLabelText("API key in the examples");
    expect(shown).toHaveTextContent("mpk_4f6c1a2b••••");
    expect(shown).not.toHaveTextContent(KEY);
    const first = screen.getByLabelText("First message, curl");
    expect(first).toHaveTextContent("Bearer mpk_4f6c1a2b••••");
    expect(first).not.toHaveTextContent(KEY);

    await user.click(screen.getByRole("button", { name: "Copy: First message, curl" }));
    expect(await navigator.clipboard.readText()).toContain(`Authorization: Bearer ${KEY}`);

    await user.click(screen.getByRole("button", { name: "Show" }));
    expect(screen.getByLabelText("First message, curl")).toHaveTextContent(KEY);

    await user.click(screen.getByRole("button", { name: "Forget it" }));
    expect(await screen.findByLabelText("API key")).toBeInTheDocument();
    expect(screen.getByLabelText("First message, curl")).toHaveTextContent("$MSGPROXY_KEY");
  });

  it("opens with a new key from the API keys page, keeping it out of the URL and storage", async () => {
    fakeApi({
      ...as("developer"),
      [`GET ${W}/keys`]: { body: { keys: [] } },
      [`POST ${W}/keys`]: {
        status: 201,
        body: { id: "k-1", name: "Shop backend", prefix: "mpk_4f6c1a2b", created_at: "2026-12-11T09:00:00Z", created_by: null, last_used_at: null, key: KEY },
      },
    });
    const user = userEvent.setup();
    const { router } = renderApp("/w/w-acme/keys");
    await user.type(await screen.findByLabelText("Name"), "Shop backend");
    await user.click(screen.getByRole("button", { name: "Create key" }));
    await user.click(await screen.findByRole("button", { name: "Open API docs with this key" }));

    expect(await screen.findByLabelText("API key in the examples")).toHaveTextContent("mpk_4f6c1a2b••••");
    await user.click(screen.getByRole("button", { name: "Copy: Get usage, curl" }));
    expect(await navigator.clipboard.readText()).toContain(KEY);

    const location = router.state.location;
    expect(location.pathname).toBe("/w/w-acme/api");
    expect(`${location.search}${location.hash}${JSON.stringify(location.state)}`).not.toContain(KEY.slice(12));
    expect(JSON.stringify({ ...localStorage })).not.toContain(KEY.slice(12));
    expect(JSON.stringify({ ...sessionStorage })).not.toContain(KEY.slice(12));
  });

  it("asks for the whole key of the one whose Docs button was used", async () => {
    fakeApi({
      ...as("developer"),
      [`GET ${W}/keys`]: {
        body: { keys: [{ id: "k-1", name: "Shop backend", prefix: "mpk_99999999", created_at: "2026-12-11T09:00:00Z", created_by: null, last_used_at: null }] },
      },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/keys");
    await user.click(await screen.findByRole("button", { name: "API docs with Shop backend" }));
    expect(await screen.findByRole("heading", { name: "Use Shop backend in the examples" })).toBeInTheDocument();
    expect(screen.getByText("mpk_99999999")).toBeInTheDocument();
    await user.type(screen.getByLabelText("API key"), KEY);
    await user.click(screen.getByRole("button", { name: "Use in examples" }));
    expect(screen.getByText(/does not start with mpk_99999999/)).toBeInTheDocument();
  });
});
