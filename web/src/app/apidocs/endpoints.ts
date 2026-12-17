// What the API docs say about each /v1 route: a short account, its fields and an example,
// taken from docs/api.md (the full reference). apidocs.test.ts checks that every route
// docs/api.md documents for clients is here.

import type { Json, Method, Request } from "./examples";

/** What a workspace's examples are filled in with. */
export interface DocsContext {
  /** A number of the workspace (a session id), or a made-up one. */
  sessionId: string;
  /** A pool of the workspace other than default, if it has one. */
  pool: string | null;
  /** The workspace's webhook URL, if one is set. */
  webhookUrl: string | null;
}

export interface Param {
  name: string;
  type: string;
  description: string;
}

export interface Endpoint {
  /** The anchor on the page. */
  id: string;
  method: Method;
  /** As docs/api.md writes it, e.g. /v1/messages/{id}. */
  path: string;
  title: string;
  summary: string;
  /** Body fields, or query parameters for a GET. */
  params?: Param[];
  paramsAre?: "body" | "query";
  request: (c: DocsContext) => Request;
  /** The answer: its status line and an example body. */
  response: { status: string; body?: Json };
  /** The errors worth handling, as `status code`. */
  errors?: string[];
  /** Only for workspaces whose plan lets them add numbers. */
  selfService?: boolean;
}

export interface Section {
  id: string;
  title: string;
  intro: string;
  endpoints: Endpoint[];
}

const MESSAGE_ID = "1a41a96c-dbf3-4b85-8757-2a0524deae03";
const EVENT_ID = "5f0c8e0e-4a36-4a52-9d0a-0d3a6a1b7f10";
export const EXAMPLE_SESSION_ID = "96082fc6-af35-476a-90db-74b977eb66d3";

const message = (over: Record<string, Json> = {}): Json => ({
  id: MESSAGE_ID,
  status: "queued",
  to: "8801712345678",
  pool: "default",
  session: null,
  attempts: 0,
  provider_message_id: null,
  error: null,
  idempotency_key: "order-1042-confirmation",
  template: null,
  created_at: "2026-11-28T10:00:00.123Z",
  updated_at: "2026-11-28T10:00:00.123Z",
  sent_at: null,
  expires_at: "2026-11-28T11:00:00.123Z",
  ...over,
});

const session = (c: DocsContext): Json => ({
  id: c.sessionId,
  node: "node-1",
  provider: "openwa",
  pool: c.pool ?? "default",
  name: "sales-01",
  phone: "8801712345678",
  status: "ready",
  quality: null,
  eligible: true,
  score: 97,
  reasons: [],
  self_service: true,
  webhook_registered: true,
  sent_last_minute: 2,
  sent_last_day: 113,
  last_seen_at: "2026-11-28T10:00:02.511Z",
});

const endpointView = (url: string, secret: boolean): Json => ({
  url,
  events: [],
  enabled: true,
  consecutive_failures: 0,
  paused_until: null,
  last_success_at: null,
  last_failure_at: null,
  last_error: null,
  created_at: "2026-11-28T10:00:00.123Z",
  updated_at: "2026-11-28T10:00:00.123Z",
  ...(secret ? { secret: "whsec_4f6c…" } : {}),
});

const event: Json = {
  id: EVENT_ID,
  type: "message.sent",
  status: "failed",
  message_id: MESSAGE_ID,
  attempts: 12,
  replays: 0,
  next_attempt_at: null,
  last_http_status: 503,
  last_error: "HTTP 503",
  delivered_at: null,
  created_at: "2026-11-28T10:00:00.123Z",
  updated_at: "2026-11-28T15:07:12.456Z",
};

const hookUrl = (c: DocsContext) => c.webhookUrl ?? "https://example.com/hooks/msgproxy";

