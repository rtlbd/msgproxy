// The Console against a fake /console/v1: its login, its pages and what each action sends, and
// "view as tenant", which shows the App's pages read-only.

import { QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { RouterProvider, createMemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { api } from "../api/client";
import { KNOWN_ERROR_CODES } from "../api/errors";
import { apiError, fakeApi } from "../test/http";
import { makeConsoleQueryClient, routes } from "./ConsoleApp";
import { amountText, duration, parseAmount, planChange, pointAtConsole, priceChanges, restoreCommand, retentionChange, type Backups, type BackupRun, type Overview, type Plan, type Restored, type Tenant } from "./api";
import { requester } from "./pages/deletions";
import { revenueByMonth } from "./pages/billing";
import { dayBefore } from "./pages/webhooks";

pointAtConsole();

beforeEach(() => {
  localStorage.clear();
  HTMLDialogElement.prototype.showModal ??= function (this: HTMLDialogElement) {
    this.setAttribute("open", "");
  };
  HTMLDialogElement.prototype.close ??= function (this: HTMLDialogElement) {
    this.removeAttribute("open");
  };
});
afterEach(() => vi.unstubAllGlobals());

function renderConsole(path: string) {
  api.setCsrf(null);
  const queryClient = makeConsoleQueryClient();
  const router = createMemoryRouter(routes, { initialEntries: [path] });
  const view = render(
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  );
  return { ...view, router };
}

const ops = { id: "u-ops", email: "ops@example.com", name: "Ops", email_verified: true, two_factor_enabled: true };
const me = { "GET /me": { body: { user: ops, operator: true, csrf_token: "csrf-c", workspaces: [], app_url: "https://app.example.com" } } };

const acme: Tenant = {
  id: "t-acme",
  name: "acme",
  display_name: "Acme Ltd",
  plan: "default",
  status: "active",
  status_reason: null,
  status_changed_at: null,
  created_at: "2026-12-01T09:00:00Z",
  messages_today: 12,
  messages_month: 340,
  numbers: 1,
  members: 2,
  last_message_at: "2026-12-11T09:00:00Z",
};

const usage = {
  plan: "default",
  rate_limit: null,
  messages: {
    day: { used: 12, limit: 1000, resets_at: "2026-12-12T00:00:00Z" },
    month: { used: 340, limit: null, resets_at: "2027-01-01T00:00:00Z" },
  },
  queue: { waiting: 0, limit: null },
  sessions: { used: 1, limit: null },
};

function tenantPage(t: Tenant = acme) {
  return {
    tenant: t,
    usage,
    members: [{ user_id: "u-ana", email: "ana@example.com", name: "Ana", role: "owner", joined_at: "2026-12-01T09:00:00Z" }],
    numbers: [],
    keys: [{ id: "k1", name: "shop", prefix: "mpk_ab12", created_at: "2026-12-01T09:00:00Z", created_by: null, last_used_at: null }],
    messages: [],
    webhook: null,
    audit: [],
    trial: null,
    billing: null,
  };
}

const plans: Plan[] = [
  { name: "default", requests_per_minute: 3000, burst: 300, messages_per_day: null, messages_per_month: null, max_queued: 10000, max_sessions: 0, retention_days: null, tenants: 1, public: true, prices: [{ plan: "default", currency: "BDT", interval: "month", amount: 150000 }] },
  { name: "team", requests_per_minute: null, burst: null, messages_per_day: 1000, messages_per_month: null, max_queued: null, max_sessions: 3, retention_days: 30, tenants: 0, public: false, prices: [] },
];

describe("the Console's pure logic", () => {
  it("turns a plan form into the change plan set makes", () => {
    expect(planChange({ messages_per_day: "1,000", max_sessions: "" })).toEqual({
      change: {
        requests_per_minute: null,
        burst: null,
        messages_per_day: 1000,
        messages_per_month: null,
        max_queued: null,
        max_sessions: null,
      },
    });
    // Only what changed is sent for an existing plan.
    expect(planChange({ ...asFields(plans[1]!), messages_per_day: "" }, plans[1])).toEqual({
      change: { messages_per_day: null },
    });
    expect(planChange({ max_queued: "-1" })).toEqual({ error: expect.stringMatching(/Messages waiting/) });
    expect(planChange({ burst: "5" })).toEqual({ error: expect.stringMatching(/requests a minute/) });
  });

  it("says durations and the day before in words and RFC 3339", () => {
    expect(duration(4.2)).toBe("4 s");
    expect(duration(180)).toBe("3 min");
    expect(duration(7200)).toBe("2 h");
    expect(dayBefore(Date.UTC(2026, 11, 11, 10, 0, 0))).toBe("2026-12-10T10:00:00Z");
  });

  it("has a message for every error code docs/console-api.md documents", () => {
    const doc = readFileSync(resolve(__dirname, "../../../docs/console-api.md"), "utf8");
    const documented = new Set([...doc.matchAll(/`\d{3} ([a-z_]+)`/g)].map((m) => m[1]!));
    expect(documented.size).toBeGreaterThan(5);
    expect([...documented].filter((c) => !KNOWN_ERROR_CODES.includes(c))).toEqual([]);
  });

  it("points the shared client at /console/v1 and the views at /view/{id}", () => {
    expect(api.base).toBe("/console/v1");
    expect(api.ws("t 1")).toBe("/view/t%201");
    expect(api.readOnly).toBe(true);
  });
});

function asFields(p: Plan) {
  return Object.fromEntries(
    (["requests_per_minute", "burst", "messages_per_day", "messages_per_month", "max_queued", "max_sessions"] as const).map(
      (k) => [k, p[k] === null ? "" : String(p[k])],
    ),
  );
}

describe("logging in", () => {
  it("sends anyone without a Console login to its login, which asks for the second factor", async () => {
    const { calls } = fakeApi({
      "GET /me": apiError(404, "not_found", "no such route"),
      "POST /login": { body: { two_factor_required: true, challenge: "mpc_1", expires_in: 300 } },
      "POST /login/two-factor": { body: { user: ops, csrf_token: "csrf-c" } },
    });
    const { router } = renderConsole("/tenants");
    expect(await screen.findByRole("heading", { name: "Operator login" })).toBeInTheDocument();
    expect(router.state.location.search).toBe("?next=%2Ftenants");
    await userEvent.type(screen.getByLabelText("E-mail address"), "ops@example.com");
    await userEvent.type(screen.getByLabelText("Password"), "correct horse battery");
    await userEvent.click(screen.getByRole("button", { name: "Continue" }));
    await userEvent.type(await screen.findByLabelText("Code"), "123456");
    await userEvent.click(screen.getByRole("button", { name: "Log in" }));
    await waitFor(() => expect(calls.some((c) => c.path === "/login/two-factor")).toBe(true));
    expect(calls.find((c) => c.path === "/login/two-factor")!.body).toEqual({ challenge: "mpc_1", code: "123456" });
  });

  it("tells an operator without two-factor login what to do", async () => {
    fakeApi({
      "GET /me": apiError(404, "not_found"),
      "POST /login": apiError(403, "two_factor_required"),
    });
    renderConsole("/login");
    await userEvent.type(await screen.findByLabelText("E-mail address"), "ops@example.com");
    await userEvent.type(screen.getByLabelText("Password"), "pw");
    await userEvent.click(screen.getByRole("button", { name: "Continue" }));
    expect(await screen.findByRole("alert")).toHaveTextContent(/Turn it on in the App/);
  });
});

describe("tenants", () => {
  it("lists tenants and finds them by name", async () => {
    fakeApi({ ...me, "GET /tenants": { body: { tenants: [acme, { ...acme, id: "t-b", name: "beta", display_name: "Beta", status: "suspended" }] } } });
    renderConsole("/tenants");
    const table = await screen.findByRole("table", { name: "Tenants" });
    expect(within(table).getByRole("link", { name: "Acme Ltd" })).toHaveAttribute("href", "/tenants/t-acme");
    expect(within(table).getByText("suspended")).toBeInTheDocument();
    await userEvent.type(screen.getByLabelText("Find"), "beta");
    expect(within(table).queryByRole("link", { name: "Acme Ltd" })).not.toBeInTheDocument();
  });

  it("suspends with a reason, changes the plan, and deletes only once named again", async () => {
    let current = acme;
    const { calls } = fakeApi({
      ...me,
      "GET /plans": { body: { plans } },
      [`GET /tenants/${acme.id}`]: () => ({ body: tenantPage(current) }),
      [`POST /tenants/${acme.id}/suspend`]: () => {
        current = { ...acme, status: "suspended", status_reason: "unpaid" };
        return { body: { changed: true, tenant: current } };
      },
      [`POST /tenants/${acme.id}/plan`]: () => ({ body: { tenant: { ...current, plan: "team" } } }),
      [`DELETE /tenants/${acme.id}`]: (req) =>
        (req.body as { confirm: string }).confirm === "acme"
          ? { body: { name: "acme", numbers_deleted: 0, numbers_unassigned: 0 } }
          : apiError(422, "confirmation"),
      "GET /tenants": { body: { tenants: [] } },
    });
    const { router } = renderConsole(`/tenants/${acme.id}`);
    expect(await screen.findByRole("heading", { name: /Acme Ltd/ })).toBeInTheDocument();
    expect(screen.getByText("mpk_ab12…")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "View as tenant" })).toHaveAttribute("href", `/w/${acme.id}`);

    await userEvent.selectOptions(await screen.findByLabelText("Plan"), "team");
    await userEvent.click(screen.getByRole("button", { name: "Change plan" }));
    await screen.findByText("Acme Ltd is on plan team.");

    await userEvent.click(screen.getByRole("button", { name: "Suspend" }));
    const dialog = await screen.findByRole("dialog", { name: /Suspend Acme Ltd/ });
    await userEvent.type(within(dialog).getByLabelText("Reason"), "unpaid");
    await userEvent.click(within(dialog).getByRole("button", { name: "Suspend" }));
    await screen.findByText(/its new messages are refused/);
    const suspend = calls.find((c) => c.path.endsWith("/suspend"))!;
    expect(suspend.body).toEqual({ reason: "unpaid" });
    expect(suspend.headers["x-csrf-token"]).toBe("csrf-c");

    await userEvent.click(await screen.findByRole("button", { name: "Delete tenant" }));
    const del = await screen.findByRole("dialog", { name: /Delete Acme Ltd/ });
    await userEvent.type(within(del).getByLabelText("Short name"), "acme-ltd");
    await userEvent.click(within(del).getByRole("button", { name: "Delete tenant" }));
    expect(await within(del).findByRole("alert")).toHaveTextContent(/short name exactly/);
    await userEvent.clear(within(del).getByLabelText("Short name"));
    await userEvent.type(within(del).getByLabelText("Short name"), "acme");
    await userEvent.click(within(del).getByRole("button", { name: "Delete tenant" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/tenants"));
  });
});

describe("plans, nodes and numbers", () => {
  it("creates a plan with what the form says", async () => {
    const { calls } = fakeApi({ ...me, "GET /plans": { body: { plans } }, "PUT /plans/pro": { status: 201, body: plans[1] } });
    renderConsole("/plans");
    await userEvent.click(await screen.findByRole("button", { name: "New plan" }));
    await userEvent.type(screen.getByLabelText("Name"), "pro");
    await userEvent.type(screen.getByLabelText("Messages a day"), "5000");
    await userEvent.click(screen.getByRole("button", { name: "Save plan" }));
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true));
    expect(calls.find((c) => c.method === "PUT")!.body).toMatchObject({ messages_per_day: 5000, max_sessions: null });
  });

  it("adds a node and shows a made-up verify token once", async () => {
    const { calls } = fakeApi({
      ...me,
      "GET /nodes": { body: { nodes: [], can_add: true } },
      "POST /nodes": { status: 201, body: { created: true, answered: [2, "phone number(s)"], secret_kept: false, secret_generated: false, verify_token: "vt-123" } },
    });
    renderConsole("/nodes");
    await userEvent.click(await screen.findByRole("button", { name: "Add a node" }));
    await userEvent.type(screen.getByLabelText("Name"), "meta-1");
    await userEvent.selectOptions(screen.getByLabelText("Kind"), "meta-cloud");
    await userEvent.type(screen.getByLabelText("Business account id"), "1022");
    await userEvent.type(screen.getByLabelText("Access token"), "EAAG");
    await userEvent.type(screen.getByLabelText(/App secret/), "s3cret-s3cret-s3cret");
    await userEvent.click(screen.getByRole("button", { name: "Add node" }));
    expect(await screen.findByLabelText("Verify token")).toHaveTextContent("vt-123");
    expect(calls.find((c) => c.method === "POST")!.body).toMatchObject({
      name: "meta-1",
      provider: "meta-cloud",
      account_id: "1022",
      api_key: "EAAG",
    });
  });

  it("names each circuit state the server sends, and hides an error the node got over", async () => {
    const node = (name: string, circuit: string, failures: number, last_error: string | null) => ({
      name, source: "database", in_use: "yes", provider: "openwa", sessions: 0, assigned_sessions: 0, max_sessions: null,
      circuit, consecutive_failures: failures, circuit_open_until: null, circuit_trips: 0, circuit_opened_at: null,
      failing_since: null, last_success_at: "2026-12-13T10:00:00Z", last_failure_at: null, last_error, polled: true,
    });
    fakeApi({
      ...me,
      "GET /nodes": {
        body: {
          nodes: [
            node("well", "closed", 0, "timed out an hour ago"),
            node("down", "open", 3, "connection refused"),
            node("trying", "probing", 3, "connection refused"),
          ],
          can_add: true,
        },
      },
    });
    renderConsole("/nodes");
    // The first match is the name in the row's first cell (the buttons repeat it for screen readers).
    const row = async (name: string) => (await screen.findAllByText(name))[0]!.closest("tr")!;
    expect(within(await row("trying")).getByText("probing")).toBeInTheDocument();
    expect(within(await row("down")).getByText("open")).toBeInTheDocument();
    expect(within(await row("down")).getByText("connection refused")).toBeInTheDocument();
    expect(within(await row("well")).getByText("closed")).toBeInTheDocument();
    expect(within(await row("well")).queryByText("timed out an hour ago")).toBeNull();
  });

  it("assigns a waiting number to a tenant", async () => {
    const waiting = {
      id: "s1", node: "node-1", remote_id: "r1", tenant_id: null, pool: "default", name: null, phone: "8801700000001",
      status: "ready", eligible: false, score: 0, reasons: [], explanations: [], webhook: "-", provider: "openwa", quality: null, self_service: false,
    };
    const { calls } = fakeApi({
      ...me,
      "GET /sessions": { body: { sessions: [waiting], tenants: [{ id: "t-acme", name: "acme" }] } },
      "POST /sessions/assign": { body: { id: "s1" } },
    });
    renderConsole("/numbers");
    const table = await screen.findByRole("table", { name: "Numbers" });
    await userEvent.click(within(table).getByRole("button", { name: /^Assign/ }));
    const dialog = await screen.findByRole("dialog");
    await userEvent.clear(within(dialog).getByLabelText("Pool"));
    await userEvent.type(within(dialog).getByLabelText("Pool"), "otp");
    await userEvent.click(within(dialog).getByRole("button", { name: "Assign" }));
    await waitFor(() => expect(calls.some((c) => c.path === "/sessions/assign")).toBe(true));
    expect(calls.find((c) => c.path === "/sessions/assign")!.body).toEqual({
      node: "node-1",
      session: "r1",
      tenant_id: "t-acme",
      pool: "otp",
    });
  });
});

describe("messages", () => {
  it("shows a text only when it is opened", async () => {
    const detail = {
      message: {
        id: "m1", status: "delivered", to: "8801712345678", pool: "default", session: null, attempts: 1,
        provider_message_id: null, error: null, idempotency_key: null, template: null,
        created_at: "2026-12-11T09:00:00Z", updated_at: "2026-12-11T09:00:00Z", sent_at: null, expires_at: "2026-12-11T10:00:00Z",
      },
      text: null, text_visible: false, text_length: 42, text_preview: "", template: null, requested_session: null,
      pinned: false, next_attempt_at: "2026-12-11T09:00:00Z", queued_by: { type: "dashboard" }, attempts: [], timeline: [], events: [],
      tenant: { id: "t-acme", name: "acme" },
    };
    const { calls } = fakeApi({ ...me, "GET /messages/m1": { body: detail }, "POST /messages/m1/text": { body: { text: "Your code is 482913", template: null } } });
    renderConsole("/messages/m1");
    expect(await screen.findByText("42 characters")).toBeInTheDocument();
    expect(screen.queryByText(/482913/)).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Show the text" }));
    expect(await screen.findByText("Your code is 482913")).toBeInTheDocument();
    expect(calls.filter((c) => c.path === "/messages/m1/text")).toHaveLength(1);
  });

  it("asks for a tenant or an id before listing", async () => {
    fakeApi({ ...me, "GET /tenants": { body: { tenants: [acme] } } });
    renderConsole("/messages");
    expect(await screen.findByText("Choose a tenant first")).toBeInTheDocument();
  });
});

describe("view as tenant", () => {
  it("shows the App's pages for the tenant, read-only, under a banner", async () => {
    const ws = { id: "t-acme", name: "acme", display_name: "Acme Ltd", plan: "default", role: "viewer", created_at: "2026-12-01T09:00:00Z" };
    const { calls } = fakeApi({
      ...me,
      "GET /view/t-acme": { body: ws },
      "GET /view/t-acme/members": {
        body: { members: [{ user_id: "u-ana", email: "ana@example.com", name: "Ana", role: "viewer", joined_at: "2026-12-01T09:00:00Z" }] },
      },
      "GET /view/t-acme/messages?limit=50": { body: { messages: [], next_before: null } },
      "GET /view/t-acme/sessions": { body: { sessions: [], pools: [], limit: { used: 0, limit: null }, can_manage: false } },
    });
    renderConsole("/w/t-acme/members");
    const banner = await screen.findByRole("note", { name: "Read-only view" });
    await waitFor(() => expect(banner).toHaveTextContent(/Viewing Acme Ltd as a viewer, read-only/));
    expect(await screen.findByText("ana@example.com")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /Leave/ })).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("link", { name: "Messages" }));
    expect(await screen.findByText("No messages yet")).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Download as CSV" })).not.toBeInTheDocument();
    expect(calls.every((c) => c.method === "GET")).toBe(true);
    expect(calls.some((c) => c.path.startsWith("/workspaces"))).toBe(false);
  });
});

