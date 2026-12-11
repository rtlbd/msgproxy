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
