import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { BillingPage, Invoice, PlanOffer, Subscription } from "../api/types";
import { acme, apiError, fakeApi, meBody } from "../test/http";
import { renderApp } from "../test/render";
import { formatMoney, planMove, priceOf, standing } from "./pages/billing";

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

const DAY = 86_400_000;
const now = Date.UTC(2026, 11, 11, 12);

function plan(name: string, bdt: number | null, extra: Partial<PlanOffer> = {}): PlanOffer {
  return {
    name,
    public: true,
    requests_per_minute: 600,
    burst: 60,
    messages_per_day: null,
    messages_per_month: 10_000,
    max_queued: null,
    max_sessions: 2,
    prices: bdt === null ? [] : [{ plan: name, currency: "BDT", interval: "month", amount: bdt }],
    ...extra,
  };
}

function sub(overrides: Partial<Subscription> = {}): Subscription {
  return {
    status: "trialing",
    plan: "default",
    next_plan: null,
    next_plan_at: null,
    currency: "BDT",
    interval: "month",
    trial_ends_at: new Date(now + 10 * DAY).toISOString(),
    current_period_start: null,
    current_period_end: null,
    cancel_at_period_end: false,
    past_due_since: null,
    suspends_at: new Date(now + 17 * DAY).toISOString(),
    status_changed_at: new Date(now - 4 * DAY).toISOString(),
    ...overrides,
  };
}

describe("billing's pure logic", () => {
  it("writes money as the invoices do", () => {
    expect(formatMoney(115_000, "BDT")).toBe("BDT 1,150.00");
    expect(formatMoney(5, "USD")).toBe("USD 0.05");
    expect(formatMoney(-1_234_567, "USD")).toBe("-USD 12,345.67");
  });

  it("knows what a plan change does", () => {
    const cheap = plan("lite", 50_000);
    const mid = plan("default", 100_000);
    const dear = plan("pro", 300_000);
    expect(planMove(sub(), mid, dear, "month")).toBe("now");
    expect(planMove(sub(), mid, mid, "month")).toBe("same");
    const paid = sub({ status: "active" });
    expect(planMove(paid, mid, dear, "month")).toBe("upgrade");
    expect(planMove(paid, mid, cheap, "month")).toBe("at_period_end");
    expect(planMove(paid, mid, dear, "year")).toBe("at_period_end");
    expect(planMove(sub({ status: "past_due" }), mid, cheap, "month")).toBe("now");
    expect(priceOf(dear, "USD", "month")).toBeNull();
  });

  it("says where a subscription stands, and how urgently", () => {
    expect(standing(sub(), now)).toEqual({ tone: null, text: expect.stringMatching(/ends in 10 days/) });
    expect(standing(sub({ trial_ends_at: new Date(now + 2 * DAY).toISOString() }), now).tone).toBe("warning");
    expect(standing(sub({ status: "past_due" }), now).tone).toBe("warning");
    expect(standing(sub({ status: "suspended" }), now)).toEqual({ tone: "error", text: expect.stringMatching(/suspended/) });
    expect(standing({ status: "active", trial_ends_at: null, paid_until: "2027-01-11T00:00:00Z" }, now).text).toMatch(/Paid until/);
  });
});

const openUpgrade: Invoice = {
  id: "inv-2",
  number: "INV-000002",
  kind: "upgrade",
  plan: "pro",
  currency: "BDT",
  interval: "month",
  period_start: "2026-12-11T00:00:00Z",
  period_end: "2027-01-01T00:00:00Z",
  subtotal: 140_000,
  vat_rate: 15,
  vat: 21_000,
  total: 161_000,
  status: "open",
  issued_at: "2026-12-11T00:00:00Z",
  due_at: "2026-12-11T00:00:00Z",
  paid_at: null,
  seller: { name: "Rtl Ltd", address: null, tax_id: null },
  buyer: { name: "Acme Ltd", address: null, tax_id: null, email: null },
};

function page(overrides: Partial<BillingPage> = {}): BillingPage {
  return {
    enabled: true,
    subscription: sub({ trial_ends_at: new Date(Date.now() + 10 * DAY).toISOString() }),
    tenant_status: "active",
    plan: plan("default", 100_000),
    usage: {
      plan: "default",
      rate_limit: null,
      messages: {
        day: { used: 3, limit: null, resets_at: "2026-12-12T00:00:00Z" },
        month: { used: 1200, limit: 10_000, resets_at: "2027-01-01T00:00:00Z" },
      },
      queue: { waiting: 0, limit: null },
      sessions: { used: 1, limit: 2 },
    },
    plans: [plan("default", 100_000, { current: true }), plan("pro", 300_000)],
    details: { name: null, address: null, tax_id: null, email: null },
    due: {
      plan: "default",
      currency: "BDT",
      interval: "month",
      subtotal: 100_000,
      vat: 15_000,
      total: 115_000,
      period_start: "2026-12-21T00:00:00Z",
      period_end: "2027-01-21T00:00:00Z",
    },
    vat_rate: 15,
    providers: [
      { id: "sslcommerz", currency: "BDT" },
      { id: "stripe", currency: "USD" },
    ],
    bank_transfer: "City Bank, account 123",
    invoices: [],
    payments: [],
    ...overrides,
  };
}

const withBilling = { ...acme, billing: { status: "trialing", trial_ends_at: null, paid_until: null } };

