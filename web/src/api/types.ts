// The shapes of /app/v1 (docs/app-api.md).

export type Role = "owner" | "admin" | "developer" | "viewer";

export interface User {
  id: string;
  email: string;
  name: string;
  email_verified: boolean;
  two_factor_enabled: boolean;
}

export interface Workspace {
  id: string;
  /** The slug: the tenant's name in the CLI. */
  name: string;
  display_name: string;
  plan: string;
  /** The caller's role in it. */
  role: Role;
  created_at: string;
  /** Its subscription, when billing is on and the workspace is billed; null otherwise. */
  billing?: WorkspaceBilling | null;
  /** `deleting`: its owner asked to delete it; it sends nothing until that is cancelled. */
  status?: WorkspaceStatus;
  /** While it is being deleted: when its data goes. */
  purge_at?: string | null;
}

export type WorkspaceStatus = "active" | "suspended" | "deleting";

/** An export of a workspace's messages, events and audit log (docs/app-api.md#data). */
export interface DataExport {
  id: string;
  status: "queued" | "running" | "ready" | "failed" | "expired";
  /** The e-mail address of the person who asked for it. */
  requested_by: string | null;
  created_at: string;
  started_at: string | null;
  finished_at: string | null;
  /** Until when it can be downloaded. */
  expires_at: string | null;
  size_bytes: number | null;
  counts: { messages?: number; events?: number; audit?: number; truncated?: boolean };
  attempts: number;
  error: string | null;
  downloads: number;
}

export interface WorkspaceDeletion {
  tenant_id: string;
  requested_at: string;
  requested_by: { type: string; id: string | null; name: string | null };
  /** When the data goes; until then the deletion can be cancelled. */
  purge_at: string;
  /** The purge has begun: it can no longer be cancelled. */
  purging: boolean;
  status_before: "active" | "suspended";
}

export interface DataPage {
  workspace: { id: string; name: string; status: WorkspaceStatus };
  /** Days message texts are kept on the plan; null: kept as long as the workspace is. */
  retention_days: number | null;
  exports: DataExport[];
  export_link_hours: number;
  deletion: WorkspaceDeletion | null;
  deletion_grace_days: number;
  role: Role;
}

export interface DeletionStarted {
  deletion: WorkspaceDeletion;
  numbers_deleted: number;
  numbers_unassigned: number;
}

export type BillingStatus = "trialing" | "active" | "past_due" | "suspended" | "cancelled";

export interface WorkspaceBilling {
  status: BillingStatus;
  trial_ends_at: string | null;
  paid_until: string | null;
}

export interface Me {
  user: User;
  csrf_token: string;
  /** Present while two-factor login is on. */
  recovery_codes_left: number | null;
  workspaces: Workspace[];
  /** Where programs reach /v1 (`app.api_url`); null: the dashboard's own origin. */
  api_url?: string | null;
}

export interface Member {
  user_id: string;
  email: string;
  name: string;
  role: Role;
  joined_at: string;
}

export interface Invitation {
  id: string;
  email: string;
  role: Exclude<Role, "owner">;
  invited_by: string | null;
  created_at: string;
  expires_at: string;
}

export type LoginResult =
  | { kind: "logged_in"; user: User; csrf_token: string }
  | { kind: "two_factor"; challenge: string; expires_in: number };

export interface TwoFactorSetup {
  secret: string;
  otpauth_uri: string;
  digits: number;
  period: number;
}

// ---- a workspace's pages (docs/app-api.md#workspace-pages) ------------------------------------

export const MESSAGE_STATUSES = [
  "queued",
  "sending",
  "sent",
  "delivered",
  "read",
  "failed",
  "unknown",
] as const;
export type MessageStatus = (typeof MESSAGE_STATUSES)[number];
export type ByStatus = Record<MessageStatus, number>;

export interface Explanation {
  code: string;
  text: string;
}

export interface NumberView {
  id: string;
  node: string;
  provider: string | null;
  remote_id: string;
  pool: string;
  name: string | null;
  phone: string | null;
  status: string;
  quality: string | null;
  engine_loaded: boolean;
  eligible: boolean;
  score: number;
  reasons: string[];
  recovering: boolean;
  webhook_registered: boolean;
  self_service: boolean;
  consecutive_failures: number;
  sent_last_minute: number;
  sent_last_day: number;
  cooldown_until: string | null;
  last_active_at: string | null;
  last_seen_at: string | null;
  last_success_at: string | null;
  explanations: Explanation[];
  needs_attention: boolean;
}

export interface Numbers {
  sessions: NumberView[];
  pools: string[];
  limit: { used: number; limit: number | null };
  can_manage: boolean;
}

