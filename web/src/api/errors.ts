// What each error of /app/v1 means to the person in front of the page (docs/app-api.md).
// Where the API's own message says something more specific, it is used instead.

import { ApiError } from "./client";

const MESSAGES: Record<string, string> = {
  network: "msgproxy could not be reached. Check your connection and try again.",
  unavailable: "msgproxy is not answering right now. Try again in a minute.",
  internal: "Something failed on our side. Try again; if it keeps failing, contact support.",
  invalid_body: "The request was not understood. Reload the page and try again.",
  not_found: "That does not exist, or you are not a member of it.",

  not_logged_in: "You are logged out. Log in again to continue.",
  invalid_credentials: "That e-mail address and password do not match an account.",
  account_disabled: "This account is disabled. Contact support to have it enabled again.",
  too_many_attempts: "Too many attempts.",
  csrf: "Your login changed in another tab. Reload the page and try again.",
  cross_origin: "This page is not served from the dashboard's address, so the change was refused.",
  signup_closed: "Sign-up is closed. Ask the operator of this service for an invitation.",

  invalid_email: "Enter a valid e-mail address.",
  weak_password: "Use 10 to 128 characters, and not your e-mail address.",
  wrong_password: "Your current password is not right.",
  invalid_token:
    "This link no longer works: it has expired, was already used, or a newer one was sent.",
  already_verified: "Your e-mail address is already verified.",
  email_not_verified: "Verify your e-mail address first: open the link we sent you.",

  two_factor_unavailable:
    "Two-factor login is not available on this server yet. The operator needs to set its secret key.",
  two_factor_enabled: "Two-factor login is already on.",
  two_factor_disabled: "Two-factor login is already off.",
  no_setup: "Start the setup again: scan a new QR code first.",
  invalid_code: "That code is wrong or was already used. Use the newest code from your app.",
  invalid_challenge: "This login step has expired or had too many tries. Log in again.",

  invalid_name:
    "Use 1 to 63 lower-case letters, digits and hyphens, starting with a letter or digit.",
  name_taken: "That short name is taken. Choose another one.",
  workspace_limit: "You already own as many workspaces as allowed.",
  role: "Your role in this workspace does not allow that.",
  owner: "The owner cannot be changed or removed this way. Transfer ownership first.",
  invalid_member: "You already own this workspace.",
  invalid_role: "Choose admin, developer or viewer.",
  already_member: "That person is already a member of this workspace.",
  invitation_for_another_address:
    "This invitation was sent to a different e-mail address. Log in with the invited address.",

  invalid_query: "One of the filters is not valid.",
  invalid_recipient: "Enter the recipient in international format, for example +8801712345678.",
  invalid_phone: "Enter the phone number in international format, for example +8801712345678.",
  invalid_url: "Enter an https:// address that is reachable from the internet.",
  invalid_events: "Choose event types from the list.",
  quota_exceeded: "Your plan's message limit is used up for now.",
  queue_full: "Too many messages are waiting to be sent. Try again once some have gone out.",
  rate_limited: "Too many requests a minute for your plan.",
  session_limit: "Your plan allows no more numbers. Delete one, or ask for a larger plan.",
  not_self_service: "This number is managed by the operator; it cannot be changed here.",
  session_not_startable: "This number is already running.",
  qr_not_available: "There is no QR code for this number right now.",
  node_unavailable: "The number's gateway is not answering. Try again in a minute.",
  webhook_not_configured: "Set a webhook endpoint first.",
  payment_required:
    "This workspace is suspended, so it cannot send messages. Everything else still works; the owner can pay on the Billing page.",

  // Billing.
  not_billed: "This workspace is not billed here: the operator sets its plan.",
  no_price: "That plan has no price for this currency and interval. Choose another one.",
  invalid_interval: "Choose monthly or yearly.",
  invalid_currency: "Choose BDT or USD.",
  invalid_details: "Keep each billing detail on one line (the address may have several) and under 200 characters.",
  nothing_to_cancel: "There is nothing to cancel or resume.",
  unknown_provider: "Choose SSLCommerz or Stripe.",
  provider_not_configured: "That way of paying is not set up on this server.",
  wrong_currency: "That way of paying takes another currency. Change the billing currency first.",
  invoice_not_open: "That invoice is already paid or void.",
  nothing_to_pay: "There is nothing to pay right now.",
  plan_change_pending:
    "The next period is already paid for on another plan. Change the plan once that period has started.",
  provider_unavailable: "The payment page could not be opened. Try again in a minute.",

  // Data: exports and deletion.
  workspace_deleting:
    "This workspace is being deleted, so it cannot send or change anything. The owner can cancel the deletion on the Data page.",
  export_running: "An export is already being prepared. Wait for it to finish.",
  export_not_ready: "This export is not ready yet.",
  export_expired: "This export's link has expired. Ask for a new export.",
  not_deleting: "This workspace is not being deleted.",
  purge_started: "Its data is already being deleted: the deletion can no longer be cancelled.",
  owns_workspaces:
    "You still own a workspace. Transfer it to another member or delete it first.",
  operator: "Operators cannot delete their account here. Another operator must remove the operator role first.",

  // The Console (docs/console-api.md).
  two_factor_required:
    "Operators need two-factor login. Turn it on in the App (Account, Two-factor login), then log in here again.",
  invalid_plan: "That plan does not exist, or a limit is not valid.",
  default_plan: "The default plan cannot be deleted: new workspaces start on it.",
  plan_in_use: "Workspaces are on this plan. Move them to another plan first.",
  not_suspended: "Suspend the workspace first; only a suspended workspace can be deleted.",
  backups_off:
    "Backups are not set up, or the backup service has not started, so nothing would take the backup.",
  backup_requested: "A backup was already asked for and has not finished. Wait for it.",
  not_restored: "There is no restore left to review.",
  confirmation: "Type the workspace's short name exactly to confirm.",
  invalid_reason: "Keep the reason under 500 characters.",
  invalid_node: "The node's settings are not valid.",
  invalid_base_url: "Enter the node's address as an http(s) URL with a host, without a password.",
  configured_node: "This node is defined in the configuration file; change it there.",
  node_exists: "A node with that name exists. Choose to replace it, or use another name.",
  provider_change: "A node cannot change its provider. Add the new one under another name.",
  sealed_secret: "A stored secret of this node cannot be opened with the secret key. Enter it again.",
  no_secret_key: "msgproxy has no secret key, so nodes cannot be added here. Set MSGPROXY_SECRET_KEY.",
  node_unreachable: "The node did not answer. Check its address and key, or add it without the check.",
  node_in_use: "Numbers are still assigned to this node. Remove anyway to unassign them.",
  unknown_plan: "That plan does not exist.",
  nothing_to_reset: "This node's circuit is closed: there is nothing to reset.",
  invalid_pool: "Use lower-case letters, digits and hyphens for the pool.",
  invalid_session: "Enter the number's id on its node (1 to 200 characters).",
  invalid_amount: "Enter an amount above zero and no more than what is left of the payment.",
  invalid_reference: "Enter the bank's reference for the transfer (up to 200 characters).",
  invalid_days: "Enter 1 to 365 days.",
  no_trial: "Only a workspace that has never paid can have its trial extended.",
  not_in_review: "Only a payment waiting for review can be accepted.",
  not_paid: "Only a paid payment can be refunded.",
};