describe("billing in the Console", () => {
  it("reads prices as the currency's unit and sends only what changed", () => {
    expect(parseAmount("1,500.5")).toBe(150050);
    expect(parseAmount("")).toBeNull();
    for (const bad of ["1.234", "-1", "abc", "1e3"]) expect(parseAmount(bad)).toBeUndefined();
    expect(amountText(150005)).toBe("1500.05");
    expect(priceChanges({ "BDT:month": "1500", "USD:month": "" }, plans[0])).toEqual({ prices: [] });
    expect(priceChanges({ "BDT:month": "", "USD:year": "99" }, plans[0])).toEqual({
      prices: [
        { currency: "BDT", interval: "month", amount: null },
        { currency: "USD", interval: "year", amount: 9900 },
      ],
    });
    expect(priceChanges({ "BDT:year": "x" })).toEqual({ error: expect.stringMatching(/BDT yearly/) });
    expect(
      revenueByMonth([
        { month: "2026-11-01", currency: "BDT", payments: 1, gross: 1, refunds: 0, net: 1 },
        { month: "2026-12-01", currency: "BDT", payments: 1, gross: 1, refunds: 0, net: 1 },
        { month: "2026-12-01", currency: "USD", payments: 1, gross: 1, refunds: 0, net: 1 },
      ]).map(([m, rows]) => [m, rows.length]),
    ).toEqual([
      ["2026-12-01", 2],
      ["2026-11-01", 1],
    ]);
  });

  it("prices a plan and makes it public", async () => {
    const { calls } = fakeApi({ ...me, "GET /plans": { body: { plans } }, "PUT /plans/team": { body: plans[1] } });
    renderConsole("/plans");
    await screen.findAllByText("team");
    await userEvent.click(screen.getAllByRole("button").find((b) => b.textContent === "Edit team")!);
    await userEvent.type(screen.getByLabelText("USD monthly"), "25");
    await userEvent.click(screen.getByLabelText(/Public/));
    await userEvent.click(screen.getByRole("button", { name: "Save plan" }));
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true));
    expect(calls.find((c) => c.method === "PUT")!.body).toEqual({
      public: true,
      prices: [{ currency: "USD", interval: "month", amount: 2500 }],
    });
  });

  it("shows revenue, marks a bank transfer paid and accepts a payment under review", async () => {
    const invoice = {
      id: "inv-1", number: "INV-000007", kind: "renewal", plan: "default", currency: "BDT", interval: "month",
      period_start: "2026-12-01T00:00:00Z", period_end: "2027-01-01T00:00:00Z", subtotal: 100000, vat_rate: 15,
      vat: 15000, total: 115000, status: "open", issued_at: "2026-12-01T00:00:00Z", due_at: "2026-12-01T00:00:00Z",
      paid_at: null, seller: { name: null, address: null, tax_id: null },
      buyer: { name: "Acme Ltd", address: null, tax_id: null, email: null }, tenant: { id: "t-acme", name: "acme" },
    };
    const review = {
      id: "p-2", invoice_id: "inv-2", provider: "sslcommerz", status: "review", amount: 115000, currency: "BDT",
      refunded: 0, detail: "charged 1000.00 BDT, the invoice is 1150.00 BDT", created_at: "2026-12-10T10:00:00Z",
      paid_at: null, tenant: { id: "t-acme", name: "acme" }, invoice_number: "INV-000008",
      provider_payment: null, provider_session: null,
    };
    const { calls } = fakeApi({
      ...me,
      "GET /billing/revenue?months=12": {
        body: { from: "2026-01-01", months: [{ month: "2026-12-01", currency: "BDT", payments: 3, gross: 345000, refunds: 15000, net: 330000 }] },
      },
      "GET /billing/invoices?status=open": { body: { invoices: [invoice] } },
      "GET /billing/payments": { body: { payments: [review], next_before: null } },
      "POST /billing/invoices/inv-1/bank-payment": { body: { payment: { ...review, status: "paid" } } },
      "POST /billing/payments/p-2/accept": { body: { payment: { ...review, status: "paid" } } },
    });
    renderConsole("/billing");
    expect(await screen.findByText("BDT 3,300.00")).toBeInTheDocument();
    await screen.findAllByText("INV-000007");
    await userEvent.click(screen.getAllByRole("button").find((b) => b.textContent === "Mark paid INV-000007")!);
    const dialog = await screen.findByRole("dialog");
    await userEvent.type(within(dialog).getByLabelText("The bank's reference"), "CITY-77");
    await userEvent.click(within(dialog).getByRole("button", { name: "Mark paid" }));
    await waitFor(() => expect(calls.some((c) => c.path.endsWith("/bank-payment"))).toBe(true));
    expect(calls.find((c) => c.path.endsWith("/bank-payment"))!.body).toEqual({ reference: "CITY-77" });
    await userEvent.click(await screen.findByRole("button", { name: "Accept" }));
    await userEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Accept payment" }));
    await waitFor(() => expect(calls.some((c) => c.path.endsWith("/accept"))).toBe(true));
  });
});