export interface Quota {
  used: number;
  limit: number | null;
  resets_at: string;
}

export interface Usage {
  plan: string;
  rate_limit: { requests_per_minute: number; burst: number } | null;
  messages: { day: Quota; month: Quota };
  queue: { waiting: number; limit: number | null };
  sessions: { used: number; limit: number | null };
}

export type EndpointState = "none" | "disabled" | "paused" | "failing" | "healthy";

export interface ChartDay {
  day: string;
  total: number;
  by_status: ByStatus;
}

export interface Overview {
  today: { accepted: number; by_status: ByStatus };
  month: { accepted: number; by_status: ByStatus };
  usage: Usage;
  numbers: { total: number; ready: number; attention: NumberView[] };
  webhook: {
    state: EndpointState;
    url: string | null;
    consecutive_failures: number | null;
    paused_until: string | null;
    last_error: string | null;
    last_success_at: string | null;
  };
  chart: { from: string; to: string; days: ChartDay[] };
  stats_updated_at: string | null;
  stats_interval_secs: number;
}

export interface Message {
  id: string;
  status: MessageStatus;
  to: string;
  pool: string;
  session: { id: string; phone: string | null } | null;
  attempts: number;
  provider_message_id: string | null;
  error: string | null;
  idempotency_key: string | null;
  template: string | null;
  created_at: string;
  updated_at: string;
  sent_at: string | null;
  expires_at: string;
}

export interface MessageListItem extends Message {
  text_length: number;
  text_preview: string;
}

export interface MessagePage {
  messages: MessageListItem[];
  next_before: string | null;
}

export interface MessageFilters {
  recipient?: string;
  status?: string;
  session?: string;
  since?: string;
  until?: string;
  idempotency_key?: string;
  id?: string;
}

export interface Delivery {
  attempt: number;
  replay: number;
  success: boolean;
  http_status: number | null;
  error: string | null;
  started_at: string;
  finished_at: string;
  duration_ms: number;
  response_excerpt: string | null;
}

export interface WorkspaceEvent {
  id: string;
  type: string;
  status: string;
  message_id: string | null;
  attempts: number;
  replays: number;
  next_attempt_at: string | null;
  last_http_status: number | null;
  last_error: string | null;
  delivered_at: string | null;
  created_at: string;
  updated_at: string;
  payload?: unknown;
  log?: Delivery[];
}

export interface Step {
  status: string;
  at: string;
  note: string | null;
}

export interface Attempt {
  session: { id: string; phone: string | null };
  started_at: string;
  finished_at: string;
  duration_ms: number;
  outcome: string;
  http_status: number | null;
  detail: string | null;
}

export interface MessageDetail {
  message: Message;
  text: string | null;
  text_visible: boolean;
  text_length: number;
  text_preview: string;
  template: { name: string; language: string; components: unknown } | null;
  requested_session: string | null;
  pinned: boolean;
  next_attempt_at: string;
  queued_by: { type: "api_key"; prefix: string } | { type: "dashboard" };
  attempts: Attempt[];
  timeline: Step[];
  events: WorkspaceEvent[];
}

export interface SendTest {
  to: string;
  text: string;
  pool?: string;
  session?: string;
}

export interface InboundMessage {
  event_id: string;
  received_at: string;
  delivery: string;
  session: { id: string; phone: string | null } | null;
  id: string | null;
  from: string | null;
  chat_id: string | null;
  sender_name: string | null;
  type: string | null;
  sent_at: string | null;
  text: string | null;
  text_length: number;
  text_preview: string;
}

export interface InboundPage {
  messages: InboundMessage[];
  next_before: string | null;
  receiving: boolean;
}

export interface ApiKey {
  id: string;
  name: string;
  prefix: string;
  created_at: string;
  created_by: { id: string; email: string | null } | null;
  last_used_at: string | null;
  /** Only in the answer that creates it. */
  key?: string;
}

export interface Endpoint {
  url: string;
  events: string[];
  enabled: boolean;
  consecutive_failures: number;
  paused_until: string | null;
  last_success_at: string | null;
  last_failure_at: string | null;
  last_error: string | null;
  created_at: string;
  updated_at: string;
  /** Only when it is new or rotated. */
  secret?: string | null;
}

export interface WebhookInfo {
  endpoint: Endpoint | null;
  state: EndpointState;
  event_types: string[];
}

export interface WebhookTest {
  success: boolean;
  http_status: number | null;
  error: string | null;
  response_excerpt: string | null;
  duration_ms: number;
  event_id: string;
}

export interface LoggedDelivery {
  id: number;
  event_id: string;
  type: string;
  message_id: string | null;
  attempt: number;
  replay: number;
  success: boolean;
  http_status: number | null;
  error: string | null;
  response_excerpt: string | null;
  started_at: string;
  duration_ms: number;
}