export const SECTIONS: Section[] = [
  {
    id: "messages",
    title: "Messages",
    intro:
      "Queue a message and follow it. msgproxy chooses the number to send it from, unless you name one.",
    endpoints: [
      {
        id: "send-message",
        method: "POST",
        path: "/v1/messages",
        title: "Send a text",
        summary:
          "Queues a text message. Send an Idempotency-Key with every message: retrying with the same key and the same request returns the first message instead of sending a second one.",
        paramsAre: "body",
        params: [
          { name: "to", type: "string, required", description: "Phone number in international format, 8–15 digits. +, spaces, -, ., ( and ) are ignored." },
          { name: "text", type: "string", description: "1–4096 characters. Exactly one of text and template." },
          { name: "template", type: "object", description: "A message template of the official API instead of a text (below)." },
          { name: "session", type: "uuid", description: "Send only through this number (an id from GET /v1/sessions). It never moves to another number." },
          { name: "pool", type: "string", description: "Choose among the numbers in this pool. Default default. Not with session." },
          { name: "ttl_seconds", type: "integer", description: "Give up after this long: 30–43200. Default 3600." },
          { name: "Idempotency-Key", type: "header", description: "1–255 printable characters. Same key, same request: the same message, with 200 and Idempotent-Replayed: true." },
        ],
        request: () => ({
          method: "POST",
          path: "/v1/messages",
          headers: [["Idempotency-Key", "order-1042-confirmation"]],
          body: { to: "+8801712345678", text: "আপনার অর্ডার #1042 নিশ্চিত হয়েছে।" },
        }),
        response: { status: "202 Accepted", body: message() },
        errors: [
          "422 invalid_recipient",
          "422 invalid_text",
          "422 idempotency_key_reused",
          "429 rate_limited",
          "429 quota_exceeded",
          "429 queue_full",
        ],
      },
      {
        id: "send-template",
        method: "POST",
        path: "/v1/messages",
        title: "Send a template",
        summary:
          "A template approved for your WhatsApp Business Account at Meta, sent through a number of the official API. Needed to write first, or after 24 hours without a message from the recipient. components are passed to Meta unchanged.",
        paramsAre: "body",
        params: [
          { name: "template.name", type: "string, required", description: "The template's name: letters, digits and _." },
          { name: "template.language", type: "string, required", description: "The language it was created in: en, en_US, bn, …" },
          { name: "template.components", type: "array", description: "Its parameters, in the Cloud API's own form. A template without parameters needs none." },
        ],
        request: (c) => ({
          method: "POST",
          path: "/v1/messages",
          headers: [["Idempotency-Key", "order-1042-update"]],
          body: {
            to: "+8801712345678",
            ...(c.pool ? { pool: c.pool } : {}),
            template: {
              name: "order_update",
              language: "en_US",
              components: [{ type: "body", parameters: [{ type: "text", text: "A-17" }] }],
            },
          },
        }),
        response: { status: "202 Accepted", body: message({ template: "order_update", idempotency_key: "order-1042-update" }) },
        errors: ["422 template_not_supported", "422 invalid_template"],
      },
      {
        id: "get-message",
        method: "GET",
        path: "/v1/messages/{id}",
        title: "Get a message",
        summary:
          "The message as it is now. status goes queued → sending → sent → delivered → read, or ends failed or unknown. unknown means it may have been sent: check the chat before sending it again with a new key.",
        request: () => ({ method: "GET", path: `/v1/messages/${MESSAGE_ID}` }),
        response: {
          status: "200 OK",
          body: message({ status: "delivered", session: { id: EXAMPLE_SESSION_ID, phone: "8801700000001" }, attempts: 1, provider_message_id: "true_8801712345678@c.us_3EB0A1B2C3", sent_at: "2026-11-28T10:00:01.400Z" }),
        },
        errors: ["404 not_found"],
      },
    ],
  },
  {
    id: "numbers",
    title: "Numbers",
    intro:
      "The WhatsApp numbers (sessions) the workspace sends through, with their health. When the plan allows it, a workspace can also add numbers itself: create one, link a phone with the QR code or a pairing code, and send.",
    endpoints: [
      {
        id: "list-sessions",
        method: "GET",
        path: "/v1/sessions",
        title: "List numbers",
        summary:
          "Every number of the workspace, every pool. eligible says whether it can send right now; reasons says why not.",
        request: () => ({ method: "GET", path: "/v1/sessions" }),
        response: { status: "200 OK", body: { sessions: [] } },
      },
      {
        id: "get-session",
        method: "GET",
        path: "/v1/sessions/{id}",
        title: "Get a number",
        summary: "One number, in the same shape as in the list.",
        request: (c) => ({ method: "GET", path: `/v1/sessions/${c.sessionId}` }),
        response: { status: "200 OK", body: null },
        errors: ["404 not_found"],
      },
      {
        id: "create-session",
        method: "POST",
        path: "/v1/sessions",
        title: "Add a number",
        summary:
          "Creates a number on a gateway node and starts it, ready to be linked to a phone. If the request is cut off, look at GET /v1/sessions before asking again: it may be there.",
        selfService: true,
        paramsAre: "body",
        params: [{ name: "pool", type: "string", description: "The pool it sends for. Default default." }],
        request: (c) => ({ method: "POST", path: "/v1/sessions", body: { pool: c.pool ?? "default" } }),
        response: { status: "201 Created", body: null },
        errors: ["429 session_limit", "503 no_node_available", "503 node_unavailable"],
      },
      {
        id: "session-qr",
        method: "GET",
        path: "/v1/sessions/{id}/qr",
        title: "Get the QR code",
        summary:
          "A PNG in a data: URL, for an <img src>. On the phone: WhatsApp → Linked devices → Link a device. WhatsApp replaces the code about every 20 seconds: fetch it again until the number is ready.",
        selfService: true,
        request: (c) => ({ method: "GET", path: `/v1/sessions/${c.sessionId}/qr` }),
        response: { status: "200 OK", body: { qr_code: "data:image/png;base64,iVBORw0KGgo…", status: "qr_ready" } },
        errors: ["409 qr_not_available", "403 not_self_service"],
      },
      {
        id: "session-pairing-code",
        method: "POST",
        path: "/v1/sessions/{id}/pairing-code",
        title: "Get a pairing code",
        summary:
          "Linking without a camera: on the phone, Link a device → Link with phone number instead, and type the code. Only for a number that is not linked to another gateway session.",
        selfService: true,
        paramsAre: "body",
        params: [{ name: "phone", type: "string, required", description: "The number of the phone being linked." }],
        request: (c) => ({ method: "POST", path: `/v1/sessions/${c.sessionId}/pairing-code`, body: { phone: "+8801712345678" } }),
        response: { status: "200 OK", body: { pairing_code: "ABCD1234", status: "qr_ready" } },
        errors: ["409 pairing_not_available", "422 invalid_phone"],
      },
      {
        id: "session-start",
        method: "POST",
        path: "/v1/sessions/{id}/start",
        title: "Start a number again",
        summary: "For a fresh QR code after one was not scanned in time, or after the number stopped.",
        selfService: true,
        request: (c) => ({ method: "POST", path: `/v1/sessions/${c.sessionId}/start` }),
        response: { status: "200 OK", body: null },
        errors: ["409 session_not_startable"],
      },
      {
        id: "session-delete",
        method: "DELETE",
        path: "/v1/sessions/{id}",
        title: "Delete a number",
        summary:
          "Deletes it on its node, which unlinks the phone. Messages waiting for exactly this number end failed at their deadline.",
        selfService: true,
        request: (c) => ({ method: "DELETE", path: `/v1/sessions/${c.sessionId}` }),
        response: { status: "204 No Content" },
        errors: ["409 session_busy", "503 node_unavailable"],
      },
    ],
  },
  {
    id: "usage",
    title: "Usage",
    intro: "The workspace's plan and where it stands against it. limit null means no limit.",
    endpoints: [
      {
        id: "get-usage",
        method: "GET",
        path: "/v1/usage",
        title: "Get usage",
        summary: "Messages accepted today and this month (UTC), messages waiting, numbers, and the request rate.",
        request: () => ({ method: "GET", path: "/v1/usage" }),
        response: {
          status: "200 OK",
          body: {
            plan: "pro",
            rate_limit: { requests_per_minute: 600, burst: 60 },
            messages: {
              day: { used: 113, limit: 5000, resets_at: "2026-11-29T00:00:00Z" },
              month: { used: 8214, limit: 100000, resets_at: "2026-12-01T00:00:00Z" },
            },
            queue: { waiting: 4, limit: 10000 },
            sessions: { used: 2, limit: 5 },
          },
        },
      },
    ],
  },
  {
    id: "webhook",
    title: "Webhook",
    intro:
      "msgproxy calls your endpoint when a message is sent, delivered, read, failed or unknown, and when someone writes to one of your numbers. A workspace has one endpoint. Answer 2xx within 10 seconds; anything else is retried for about five hours.",
    endpoints: [
      {
        id: "put-webhook",
        method: "PUT",
        path: "/v1/webhook",
        title: "Set the endpoint",
        summary:
          "Creates or changes it. The first time, the answer carries the signing secret (whsec_…): store it, it is not shown again.",
        paramsAre: "body",
        params: [
          { name: "url", type: "string, required", description: "https://, a public address, at most 2048 characters." },
          { name: "events", type: "array of strings", description: "Event types to send: message.sent, message.delivered, message.read, message.failed, message.unknown, message.received. Empty: all." },
          { name: "enabled", type: "boolean", description: "Default true. false keeps the endpoint but sends nothing." },
        ],
        request: (c) => ({ method: "PUT", path: "/v1/webhook", body: { url: hookUrl(c), events: [] } }),
        response: { status: "201 Created (200 OK on a change, without the secret)", body: null },
        errors: ["422 invalid_url", "422 invalid_events"],
      },
      {
        id: "get-webhook",
        method: "GET",
        path: "/v1/webhook",
        title: "Get the endpoint",
        summary: "The endpoint and its health, without the secret.",
        request: () => ({ method: "GET", path: "/v1/webhook" }),
        response: { status: "200 OK", body: null },
        errors: ["404 not_found"],
      },
      {
        id: "rotate-webhook-secret",
        method: "POST",
        path: "/v1/webhook/secret",
        title: "Replace the secret",
        summary: "A new signing secret, in this answer only. Deliveries from now on are signed with it.",
        request: () => ({ method: "POST", path: "/v1/webhook/secret" }),
        response: { status: "200 OK", body: null },
      },
      {
        id: "delete-webhook",
        method: "DELETE",
        path: "/v1/webhook",
        title: "Remove the endpoint",
        summary: "Events still waiting are kept as skipped, and can be replayed to a later endpoint.",
        request: () => ({ method: "DELETE", path: "/v1/webhook" }),
        response: { status: "204 No Content" },
      },
    ],
  },
  {
    id: "events",
    title: "Events and replay",
    intro:
      "Every event is stored for 30 days, delivered or not, so nothing is lost while your endpoint is down. Replay sends events again with the same X-Msgproxy-Event-Id.",
    endpoints: [
      {
        id: "list-events",
        method: "GET",
        path: "/v1/events",
        title: "List events",
        summary: "Newest first.",
        paramsAre: "query",
        params: [
          { name: "status", type: "string", description: "pending, delivering, delivered, failed or skipped." },
          { name: "type", type: "string", description: "An event type, e.g. message.failed." },
          { name: "message_id", type: "uuid", description: "One message's events." },
          { name: "limit", type: "integer", description: "1–100, default 50." },
          { name: "before", type: "string", description: "The next_before of the previous page." },
        ],
        request: () => ({ method: "GET", path: "/v1/events?status=failed&limit=20" }),
        response: { status: "200 OK", body: { events: [event], next_before: null } },
      },
      {
        id: "get-event",
        method: "GET",
        path: "/v1/events/{id}",
        title: "Get an event",
        summary: "One event, with the payload that is sent and the log of every delivery attempt.",
        request: () => ({ method: "GET", path: `/v1/events/${EVENT_ID}` }),
        response: { status: "200 OK", body: null },
        errors: ["404 not_found"],
      },
      {
        id: "replay-event",
        method: "POST",
        path: "/v1/events/{id}/replay",
        title: "Replay an event",
        summary: "Sends one event again now, with a fresh set of attempts, whatever its status.",
        request: () => ({ method: "POST", path: `/v1/events/${EVENT_ID}/replay` }),
        response: { status: "200 OK", body: { ...(event as Record<string, Json>), status: "pending", replays: 1 } },
        errors: ["409 event_in_delivery", "409 webhook_not_configured", "409 webhook_disabled"],
      },
      {
        id: "replay-events",
        method: "POST",
        path: "/v1/events/replay",
        title: "Replay many events",
        summary:
          "Oldest first, up to 1000 a call. Default: the events your endpoint never got (failed and skipped). more: true means call again with the same body and \"after\": next_after.",
        paramsAre: "body",
        params: [
          { name: "statuses", type: "array", description: "Any of failed, skipped, delivered, pending. Default [\"failed\", \"skipped\"]." },
          { name: "type", type: "string", description: "Only this event type." },
          { name: "message_id", type: "uuid", description: "Only this message's events." },
          { name: "since, until", type: "RFC 3339", description: "Only events created in this range." },
          { name: "limit", type: "integer", description: "1–1000, default 1000." },
          { name: "after", type: "uuid", description: "Continue after this event: next_after of the previous call." },
        ],
        request: () => ({ method: "POST", path: "/v1/events/replay", body: { since: "2026-11-28T09:00:00Z" } }),
        response: { status: "200 OK", body: { replayed: 412, more: false, next_after: null } },
        errors: ["422 invalid_statuses", "422 invalid_range"],
      },
    ],
  },
  {
    id: "audit",
    title: "Audit log",
    intro:
      "What was done with the workspace, by whom, when and from where. Message texts, keys and secrets are never in it.",
    endpoints: [
      {
        id: "audit-logs",
        method: "GET",
        path: "/v1/audit-logs",
        title: "List audit records",
        summary: "Newest first.",
        paramsAre: "query",
        params: [
          { name: "action", type: "string", description: "Only this action, e.g. message.create or key.create." },
          { name: "limit", type: "integer", description: "1–100, default 50." },
          { name: "before", type: "string", description: "The next_before of the previous page." },
        ],
        request: () => ({ method: "GET", path: "/v1/audit-logs?limit=20" }),
        response: {
          status: "200 OK",
          body: {
            records: [
              {
                id: 4211,
                at: "2026-11-28T10:00:00.123Z",
                actor: { type: "api_key", id: "0d0c…", name: "mpk_4f6c1a2b" },
                action: "message.create",
                target: { type: "message", id: MESSAGE_ID },
                detail: { to: "8801712345678", pool: "default", session: null, idempotency_key: "order-1042" },
                ip: "203.0.113.50",
                request_id: "req-42",
              },
            ],
            next_before: null,
          },
        },
      },
    ],
  },
];

