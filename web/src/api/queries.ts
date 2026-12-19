// TanStack Query bindings of the client: one key per resource, and the invalidations each
// change needs.

import {
  keepPreviousData,
  useInfiniteQuery,
  MutationCache,
  QueryCache,
  QueryClient,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import { api, isApiError } from "./client";
import type { Me, MessageFilters, Role } from "./types";

export const keys = {
  me: ["me"] as const,
  workspace: (id: string) => ["workspace", id] as const,
  members: (id: string) => ["workspace", id, "members"] as const,
  invitations: (id: string) => ["workspace", id, "invitations"] as const,
  overview: (id: string) => ["workspace", id, "overview"] as const,
  usage: (id: string) => ["workspace", id, "usage"] as const,
  numbers: (id: string) => ["workspace", id, "numbers"] as const,
  number: (id: string, sessionId: string) => ["workspace", id, "numbers", sessionId] as const,
  messages: (id: string, filters: MessageFilters) => ["workspace", id, "messages", filters] as const,
  message: (id: string, messageId: string) => ["workspace", id, "message", messageId] as const,
  inbound: (id: string) => ["workspace", id, "inbound"] as const,
  apiKeys: (id: string) => ["workspace", id, "keys"] as const,
  webhook: (id: string) => ["workspace", id, "webhook"] as const,
  deliveries: (id: string, success?: boolean) => ["workspace", id, "deliveries", success ?? "all"] as const,
  event: (id: string, eventId: string) => ["workspace", id, "event", eventId] as const,
  billing: (id: string) => ["workspace", id, "billing"] as const,
  data: (id: string) => ["workspace", id, "data"] as const,
  payment: (id: string, paymentId: string) => ["workspace", id, "payment", paymentId] as const,
  pricing: ["pricing"] as const,
  legal: ["legal"] as const,
  audit: (id: string, filters: { action?: string; actor_type?: string }) =>
    ["workspace", id, "audit", filters] as const,
};

/**
 * Forgets everything loaded for a login except `/me` itself. Called when a login ends and when a
 * new one starts: whoever logs in next on this browser must never see, even for a moment, the
 * workspaces, members or invitations the previous login loaded.
 */
export function forgetLogin(client: QueryClient) {
  client.removeQueries({ predicate: (q) => q.queryKey[0] !== keys.me[0] });
}

export function makeQueryClient() {
  // A login that ended elsewhere (log out everywhere, a password reset, expiry) shows up as
  // not_logged_in on any request: forget the person, and the pages send them to the login.
  const loggedOut = (error: unknown) => {
    if (isApiError(error, "not_logged_in")) {
      api.setCsrf(null);
      forgetLogin(client);
      client.setQueryData(keys.me, null);
    }
  };
  const client: QueryClient = new QueryClient({
    queryCache: new QueryCache({ onError: loggedOut }),
    mutationCache: new MutationCache({ onError: loggedOut }),
    defaultOptions: {
      queries: {
        staleTime: 15_000,
        // An error answer is final; only failures to reach the server are worth retrying.
        retry: (count, error) => count < 2 && isApiError(error) && error.status === 0,
        refetchOnWindowFocus: true,
      },
      mutations: { retry: false },
    },
  });
  return client;
}

/** The person, or `null` when nobody is logged in. */
export function useMe() {
  return useQuery<Me | null>({
    queryKey: keys.me,
    queryFn: async () => {
      try {
        return await api.me();
      } catch (e) {
        if (isApiError(e, "not_logged_in")) {
          api.setCsrf(null);
          return null;
        }
        throw e;
      }
    },
  });
}

export function useWorkspace(id: string) {
  return useQuery({ queryKey: keys.workspace(id), queryFn: () => api.workspace(id) });
}

export function useMembers(id: string) {
  return useQuery({ queryKey: keys.members(id), queryFn: () => api.members(id) });
}

export function useInvitations(id: string, enabled: boolean) {
  return useQuery({
    queryKey: keys.invitations(id),
    queryFn: () => api.invitations(id),
    enabled,
  });
}

/** A mutation that refreshes the person (and so their workspaces) once it succeeds. */
export function useMeMutation<A, R>(fn: (args: A) => Promise<R>) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: fn,
    onSuccess: () => qc.invalidateQueries({ queryKey: keys.me }),
  });
}

export function useWorkspaceMutation<A, R>(workspaceId: string, fn: (args: A) => Promise<R>) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: fn,
    onSuccess: async () => {
      await Promise.all([
        qc.invalidateQueries({ queryKey: ["workspace", workspaceId] }),
        qc.invalidateQueries({ queryKey: keys.me }),
      ]);
    },
  });
}