describe("the billing page", () => {
  it("shows what is due and sends the owner to the provider's checkout", async () => {
    const assign = vi.fn();
    vi.stubGlobal("location", { ...window.location, assign });
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ workspaces: [withBilling] }) },
      "GET /workspaces/w-acme": { body: withBilling },
      "GET /workspaces/w-acme/billing": { body: page() },
      "POST /workspaces/w-acme/billing/checkout": {
        status: 201,
        body: { payment_id: "p-1", url: "https://sandbox.sslcommerz.com/pay/1", invoice: openUpgrade },
      },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/billing");
    expect(await screen.findByRole("heading", { name: /The default plan/ })).toBeInTheDocument();
    expect(screen.getByText("BDT 1,150.00")).toBeInTheDocument();
    expect(screen.getByText(/To pay with Stripe, change the billing currency to USD/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Pay with SSLCommerz" }));
    await waitFor(() => expect(assign).toHaveBeenCalledWith("https://sandbox.sslcommerz.com/pay/1"));
    expect(calls.find((c) => c.path.endsWith("/checkout"))!.body).toEqual({ provider: "sslcommerz" });
    // The rail links to it for the owner.
    expect(screen.getByRole("link", { name: "Billing" })).toBeInTheDocument();
  });

  it("changes plan and pays an upgrade's invoice", async () => {
    let current = page({ subscription: sub({ status: "active", current_period_end: new Date(Date.now() + 20 * DAY).toISOString() }) });
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ workspaces: [withBilling] }) },
      "GET /workspaces/w-acme": { body: withBilling },
      "GET /workspaces/w-acme/billing": () => ({ body: current }),
      "POST /workspaces/w-acme/billing/plan": () => {
        current = { ...current, invoices: [openUpgrade] };
        return { body: { change: "upgrade", invoice: openUpgrade } };
      },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/billing");
    await user.click(await screen.findByRole("button", { name: "Upgrade now" }));
    expect(await screen.findByText(/Pay the difference above/)).toBeInTheDocument();
    expect(await screen.findByRole("heading", { name: "Pay for the pro plan" })).toBeInTheDocument();
    expect(screen.getAllByText("BDT 1,610.00").length).toBeGreaterThan(0);
    expect(calls.find((c) => c.path.endsWith("/plan"))!.body).toEqual({ plan: "pro", interval: "month" });
  });

  it("says what became of a payment after the provider sends the owner back", async () => {
    let asked = 0;
    fakeApi({
      "GET /me": { body: meBody({ workspaces: [withBilling] }) },
      "GET /workspaces/w-acme": { body: withBilling },
      "GET /workspaces/w-acme/billing": { body: page() },
      "GET /workspaces/w-acme/billing/payments/p-9": () => {
        asked += 1;
        return { body: { id: "p-9", status: asked > 1 ? "paid" : "pending" } };
      },
    });
    renderApp("/w/w-acme/billing?payment=p-9&result=success");
    expect(await screen.findByText("Waiting for the payment to be confirmed")).toBeInTheDocument();
    expect(await screen.findByText("Payment received", {}, { timeout: 4000 })).toBeInTheDocument();
  });

  it("is the owner's: an admin is told so", async () => {
    const admin = { ...withBilling, role: "admin" as const };
    fakeApi({
      "GET /me": { body: meBody({ workspaces: [admin] }) },
      "GET /workspaces/w-acme": { body: admin },
    });
    renderApp("/w/w-acme/billing");
    expect(await screen.findByText(/This page is for the owner of Acme Ltd/)).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Billing" })).not.toBeInTheDocument();
  });

  it("warns every member when sending is suspended", async () => {
    const suspended = { ...acme, role: "viewer" as const, billing: { status: "suspended", trial_ends_at: null, paid_until: null } };
    fakeApi({
      "GET /me": { body: meBody({ workspaces: [suspended] }) },
      "GET /workspaces/w-acme": { body: suspended },
      "GET /workspaces/w-acme/overview": apiError(503, "unavailable"),
    });
    renderApp("/w/w-acme");
    expect(await screen.findByText(/Sending is suspended until the payment is made/)).toBeInTheDocument();
    expect(screen.getByText(/owner can pay on its Billing page/)).toBeInTheDocument();
  });
});

describe("the pricing page", () => {
  it("shows the public plans in the chosen currency, without a login", async () => {
    fakeApi({
      "GET /pricing": {
        body: {
          plans: [
            plan("default", 100_000, { prices: [{ plan: "default", currency: "BDT", interval: "month", amount: 100_000 }, { plan: "default", currency: "USD", interval: "month", amount: 1_000 }] }),
            plan("pro", 300_000),
          ],
          trial_days: 14,
          trial_plan: "default",
          vat_rate: 15,
          currencies: ["BDT", "USD"],
        },
      },
    });
    const user = userEvent.setup();
    renderApp("/pricing");
    expect(await screen.findByText(/starts with 14 days free on the default plan/)).toBeInTheDocument();
    expect(screen.getByText("BDT 1,000.00")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Start 14 days free" })).toHaveAttribute("href", "/signup");
    await user.click(screen.getByRole("button", { name: "USD" }));
    expect(screen.getByText("USD 10.00")).toBeInTheDocument();
    expect(screen.getByText("Not offered")).toBeInTheDocument();
  });
});
