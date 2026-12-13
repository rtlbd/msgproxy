// The workspace's pages against a fake /app/v1: what each role sees, and what each action sends.

import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { MESSAGE_STATUSES, type ByStatus } from "../api/types";
import { acme, apiError, fakeApi, meBody } from "../test/http";
import { renderApp } from "../test/render";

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

const W = "/workspaces/w-acme";

function as(role: "owner" | "admin" | "developer" | "viewer") {
  const ws = { ...acme, role };
  return {
    "GET /me": { body: meBody({ workspaces: [ws], api_url: "https://api.example.com" }) },
    [`GET ${W}`]: { body: ws },
  };
}

function statuses(values: Partial<ByStatus>): ByStatus {
  return Object.fromEntries(MESSAGE_STATUSES.map((s) => [s, values[s] ?? 0])) as ByStatus;
}

const usage = {
  plan: "team",
  rate_limit: { requests_per_minute: 600, burst: 100 },
  messages: {
    day: { used: 120, limit: 1000, resets_at: "2026-12-12T00:00:00Z" },
    month: { used: 3400, limit: null, resets_at: "2027-01-01T00:00:00Z" },
  },
  queue: { waiting: 2, limit: 10000 },
  sessions: { used: 1, limit: 2 },
};

const number = {
  id: "s-1",
  node: "node-1",
  provider: "openwa",
  remote_id: "r1",
  pool: "default",
  name: null,
  phone: "8801700000001",
  status: "disconnected",
  quality: null,
  engine_loaded: false,
  eligible: false,
  score: 0,
  reasons: ["status_disconnected"],
  recovering: false,
  webhook_registered: false,
  self_service: true,
  consecutive_failures: 0,
  sent_last_minute: 0,
  sent_last_day: 12,
  cooldown_until: null,
  last_active_at: null,
  last_seen_at: null,
  last_success_at: null,
  explanations: [{ code: "status_disconnected", text: "Disconnected from WhatsApp" }],
  needs_attention: true,
};

function days() {
  return Array.from({ length: 30 }, (_, i) => {
    const d = new Date(Date.UTC(2026, 10, 12 + i)).toISOString().slice(0, 10);
    const by = statuses(i === 29 ? { delivered: 90, read: 25, failed: 2, queued: 3 } : { delivered: i });
    return { day: d, total: Object.values(by).reduce((a, b) => a + b, 0), by_status: by };
  });
}

const message = {
  id: "m-1",
  status: "delivered",
  to: "8801712345678",
  pool: "default",
  session: { id: "s-1", phone: "8801700000001" },
  attempts: 1,
  provider_message_id: null,
  error: null,
  idempotency_key: "order-1",
  template: null,
  created_at: "2026-12-11T09:00:00Z",
  updated_at: "2026-12-11T09:00:05Z",
  sent_at: "2026-12-11T09:00:01Z",
  expires_at: "2026-12-11T10:00:00Z",
};

describe("the overview", () => {
  it("leads with today's count and names the numbers that need attention", async () => {
    fakeApi({
      ...as("viewer"),
      [`GET ${W}/overview`]: {
        body: {
          today: { accepted: 120, by_status: statuses({ delivered: 90, read: 25, failed: 2, queued: 3 }) },
          month: { accepted: 3400, by_status: statuses({ delivered: 3000 }) },
          usage,
          numbers: { total: 1, ready: 0, attention: [number] },
          webhook: { state: "failing", url: "https://example.com/hook", consecutive_failures: 2, paused_until: null, last_error: "HTTP 500", last_success_at: null },
          chart: { from: "2026-11-12", to: "2026-12-11", days: days() },
          stats_updated_at: new Date().toISOString(),
          stats_interval_secs: 60,
        },
      },
    });
    renderApp("/w/w-acme");
    expect(await screen.findByRole("heading", { name: "Acme Ltd", level: 1 })).toBeInTheDocument();
    const today = await screen.findByRole("region", { name: "Today" });
    expect(within(today).getByText("120")).toBeInTheDocument();
    expect(within(today).getByText("115")).toBeInTheDocument(); // delivered or read
    expect(within(today).getByText("3")).toBeInTheDocument(); // on the way
    const attention = screen.getByRole("list", { name: "Numbers that need attention" });
    expect(within(attention).getByText("Disconnected from WhatsApp")).toBeInTheDocument();
    expect(screen.getByText(/Failing: the last request/)).toBeInTheDocument();
    expect(screen.getByText("Last error: HTTP 500")).toBeInTheDocument();
    // The chart has a legend and a table of every day.
    expect(screen.getByRole("list", { name: "Legend" })).toBeInTheDocument();
    expect(screen.getAllByRole("row")).toHaveLength(31);
    expect(screen.getByRole("meter", { name: "Messages today" })).toHaveAttribute("aria-valuenow", "120");
  });

  it("hides the developer pages from a viewer's rail", async () => {
    fakeApi({ ...as("viewer"), [`GET ${W}/overview`]: apiError(500, "internal") });
    renderApp("/w/w-acme");
    const rail = await screen.findByRole("navigation", { name: "Main" });
    expect(within(rail).getByRole("link", { name: "Messages" })).toBeInTheDocument();
    expect(within(rail).queryByRole("link", { name: "API keys" })).toBeNull();
    expect(within(rail).queryByRole("link", { name: "Send a test" })).toBeNull();
    expect(within(rail).queryByRole("link", { name: "Invitations" })).toBeNull();
  });
});

