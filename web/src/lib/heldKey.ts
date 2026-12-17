// The API key the API docs fill into their examples, per workspace.
//
// Kept in this module's memory only: never in the URL, history state, localStorage or
// sessionStorage, and never sent to msgproxy. A reload forgets it, and so does logging out.

const held = new Map<string, string>();
const listeners = new Set<() => void>();

function changed() {
  for (const l of listeners) l();
}

/** Remembers `key` for the workspace's API docs. */
export function holdKey(workspaceId: string, key: string) {
  held.set(workspaceId, key);
  changed();
}

export function heldKey(workspaceId: string): string | null {
  return held.get(workspaceId) ?? null;
}

export function forgetKey(workspaceId: string) {
  if (held.delete(workspaceId)) changed();
}

/** On logout: nothing of one login is left for the next. */
export function forgetAllKeys() {
  if (held.size) {
    held.clear();
    changed();
  }
}

export function subscribeHeldKeys(listener: () => void) {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

/** An API key as msgproxy issues them: `mpk_` and 64 hex characters. */
export function isApiKey(value: string) {
  return /^mpk_[0-9a-f]{64}$/.test(value);
}

/** The key with all but its prefix hidden, for showing on screen. */
export function maskKey(key: string) {
  return key.length > 12 ? `${key.slice(0, 12)}${"•".repeat(12)}` : key;
}