describe("retention and deletions", () => {
  it("turns the retention field into a change, and checks it", () => {
    expect(retentionChange("90")).toEqual({ retention_days: 90 });
    expect(retentionChange("")).toEqual({ retention_days: null });
    expect(retentionChange("30", plans[1])).toEqual({});
    expect(retentionChange("", plans[1])).toEqual({ retention_days: null });
    expect(retentionChange("0")).toEqual({ error: expect.stringMatching(/1 to 3650/) });
    expect(retentionChange("4000")).toEqual({ error: expect.stringMatching(/1 to 3650/) });
    expect(retentionChange("1.5")).toEqual({ error: expect.stringMatching(/Texts kept/) });
    expect(requester({ requested_by: { type: "user", id: "u", name: "ana@example.com" } })).toBe("ana@example.com");
    expect(requester({ requested_by: { type: "operator", id: "u", name: "ops@example.com" } })).toBe("operator ops@example.com");
  });

  it("a new plan keeps texts 90 days unless the form says otherwise", async () => {
    const { calls } = fakeApi({ ...me, "GET /plans": { body: { plans } }, "PUT /plans/pro": { status: 201, body: plans[1] } });
    renderConsole("/plans");
    expect(await screen.findByText("forever")).toBeInTheDocument();
    await userEvent.click(await screen.findByRole("button", { name: "New plan" }));
    await userEvent.type(screen.getByLabelText("Name"), "pro");
    expect(screen.getByLabelText("Texts kept, days")).toHaveValue("90");
    await userEvent.clear(screen.getByLabelText("Texts kept, days"));
    await userEvent.type(screen.getByLabelText("Texts kept, days"), "30");
    await userEvent.click(screen.getByRole("button", { name: "Save plan" }));
    await waitFor(() => expect(calls.some((c) => c.method === "PUT")).toBe(true));
    expect(calls.find((c) => c.method === "PUT")!.body).toMatchObject({ retention_days: 30 });
  });

  it("lists pending deletions and cancels one", async () => {
    const pending = {
      tenant_id: acme.id,
      name: "acme",
      display_name: "Acme Ltd",
      requested_at: "2026-12-11T09:00:00Z",
      requested_by: { type: "user", id: "u-ana", name: "ana@example.com" },
      purge_at: "2026-12-18T09:00:00Z",
      purging: false,
      status_before: "suspended",
    };
    let deletions = [pending];
    const { calls } = fakeApi({
      ...me,
      "GET /deletions": () => ({ body: { deletions, grace_days: 7 } }),
      [`DELETE /tenants/${acme.id}/deletion`]: () => {
        deletions = [];
        return { body: { status: "suspended" } };
      },
    });
    renderConsole("/deletions");
    expect(await screen.findByRole("link", { name: "Acme Ltd" })).toHaveAttribute("href", `/tenants/${acme.id}`);
    expect(screen.getByText("by ana@example.com")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: /Cancel the deletion of Acme Ltd/ }));
    const dialog = await screen.findByRole("dialog", { name: /Keep Acme Ltd/ });
    expect(dialog).toHaveTextContent(/suspended/);
    await userEvent.click(within(dialog).getByRole("button", { name: "Cancel the deletion" }));
    expect(await screen.findByText(/Acme Ltd is kept: it is suspended again/)).toBeInTheDocument();
    expect(await screen.findByText("No workspace is being deleted")).toBeInTheDocument();
    expect(calls.find((c) => c.method === "DELETE")!.headers["x-csrf-token"]).toBe("csrf-c");
  });

  it("shows a tenant being deleted with a way to keep it", async () => {
    const deleting: Tenant = { ...acme, status: "deleting" };
    const { calls } = fakeApi({
      ...me,
      "GET /plans": { body: { plans } },
      [`GET /tenants/${acme.id}`]: {
        body: {
          ...tenantPage(deleting),
          deletion: {
            tenant_id: acme.id,
            requested_at: "2026-12-11T09:00:00Z",
            requested_by: { type: "user", id: "u-ana", name: "ana@example.com" },
            purge_at: "2026-12-18T09:00:00Z",
            purging: false,
            status_before: "active",
          },
        },
      },
      [`DELETE /tenants/${acme.id}/deletion`]: { body: { status: "active" } },
    });
    renderConsole(`/tenants/${acme.id}`);
    expect(await screen.findByText(/Being deleted: its data goes/)).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Suspend" })).not.toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Delete now" })).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Cancel the deletion" }));
    const dialog = await screen.findByRole("dialog", { name: /Keep Acme Ltd/ });
    await userEvent.click(within(dialog).getByRole("button", { name: "Cancel the deletion" }));
    await screen.findByText(/The deletion is cancelled/);
    expect(calls.some((c) => c.method === "DELETE" && c.path === `/tenants/${acme.id}/deletion`)).toBe(true);
  });
});