/** Fills in the answers that depend on the workspace (a number, the webhook URL). */
export function responseBody(e: Endpoint, c: DocsContext): Json | undefined {
  switch (e.id) {
    case "list-sessions":
      return { sessions: [session(c)] };
    case "get-session":
    case "session-start":
      return session(c);
    case "create-session":
      return { ...(session(c) as Record<string, Json>), phone: null, status: "qr_ready", eligible: false, score: 0, reasons: ["status_qr_ready"] };
    case "put-webhook":
    case "rotate-webhook-secret":
      return endpointView(hookUrl(c), true);
    case "get-webhook":
      return endpointView(hookUrl(c), false);
    case "get-event":
      return {
        ...(event as Record<string, Json>),
        payload: { id: EVENT_ID, type: "message.sent", created_at: "2026-11-28T10:00:00.123Z", data: { message: message({ status: "sent" }) } },
        deliveries: [
          { attempt: 1, replay: 0, success: false, http_status: 503, error: "HTTP 503", started_at: "2026-11-28T10:00:00.200Z", finished_at: "2026-11-28T10:00:00.410Z" },
        ],
      };
    default:
      return e.response.body;
  }
}

/** The payload of one delivery to your endpoint, for the webhook section. */
export const DELIVERY_EXAMPLE = `POST <your url>
Content-Type: application/json
X-Msgproxy-Event-Id: ${EVENT_ID}
X-Msgproxy-Event-Type: message.delivered
X-Msgproxy-Delivery-Attempt: 1
X-Msgproxy-Timestamp: 1764324000
X-Msgproxy-Signature: sha256=3f1c…

${JSON.stringify(
  {
    id: EVENT_ID,
    type: "message.delivered",
    created_at: "2026-11-28T10:00:03.000Z",
    data: { message: message({ status: "delivered" }) },
  },
  null,
  2,
)}`;