export const ROLES: Role[] = ["owner", "admin", "developer", "viewer"];
export const ASSIGNABLE_ROLES = ["admin", "developer", "viewer"] as const;

const RANK: Record<Role, number> = { owner: 3, admin: 2, developer: 1, viewer: 0 };

/** Whether `role` is at least `needed` (owner > admin > developer > viewer). */
export function atLeast(role: Role, needed: Role) {
  return RANK[role] >= RANK[needed];
}

export const ROLE_TEXT: Record<Role, string> = {
  owner: "Everything, including billing and deleting the workspace",
  admin: "Everything except billing, ownership and deletion",
  developer: "API keys, webhooks and test messages; reads everything",
  viewer: "Reads numbers, messages and usage",
};

// ---- a workspace's pages -----------------------------------------------------------------------

/** How often live pages (the overview, a number being linked) ask again. */
export const LIVE_MS = 10_000;

export function useOverview(id: string) {
  return useQuery({
    queryKey: keys.overview(id),
    queryFn: () => api.overview(id),
    refetchInterval: LIVE_MS * 3,
  });
}

export function useBilling(id: string) {
  return useQuery({ queryKey: keys.billing(id), queryFn: () => api.billing(id) });
}

export function usePricing() {
  return useQuery({ queryKey: keys.pricing, queryFn: () => api.pricing(), staleTime: 5 * 60_000 });
}

export function useLegal() {
  return useQuery({ queryKey: keys.legal, queryFn: () => api.legal(), staleTime: 60 * 60_000 });
}

/** A payment after the provider sent the person back: asked again until it is settled. */
export function usePayment(id: string, paymentId: string | null) {
  return useQuery({
    queryKey: keys.payment(id, paymentId ?? ""),
    queryFn: () => api.payment(id, paymentId ?? ""),
    enabled: paymentId !== null,
    refetchInterval: (q) => (q.state.data?.status === "pending" ? 2000 : false),
  });
}

/** The data page; asked again every few seconds while an export is being prepared. */
export function useDataPage(id: string) {
  return useQuery({
    queryKey: keys.data(id),
    queryFn: () => api.dataPage(id),
    refetchInterval: (q) =>
      q.state.data?.exports.some((e) => e.status === "queued" || e.status === "running") ? 3000 : false,
  });
}

export function useUsage(id: string) {
  return useQuery({ queryKey: keys.usage(id), queryFn: () => api.usage(id) });
}

export function useNumbers(id: string) {
  return useQuery({
    queryKey: keys.numbers(id),
    queryFn: () => api.numbers(id),
    refetchInterval: LIVE_MS * 3,
  });
}

export function useMessages(id: string, filters: MessageFilters) {
  return useInfiniteQuery({
    queryKey: keys.messages(id, filters),
    queryFn: ({ pageParam }) => api.messages(id, filters, pageParam),
    initialPageParam: null as string | null,
    getNextPageParam: (last) => last.next_before,
    placeholderData: keepPreviousData,
  });
}

export function useMessage(id: string, messageId: string) {
  return useQuery({
    queryKey: keys.message(id, messageId),
    queryFn: () => api.message(id, messageId),
    // A message on its way changes by itself.
    refetchInterval: (q) => {
      const status = q.state.data?.message.status;
      return status === "queued" || status === "sending" || status === "sent" ? LIVE_MS / 2 : false;
    },
  });
}

export function useInbound(id: string) {
  return useInfiniteQuery({
    queryKey: keys.inbound(id),
    queryFn: ({ pageParam }) => api.inbound(id, pageParam),
    initialPageParam: null as string | null,
    getNextPageParam: (last) => last.next_before,
  });
}

export function useApiKeys(id: string) {
  return useQuery({ queryKey: keys.apiKeys(id), queryFn: () => api.apiKeys(id) });
}

export function useWebhook(id: string, enabled = true) {
  return useQuery({ queryKey: keys.webhook(id), queryFn: () => api.webhook(id), enabled });
}

export function useDeliveries(id: string, success?: boolean) {
  return useInfiniteQuery({
    queryKey: keys.deliveries(id, success),
    queryFn: ({ pageParam }) => api.deliveries(id, success, pageParam),
    initialPageParam: null as number | null,
    getNextPageParam: (last) => last.next_before,
  });
}

export function useAuditLog(id: string, filters: { action?: string; actor_type?: string }) {
  return useInfiniteQuery({
    queryKey: keys.audit(id, filters),
    queryFn: ({ pageParam }) => api.auditLog(id, filters, pageParam),
    initialPageParam: null as number | null,
    getNextPageParam: (last) => last.next_before,
    placeholderData: keepPreviousData,
  });
}
