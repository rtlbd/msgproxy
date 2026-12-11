// Single-use tokens arrive after `#` (…/verify-email#token=mpt_…), so no server log sees them.
// Read once, then removed from the address bar so they are not left in history or screenshots.

const captured = new Map<string, string>();

export function readFragmentToken(): string | null {
  const { pathname, search, hash } = window.location;
  const token = new URLSearchParams(hash.replace(/^#/, "")).get("token")?.trim();
  if (token) {
    captured.set(pathname, token);
    window.history.replaceState(window.history.state, "", pathname + search);
  }
  // Rendering twice (React's strict mode) must find the token the first render took.
  return captured.get(pathname) ?? null;
}

/** A path inside the App to return to after logging in; anything else is ignored. */
export function safeNext(next: string | null | undefined): string | null {
  if (!next || !next.startsWith("/") || next.startsWith("//") || next.startsWith("/\\")) {
    return null;
  }
  return next;
}

// An invitation opened before logging in (or before having an account) waits here until the
// person is logged in with a verified address. Invitations last 7 days, so does this.
const PENDING_KEY = "msgproxy.pending-invitation";
const PENDING_TTL_MS = 7 * 24 * 3600 * 1000;

export function savePendingInvitation(token: string, now = Date.now()) {
  try {
    localStorage.setItem(PENDING_KEY, JSON.stringify({ token, at: now }));
  } catch {
    // Storage disabled: the person opens the link again after logging in.
  }
}

export function pendingInvitation(now = Date.now()): string | null {
  try {
    const raw = localStorage.getItem(PENDING_KEY);
    if (!raw) return null;
    const { token, at } = JSON.parse(raw) as { token?: string; at?: number };
    if (!token || typeof at !== "number" || now - at > PENDING_TTL_MS) {
      localStorage.removeItem(PENDING_KEY);
      return null;
    }
    return token;
  } catch {
    return null;
  }
}

export function clearPendingInvitation() {
  try {
    localStorage.removeItem(PENDING_KEY);
  } catch {
    // Nothing to clear.
  }
}