/** Codes whose API message is more precise than the general text above. */
const PREFER_SERVER = new Set([
  "invalid_name",
  "weak_password",
  "invalid_body",
  "invalid_query",
  "invalid_url",
  "invalid_recipient",
  "invalid_events",
  "quota_exceeded",
  "invalid_plan",
  "invalid_node",
  "invalid_base_url",
  "node_unreachable",
  "sealed_secret",
  "provider_change",
  "configured_node",
  "invalid_amount",
  "no_price",
  "plan_change_pending",
]);

export function errorMessage(error: unknown): string {
  if (!(error instanceof ApiError)) {
    return error instanceof Error ? error.message : "Something went wrong.";
  }
  if (error.code === "too_many_attempts") {
    const wait = error.retryAfter;
    return wait
      ? `Too many attempts. Try again in ${formatWait(wait)}.`
      : "Too many attempts. Wait a little and try again.";
  }
  if (PREFER_SERVER.has(error.code) && error.message) {
    return capitalise(error.message) + (error.message.endsWith(".") ? "" : ".");
  }
  return MESSAGES[error.code] ?? capitalise(error.message || "Something went wrong.");
}

export function formatWait(seconds: number): string {
  if (seconds < 60) return seconds === 1 ? "1 second" : `${seconds} seconds`;
  const minutes = Math.ceil(seconds / 60);
  return minutes === 1 ? "1 minute" : `${minutes} minutes`;
}

function capitalise(s: string) {
  return s.charAt(0).toUpperCase() + s.slice(1);
}

export const KNOWN_ERROR_CODES = Object.keys(MESSAGES);