export const INBOUND_EXAMPLE = JSON.stringify(
  {
    id: "0f4d2a0e-6d0b-4d1c-9b7e-3c1f5a2b9e10",
    type: "message.received",
    created_at: "2026-11-28T10:00:01.250Z",
    data: {
      session: { id: EXAMPLE_SESSION_ID, phone: "8801700000001" },
      message: {
        id: "false_8801712345678@c.us_3EB0A1B2C3",
        from: "8801712345678",
        chat_id: "8801712345678@c.us",
        sender_name: "Karim",
        type: "chat",
        text: "Is my order ready?",
        sent_at: "2026-11-28T10:00:00Z",
        forwarded: false,
        media: null,
        quoted: null,
      },
    },
  },
  null,
  2,
);

/** Errors every route can answer, for the reference at the end. */
export const COMMON_ERRORS: [string, string][] = [
  ["401 unauthorized", "No valid API key: missing, malformed, unknown or revoked."],
  ["402 payment_required", "The workspace is suspended: new messages are refused until it is paid for."],
  ["404 not_found", "Unknown message, event or number, or one of another workspace."],
  ["413 payload_too_large", "A request body over 64 KiB."],
  ["422 invalid_body", "Not JSON, a missing field, or an unknown field."],
  ["429 rate_limited", "More requests than the plan's rate. Wait Retry-After seconds."],
  ["429 quota_exceeded", "The plan's daily or monthly message quota is used up. Retry-After says until when."],
  ["429 queue_full", "Too many of the workspace's messages are waiting. Send again when some have gone out."],
  ["500 internal", "Logged on the server. Retry with the same Idempotency-Key."],
];