export interface DeliveryPage {
  deliveries: LoggedDelivery[];
  next_before: number | null;
}

export interface AuditRecord {
  id: number;
  at: string;
  actor: { type: string; id: string | null; name: string | null };
  action: string;
  target: { type: string; id: string | null } | null;
  detail: unknown;
  ip: string | null;
  request_id: string | null;
}

export interface AuditPage {
  records: AuditRecord[];
  next_before: number | null;
}

// ---- billing (docs/app-api.md "Billing") --------------------------------------------------------

export type Currency = "BDT" | "USD";
export type Interval = "month" | "year";

export interface Price {
  plan: string;
  currency: Currency;
  interval: Interval;
  /** In the currency's minor unit: poisha, cents. */
  amount: number;
}

export interface PlanOffer {
  name: string;
  public: boolean;
  requests_per_minute: number | null;
  burst: number | null;
  messages_per_day: number | null;
  messages_per_month: number | null;
  max_queued: number | null;
  max_sessions: number | null;
  prices: Price[];
  /** Whether the workspace is on it (the billing page only). */
  current?: boolean;
}

export interface Subscription {
  status: BillingStatus;
  plan: string;
  next_plan: string | null;
  /** When `next_plan`, paid for in advance, takes over; `null`: at the period's end. */
  next_plan_at: string | null;
  currency: Currency;
  interval: Interval;
  trial_ends_at: string | null;
  current_period_start: string | null;
  current_period_end: string | null;
  cancel_at_period_end: boolean;
  past_due_since: string | null;
  suspends_at: string | null;
  status_changed_at: string;
}

export interface BillingDetails {
  name: string | null;
  address: string | null;
  tax_id: string | null;
  email: string | null;
}

export interface Invoice {
  id: string;
  number: string;
  kind: "renewal" | "upgrade";
  plan: string;
  currency: Currency;
  interval: Interval;
  period_start: string;
  period_end: string;
  subtotal: number;
  vat_rate: number;
  vat: number;
  total: number;
  status: "open" | "paid" | "void";
  issued_at: string;
  due_at: string;
  paid_at: string | null;
  seller: { name: string | null; address: string | null; tax_id: string | null };
  buyer: { name: string | null; address: string | null; tax_id: string | null; email: string | null };
}

export type PaymentStatus = "pending" | "paid" | "failed" | "cancelled" | "review";

export interface Payment {
  id: string;
  invoice_id: string;
  provider: "sslcommerz" | "stripe" | "bank";
  status: PaymentStatus;
  amount: number;
  currency: Currency;
  refunded: number;
  detail: string | null;
  created_at: string;
  paid_at: string | null;
}

export interface Due {
  plan: string;
  currency: Currency;
  interval: Interval;
  subtotal: number;
  vat: number;
  total: number;
  period_start: string;
  period_end: string;
}

export interface BillingPage {
  enabled: boolean;
  subscription: Subscription | null;
  tenant_status: string;
  plan: PlanOffer;
  usage: Usage;
  plans: PlanOffer[];
  details: BillingDetails | null;
  due: Due | null;
  vat_rate: number;
  providers: { id: "sslcommerz" | "stripe"; currency: Currency }[];
  bank_transfer: string | null;
  invoices: Invoice[];
  payments: Payment[];
}

export interface PlanChangeResult {
  change: "none" | "now" | "at_period_end" | "upgrade";
  invoice: Invoice | null;
}

export interface Checkout {
  payment_id: string;
  /** The provider's hosted checkout: the browser goes there. */
  url: string;
  invoice: Invoice;
}

/** What the privacy policy and the terms state about this deployment (`GET /legal`). */
export interface Legal {
  service: string;
  /** Who runs the service; null when the configuration does not name them. */
  operator: string | null;
  address: string | null;
  contact_email: string | null;
  /** Whose law governs the terms, e.g. "Bangladesh". */
  jurisdiction: string | null;
  session_days: number;
  deletion_grace_days: number;
  export_link_hours: number;
  /** null: kept as long as the workspace. */
  audit_days: number | null;
  events_days: number | null;
  emails_days: number;
  /** null: no backups are taken. */
  backup_days: number | null;
  /** null: billing is off. */
  trial_days: number | null;
  payments: string[];
  /** texts_kept_days null: kept as long as the workspace. */
  plans: { name: string; texts_kept_days: number | null }[];
}

export interface Pricing {
  plans: PlanOffer[];
  trial_days: number | null;
  trial_plan: string | null;
  vat_rate: number;
  currencies: Currency[];
}