describe("messages", () => {
  it("filters the log through the address and links the export", async () => {
    const { calls } = fakeApi({
      ...as("viewer"),
      [`GET ${W}/sessions`]: { body: { sessions: [number], pools: ["default"], limit: { used: 1, limit: 2 }, can_manage: false } },
      [`GET ${W}/messages?limit=50`]: {
        body: { messages: [{ ...message, text_length: 57, text_preview: "Your one-time code i" }], next_before: "m-1" },
      },
      [`GET ${W}/messages?before=m-1&limit=50`]: { body: { messages: [], next_before: null } },
      [`GET ${W}/messages?status=failed&limit=50`]: { body: { messages: [], next_before: null } },
    });
    const user = userEvent.setup();
    const { router } = renderApp("/w/w-acme/messages");
    expect(await screen.findByText("Your one-time code i")).toBeInTheDocument();
    expect(screen.getByText("(57 characters)")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Show older messages" }));
    await waitFor(() => expect(calls.some((c) => c.path.includes("before=m-1"))).toBe(true));

    await user.selectOptions(screen.getByLabelText("Status"), "failed");
    await user.click(screen.getByRole("button", { name: "Show messages" }));
    expect(await screen.findByText("No message matches these filters")).toBeInTheDocument();
    expect(router.state.location.search).toBe("?status=failed");
    expect(screen.getByRole("link", { name: "Download as CSV" })).toHaveAttribute(
      "href",
      "/app/v1/workspaces/w-acme/messages/export?status=failed",
    );
  });

  it("shows a message's text to admins, its way and its events", async () => {
    fakeApi({
      ...as("admin"),
      [`GET ${W}/messages/m-1`]: {
        body: {
          message,
          text: "Your one-time code is 482913.",
          text_visible: true,
          text_length: 29,
          text_preview: "Your one-time code i",
          template: null,
          requested_session: null,
          pinned: false,
          next_attempt_at: "2026-12-11T09:00:00Z",
          queued_by: { type: "api_key", prefix: "mpk_4f6c1a2b" },
          attempts: [
            { session: { id: "s-1", phone: "8801700000001" }, started_at: "2026-12-11T09:00:00Z", finished_at: "2026-12-11T09:00:01Z", duration_ms: 812, outcome: "sent", http_status: 200, detail: null },
          ],
          timeline: [
            { status: "queued", at: "2026-12-11T09:00:00Z", note: null },
            { status: "sending", at: "2026-12-11T09:00:00Z", note: "attempt 1 through 8801700000001: sent" },
            { status: "sent", at: "2026-12-11T09:00:01Z", note: null },
            { status: "delivered", at: "2026-12-11T09:00:05Z", note: null },
          ],
          events: [
            {
              id: "e-1", type: "message.delivered", status: "failed", message_id: "m-1", attempts: 12, replays: 0,
              next_attempt_at: null, last_http_status: 500, last_error: "HTTP 500", delivered_at: null,
              created_at: "2026-12-11T09:00:05Z", updated_at: "2026-12-11T09:00:05Z",
              log: [{ attempt: 1, replay: 0, success: false, http_status: 500, error: null, started_at: "2026-12-11T09:00:05Z", finished_at: "2026-12-11T09:00:05Z", duration_ms: 40, response_excerpt: "oops" }],
            },
          ],
        },
      },
      [`POST ${W}/events/e-1/replay`]: { body: {} },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/messages/m-1");
    expect(await screen.findByText("Your one-time code is 482913.")).toBeInTheDocument();
    expect(screen.getByText("API key mpk_4f6c1a2b")).toBeInTheDocument();
    expect(screen.getByText("attempt 1 through 8801700000001: sent")).toBeInTheDocument();
    expect(screen.getByText("oops")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Send again" }));
    expect(await screen.findByText("Queued to be sent again.")).toBeInTheDocument();
  });

  it("sends a test message with its idempotency key and opens it", async () => {
    const { calls } = fakeApi({
      ...as("developer"),
      [`GET ${W}/sessions`]: { body: { sessions: [], pools: [], limit: { used: 0, limit: 0 }, can_manage: false } },
      [`POST ${W}/messages`]: (req) =>
        (req.body as { to: string }).to === "12" ? apiError(422, "invalid_recipient", "`to` is not a phone number") : { status: 202, body: { ...message, id: "m-9", status: "queued" } },
      [`GET ${W}/messages/m-9`]: apiError(500, "internal"),
    });
    const user = userEvent.setup();
    const { router } = renderApp("/w/w-acme/send");
    expect(await screen.findByLabelText("curl command")).toHaveTextContent("https://api.example.com/v1/messages");
    await user.type(screen.getByLabelText("To"), "12");
    await user.type(screen.getByLabelText("Text"), "Hello");
    await user.click(screen.getByRole("button", { name: "Send message" }));
    expect(await screen.findByText("`to` is not a phone number.")).toBeInTheDocument();
    await user.clear(screen.getByLabelText("To"));
    await user.type(screen.getByLabelText("To"), "+8801712345678");
    await user.type(screen.getByLabelText("Idempotency key (optional)"), "order-7");
    await user.click(screen.getByRole("button", { name: "Send message" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/w/w-acme/messages/m-9"));
    const sent = calls.filter((c) => c.method === "POST" && c.path === `${W}/messages`).pop()!;
    expect(sent.body).toEqual({ to: "+8801712345678", text: "Hello" });
    expect(sent.headers["idempotency-key"]).toBe("order-7");
  });
});

describe("API keys", () => {
  it("shows a new key once, and revokes after a confirmation", async () => {
    let list: unknown[] = [];
    const { calls } = fakeApi({
      ...as("developer"),
      [`GET ${W}/keys`]: () => ({ body: { keys: list } }),
      [`POST ${W}/keys`]: () => {
        const k = { id: "k-1", name: "Shop backend", prefix: "mpk_4f6c1a2b", created_at: "2026-12-11T09:00:00Z", created_by: { id: "u-ana", email: "ana@example.com" }, last_used_at: null };
        list = [k];
        return { status: 201, body: { ...k, key: "mpk_4f6c1a2b_secret" } };
      },
      [`DELETE ${W}/keys/k-1`]: () => {
        list = [];
        return { status: 204 };
      },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/keys");
    expect(await screen.findByText("No keys yet")).toBeInTheDocument();
    await user.type(screen.getByLabelText("Name"), "Shop backend");
    await user.click(screen.getByRole("button", { name: "Create key" }));
    expect(await screen.findByLabelText("New API key")).toHaveTextContent("mpk_4f6c1a2b_secret");
    expect(await screen.findByText("by ana@example.com")).toBeInTheDocument();
    expect(screen.getByText("Never")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "I have stored it" }));
    expect(screen.queryByText("mpk_4f6c1a2b_secret")).toBeNull();

    await user.click(screen.getByRole("button", { name: "Revoke" }));
    await user.click(await screen.findByRole("button", { name: "Revoke key" }));
    expect(await screen.findByText("No keys yet")).toBeInTheDocument();
    expect(calls.some((c) => c.method === "DELETE" && c.path === `${W}/keys/k-1`)).toBe(true);
  });

  it("is not for viewers, and asks nothing", async () => {
    const { calls } = fakeApi(as("viewer"));
    renderApp("/w/w-acme/keys");
    expect(await screen.findByText(/This page is for developers, admins and the owner/)).toBeInTheDocument();
    expect(calls.some((c) => c.path.endsWith("/keys"))).toBe(false);
  });
});

describe("the webhook", () => {
  it("sets the endpoint, shows its secret once and sends a test event", async () => {
    let endpoint: Record<string, unknown> | null = null;
    const { calls } = fakeApi({
      ...as("developer"),
      [`GET ${W}/webhook`]: () => ({ body: { endpoint, state: endpoint ? "healthy" : "none", event_types: ["message.sent", "message.received"] } }),
      [`PUT ${W}/webhook`]: (req) => {
        endpoint = { ...(req.body as object), consecutive_failures: 0, paused_until: null, last_success_at: null, last_failure_at: null, last_error: null, created_at: "2026-12-11T09:00:00Z", updated_at: "2026-12-11T09:00:00Z" };
        return { status: 201, body: { ...endpoint, secret: "whsec_new" } };
      },
      [`POST ${W}/webhook/test`]: { body: { success: false, http_status: 401, error: null, response_excerpt: "bad signature", duration_ms: 31, event_id: "e-t" } },
      [`GET ${W}/webhook/deliveries`]: { body: { deliveries: [], next_before: null } },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/webhook");
    await user.type(await screen.findByLabelText("URL"), "https://example.com/hook");
    await user.click(screen.getByRole("button", { name: "Set endpoint" }));
    expect(await screen.findByLabelText("Signing secret")).toHaveTextContent("whsec_new");
    expect(calls.find((c) => c.method === "PUT")!.body).toEqual({ url: "https://example.com/hook", events: [], enabled: true });
    await user.click(await screen.findByRole("button", { name: "Send test event" }));
    expect(await screen.findByText("bad signature")).toBeInTheDocument();
    expect(screen.getByText("The endpoint did not accept it")).toBeInTheDocument();
  });
});

describe("numbers", () => {
  it("lets an admin add one and link it by QR code or pairing code", async () => {
    let added = false;
    const fresh = { ...number, id: "s-2", phone: null, status: "qr_ready", explanations: [{ code: "status_qr_ready", text: "Waiting to be linked: scan the QR code" }] };
    const { calls } = fakeApi({
      ...as("admin"),
      [`GET ${W}/sessions`]: () => ({
        body: { sessions: added ? [number, fresh] : [number], pools: ["default"], limit: { used: added ? 2 : 1, limit: 2 }, can_manage: true },
      }),
      [`POST ${W}/sessions`]: () => {
        added = true;
        return { status: 201, body: fresh };
      },
      [`GET ${W}/sessions/s-2`]: { body: fresh },
      [`GET ${W}/sessions/s-2/qr`]: { body: { qr_code: "data:image/png;base64,QUJD", status: "qr_ready" } },
      [`POST ${W}/sessions/s-2/pairing-code`]: { body: { pairing_code: "ABCD1234", status: "qr_ready" } },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/numbers");
    expect(await screen.findByText("Disconnected from WhatsApp")).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Add a number" }));
    expect(await screen.findByAltText("QR code to link the number")).toHaveAttribute("src", "data:image/png;base64,QUJD");
    await user.type(screen.getByLabelText("Phone number"), "+8801712345678");
    await user.click(screen.getByRole("button", { name: "Get a pairing code" }));
    expect(await screen.findByText("ABCD1234")).toBeInTheDocument();
    expect(calls.find((c) => c.path.endsWith("/pairing-code"))!.body).toEqual({ phone: "+8801712345678" });
    // The plan's two numbers are used: no more.
    await waitFor(() => expect(screen.getByRole("button", { name: "Add a number" })).toBeDisabled());
  });

  it("shows a viewer the numbers without any change", async () => {
    fakeApi({
      ...as("viewer"),
      [`GET ${W}/sessions`]: { body: { sessions: [{ ...number, self_service: false }], pools: ["default"], limit: { used: 0, limit: 2 }, can_manage: false } },
    });
    renderApp("/w/w-acme/numbers");
    expect(await screen.findByText("+8801700000001")).toBeInTheDocument();
    expect(screen.getByText("Managed by the operator of this service.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add a number" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Delete" })).toBeNull();
  });
});

describe("inbound and the audit log", () => {
  it("says inbound messages need an endpoint that takes them", async () => {
    fakeApi({
      ...as("developer"),
      [`GET ${W}/inbound`]: { body: { messages: [], next_before: null, receiving: false } },
    });
    renderApp("/w/w-acme/inbound");
    expect(await screen.findByText("Inbound messages are not being kept")).toBeInTheDocument();
    expect(screen.getByRole("link", { name: "Set a webhook endpoint" })).toHaveAttribute("href", "/w/w-acme/webhook");
  });

  it("filters the audit log by who did it", async () => {
    const { calls } = fakeApi({
      ...as("developer"),
      [`GET ${W}/audit-logs`]: { body: { records: [], next_before: null } },
      [`GET ${W}/audit-logs?actor_type=user`]: {
        body: {
          records: [{ id: 3, at: "2026-12-11T09:00:00Z", actor: { type: "user", id: "u-ana", name: "ana@example.com" }, action: "key.create", target: { type: "api_key", id: "k-1" }, detail: { name: "Shop", prefix: "mpk_4f6c1a2b" }, ip: null, request_id: null }],
          next_before: null,
        },
      },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/audit");
    expect(await screen.findByText("No records match")).toBeInTheDocument();
    await user.selectOptions(screen.getByLabelText("Done by"), "user");
    await user.click(screen.getByRole("button", { name: "Show records" }));
    expect(await screen.findByText("key.create")).toBeInTheDocument();
    expect(screen.getByText("name: Shop, prefix: mpk_4f6c1a2b")).toBeInTheDocument();
    expect(calls.some((c) => c.path === `${W}/audit-logs?actor_type=user`)).toBe(true);
  });
});