describe("backups", () => {
  const run = (id: number, kind: BackupRun["kind"], ok: boolean, finished_at: string): BackupRun => ({
    id,
    kind,
    started_at: finished_at.replace(/:(\d\d)Z$/, ":00Z"),
    finished_at,
    ok,
    cluster: "7450",
    base_name: "base_000000010000000000000004",
    dump_name: kind === "backup" && ok ? "msgproxy-20261216T213012Z.dump" : null,
    dump_bytes: kind === "backup" && ok ? 5_242_880 : null,
    detail: ok ? (kind === "verify" ? "restored: migration 39, 3 tenant(s)" : null) : "the dump failed",
  });
  const healthy: Backups = {
    at: "2026-12-17T12:00:00Z",
    state: "ok",
    problems: [],
    service: {
      started_at: "2026-12-14T08:00:00Z",
      bucket: "s3://backups/msgproxy",
      keep_days: 7,
      backup_at: "21:30",
      verify_day: 7,
      verify_possible: false,
      heartbeat: true,
      check_ok: true,
      check_detail: null,
      check_at: "2026-12-17T11:58:00Z",
    },
    archiver: {
      mode: "on",
      archived_count: 1234,
      last_archived_wal: "000000010000000000000010",
      last_archived_at: "2026-12-17T11:59:00Z",
      failed_count: 0,
      last_failed_wal: null,
      last_failed_at: null,
    },
    database_bytes: 52_428_800,
    last_backup: run(3, "backup", true, "2026-12-16T21:31:12Z"),
    last_verify: run(2, "verify", true, "2026-12-15T10:00:00Z"),
    window: { from: "2026-12-09T21:31:00Z", to: "2026-12-17T11:59:00Z" },
    runs: [run(3, "backup", true, "2026-12-16T21:31:12Z"), run(2, "verify", true, "2026-12-15T10:00:00Z")],
    restored: null,
    request: null,
  };
  const restored: Restored = {
    at: "2026-12-16T08:00:00Z",
    by: "alice",
    messages_unknown: 3,
    tenants: 1,
    logins_ended: 5,
    data_until: "2026-12-16T06:30:00Z",
    per_tenant: [{ tenant_id: acme.id, name: "acme", messages: 3 }],
    backed_up_since: true,
    reviewed: null,
  };

  it("says backups work, and what a restore can reach", async () => {
    fakeApi({ ...me, "GET /backups": { body: healthy } });
    renderConsole("/backups");
    expect(await screen.findByText("Backups are working")).toBeInTheDocument();
    expect(screen.getByText(/A restore can bring back any moment from/)).toBeInTheDocument();
    expect(screen.getByText("s3://backups/msgproxy")).toBeInTheDocument();
    expect(screen.getByText(/by hand, with the private key/)).toBeInTheDocument();
    expect(screen.getByText(/msgproxy-20261216T213012Z.dump \(5(\.0)? MB\)/)).toBeInTheDocument();
    expect(screen.getByText("restored: migration 39, 3 tenant(s)")).toBeInTheDocument();
    // A backup can be asked for; nothing here restores.
    expect(screen.getByRole("button", { name: "Back up now" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: /restore/i })).not.toBeInTheDocument();
  });

  it("lists what is wrong, a recent restore, and a failed job", async () => {
    fakeApi({
      ...me,
      "GET /backups": {
        body: {
          ...healthy,
          state: "failing",
          problems: [
            { level: "failing", text: "The last backup, 2026-12-17 11:00 UTC, failed: the dump failed." },
            { level: "warning", text: "No test restore since 2026-12-08 10:00 UTC." },
          ],
          runs: [run(4, "backup", false, "2026-12-17T11:00:00Z"), ...healthy.runs],
          restored: { ...restored, reviewed: { at: "2026-12-16T09:00:00Z", by: "bob@example.com" } },
        } satisfies Backups,
      },
    });
    renderConsole("/backups");
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Backups need attention now");
    expect(alert).toHaveTextContent("Now: The last backup, 2026-12-17 11:00 UTC, failed: the dump failed.");
    expect(alert).toHaveTextContent("No test restore since");
    expect(screen.getByText(/Restored from a backup/)).toBeInTheDocument();
    expect(screen.getByText(/alice ran msgproxy after-restore/)).toHaveTextContent(
      /bob@example.com went through the checklist/,
    );
    expect(screen.getAllByText("failed")).toHaveLength(1);
  });

  it("says when backups are off, and the overview says so too", async () => {
    const off: Backups = { ...healthy, state: "off", service: null, archiver: { ...healthy.archiver, mode: "off" }, last_backup: null, last_verify: null, window: null, runs: [] };
    const overview: Overview = {
      at: "2026-12-17T12:00:00Z",
      queue: { queued: 0, sending: 0, due: 0, oldest_due_secs: 0 },
      sends: { from: "2026-12-17T11:31:00Z", minutes: [], totals: {} },
      nodes: { total: 1, open: [], disabled: [] },
      numbers: { assigned: 0, ready: 0, not_ready: [], unassigned: 0 },
      webhooks: { paused: 0, failing: 0, events_pending: 0, events_delivering: 0 },
      tenants: { total: 1, suspended: 0 },
      backups: { state: "off", problems: [], last_backup_at: null, restore_to_review: null },
    };
    fakeApi({ ...me, "GET /backups": { body: off }, "GET /overview": { body: overview } });
    const { router } = renderConsole("/");
    expect(await screen.findByText("This database is not backed up.")).toBeInTheDocument();
    await userEvent.click(screen.getByRole("link", { name: "See the backups" }));
    expect(router.state.location.pathname).toBe("/backups");
    expect(await screen.findByText(/Set BACKUP_S3_PREFIX/)).toBeInTheDocument();
    expect(screen.getByText("No job recorded yet")).toBeInTheDocument();
    expect(screen.getByText("not set up")).toBeInTheDocument();
  });

  it("writes the restore command for each way of restoring", () => {
    expect(restoreCommand({ mode: "moment", at: "2026-12-17T08:30:00.000Z", keepCopy: true })).toBe(
      "export WALG_PGP_KEY_PASSPHRASE='…'   # the private key's passphrase\n" +
        "ops/backup/restore.sh --key backup-private.asc --to 2026-12-17T08:30:00Z",
    );
    expect(restoreCommand({ mode: "newest", keepCopy: false }).split("\n")[1]).toBe(
      "ops/backup/restore.sh --key backup-private.asc --no-copy",
    );
    expect(restoreCommand({ mode: "dump", dump: "msgproxy-20261216T213012Z.dump", keepCopy: true }).split("\n")[1]).toBe(
      "ops/backup/restore.sh --key backup-private.asc --dump msgproxy-20261216T213012Z.dump",
    );
  });

  it("checks the moment against what the backups reach", async () => {
    fakeApi({ ...me, "GET /backups": { body: healthy } });
    renderConsole("/backups");
    const moment = await screen.findByLabelText("Moment (your time zone)");
    expect(screen.getByText("Choose a moment first.")).toBeInTheDocument();
    await userEvent.type(moment, "2026-12-01T10:00:00");
    expect(screen.getByText(/Too early: the oldest moment kept is/)).toBeInTheDocument();
    await userEvent.clear(moment);
    await userEvent.type(moment, "2026-12-15T10:00:00");
    const utc = new Date("2026-12-15T10:00:00").toISOString().replace(/\.\d+Z$/, "Z");
    expect(screen.getByLabelText("The restore command")).toHaveTextContent(`--to ${utc}`);
    await userEvent.click(screen.getByLabelText(/From a daily dump/));
    await userEvent.selectOptions(screen.getByLabelText("Dump"), "msgproxy-20261216T213012Z.dump");
    await userEvent.click(screen.getByLabelText(/Keep a copy of the data/));
    expect(screen.getByLabelText("The restore command")).toHaveTextContent(
      "--dump msgproxy-20261216T213012Z.dump --no-copy",
    );
  });

  it("asks the backup service for a backup and follows it", async () => {
    let request: Backups["request"] = null;
    const { calls } = fakeApi({
      ...me,
      "GET /backups": () => ({ body: { ...healthy, request } }),
      "POST /backups/now": () => {
        request = {
          id: 7,
          requested_at: healthy.at,
          requested_by_name: "ops@example.com",
          started_at: null,
          finished_at: null,
          ok: null,
          run_id: null,
          detail: null,
        };
        return { status: 202, body: { request } };
      },
    });
    renderConsole("/backups");
    await userEvent.click(await screen.findByRole("button", { name: "Back up now" }));
    expect(await screen.findByText(/waiting for the backup service/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Backup on its way" })).toBeDisabled();
    expect(calls.find((c) => c.method === "POST")!.headers["x-csrf-token"]).toBe("csrf-c");
  });

  it("says why a backup cannot be asked for", async () => {
    fakeApi({
      ...me,
      "GET /backups": { body: healthy },
      "POST /backups/now": { status: 409, body: { error: { code: "backup_requested", message: "x" } } },
    });
    renderConsole("/backups");
    await userEvent.click(await screen.findByRole("button", { name: "Back up now" }));
    expect(await screen.findByText(/A backup was already asked for/)).toBeInTheDocument();
  });

  it("lists what to check after a restore until someone has", async () => {
    let current: Restored = { ...restored, backed_up_since: false };
    const { calls } = fakeApi({
      ...me,
      "GET /backups": () => ({ body: { ...healthy, restored: current } }),
      "POST /backups/restore/review": () => {
        current = { ...current, reviewed: { at: healthy.at, by: "ops@example.com" } };
        return { body: { restored: current } };
      },
    });
    renderConsole("/backups");
    expect(await screen.findByText(/After the restore .*: what to check/)).toBeInTheDocument();
    expect(screen.getByText("No backup since the restore")).toBeInTheDocument();
    expect(screen.getByText("3 waiting messages ended as unknown")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "acme" })).toHaveAttribute("href", `/tenants/${acme.id}`);
    expect(screen.getByText(/Everyone was logged out \(5 logins\)/)).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "All checked" }));
    expect(await screen.findByText(/ops@example.com went through the checklist/)).toBeInTheDocument();
    expect(screen.queryByText(/After the restore .*: what to check/)).not.toBeInTheDocument();
    expect(calls.filter((c) => c.method === "POST")).toHaveLength(1);
  });

  it("reminds on the overview of a restore nobody went through", async () => {
    const overview = {
      at: "2026-12-17T12:00:00Z",
      queue: { queued: 0, sending: 0, due: 0, oldest_due_secs: 0 },
      sends: { from: "2026-12-17T11:31:00Z", minutes: [], totals: {} },
      nodes: { total: 1, open: [], disabled: [] },
      numbers: { assigned: 0, ready: 0, not_ready: [], unassigned: 0 },
      webhooks: { paused: 0, failing: 0, events_pending: 0, events_delivering: 0 },
      tenants: { total: 1, suspended: 0 },
      backups: { state: "ok", problems: [], last_backup_at: null, restore_to_review: "2026-12-16T08:00:00Z" },
    } satisfies Overview;
    fakeApi({ ...me, "GET /overview": { body: overview } });
    renderConsole("/");
    expect(await screen.findByText(/Restored from a backup/)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Go through the checklist" })).toHaveAttribute("href", "/backups");
  });
});
