// The operator Console: its own login, its own frame (a night rail lit in jute, so nobody
// mistakes it for a customer's App), and "view as tenant", which shows the App's own pages,
// read-only, under a banner.

import { useCallback, useState, type FormEvent, type ReactNode } from "react";
import {
  MutationCache,
  QueryCache,
  QueryClient,
  QueryClientProvider,
  useMutation,
  useQuery,
  useQueryClient,
} from "@tanstack/react-query";
import {
  Link,
  NavLink,
  Navigate,
  Outlet,
  RouterProvider,
  createBrowserRouter,
  useLocation,
  useNavigate,
  useSearchParams,
  type RouteObject,
} from "react-router";
import { api, isApiError } from "../api/client";
import { errorMessage } from "../api/errors";
import { InboundPage, MessagePage, MessagesPage } from "../app/pages/messages";
import { NumbersPage } from "../app/pages/numbers";
import { OverviewPage } from "../app/pages/overview";
import { UsagePage } from "../app/pages/developer";
import { MembersPage } from "../app/pages/workspaces";
import { safeNext } from "../lib/fragment";
import { Mark } from "../ui/brand";
import { Button, Field, Input, Notice, Spinner, cx } from "../ui";
import { Backdrop, Icon, TabBar, TopBar, drawerClass, useDrawer, type Tab } from "../ui/mobile";
import { consoleApi, type ConsoleMe } from "./api";
import { AuditLogPage } from "./pages/audit";
import { BillingOverviewPage } from "./pages/billing";
import { MessageLookupPage, ConsoleMessagePage } from "./pages/messages";
import { NodesPage } from "./pages/nodes";
import { NumbersOverviewPage } from "./pages/numbers";
import { OperatorsPage } from "./pages/operators";
import { OverviewBoard } from "./pages/overview";
import { BackupsPage } from "./pages/backups";
import { DeletionsPage } from "./pages/deletions";
import { PlansPage } from "./pages/plans";
import { TenantPage, TenantsPage } from "./pages/tenants";
import { ViewAsFrame } from "./pages/view";
import { WebhooksPage } from "./pages/webhooks";

export const ME_KEY = ["console", "me"] as const;

/** The operator, or null when nobody is logged in to the Console (it answers 404 then). */
export function useConsoleMe() {
  return useQuery<ConsoleMe | null>({
    queryKey: ME_KEY,
    queryFn: async () => {
      try {
        return await consoleApi.me();
      } catch (e) {
        if (isApiError(e, "not_found")) {
          api.setCsrf(null);
          return null;
        }
        throw e;
      }
    },
  });
}

export function makeConsoleQueryClient() {
  // The Console answers 404 to a login that ended, and 403 two_factor_required to an operator
  // whose two-factor login was turned off: ask who is logged in again, and the frame follows.
  const check = (error: unknown) => {
    if (isApiError(error, "not_found") || isApiError(error, "two_factor_required")) {
      void client.invalidateQueries({ queryKey: ME_KEY });
    }
  };
  const client: QueryClient = new QueryClient({
    queryCache: new QueryCache({ onError: check }),
    mutationCache: new MutationCache({ onError: check }),
    defaultOptions: {
      queries: {
        staleTime: 10_000,
        retry: (count, error) => count < 2 && isApiError(error) && error.status === 0,
        refetchOnWindowFocus: true,
      },
      mutations: { retry: false },
    },
  });
  return client;
}

// ---- login --------------------------------------------------------------------------------------

export function ConsoleLoginPage() {
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [code, setCode] = useState("");
  const [challenge, setChallenge] = useState<string | null>(null);
  const qc = useQueryClient();
  const navigate = useNavigate();
  const [params] = useSearchParams();
  const me = useConsoleMe();
  const done = async () => {
    qc.removeQueries({ predicate: (q) => q.queryKey[0] !== ME_KEY[0] });
    await qc.invalidateQueries({ queryKey: ME_KEY });
    navigate(safeNext(params.get("next")) ?? "/", { replace: true });
  };
  const first = useMutation({
    mutationFn: () =>
      api.request<{ two_factor_required?: boolean; challenge?: string; csrf_token?: string }>("POST", "/login", {
        email: email.trim(),
        password,
      }),
    onSuccess: async (answer) => {
      if (answer.two_factor_required && answer.challenge) setChallenge(answer.challenge);
      else await done();
    },
  });
  const second = useMutation({
    mutationFn: () =>
      api.request<{ csrf_token: string }>("POST", "/login/two-factor", { challenge, code: code.trim() }),
    onSuccess: async (answer) => {
      api.setCsrf(answer.csrf_token);
      await done();
    },
    onError: (e) => {
      if (isApiError(e, "invalid_challenge")) {
        setChallenge(null);
        setCode("");
      }
    },
  });
  if (me.data) return <Navigate to={safeNext(params.get("next")) ?? "/"} replace />;
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (challenge) second.mutate();
    else first.mutate();
  };
  const error = challenge ? second.error : first.error;
  return (
    <div className="grid min-h-dvh place-items-center bg-night px-5 py-10">
      <div className="w-full max-w-[26rem] rounded-panel border border-jute/40 bg-leaf p-7 shadow-[0_30px_80px_-30px_rgba(0,0,0,0.6)]">
        <p className="flex items-center gap-2 text-bottle">
          <Mark className="size-7" />
          <span className="font-display text-xl font-bold">msgproxy Console</span>
        </p>
        <h1 className="mt-6 text-[1.8rem] font-bold">{challenge ? "Your second factor" : "Operator login"}</h1>
        <p className="mt-1 text-moss">
          {challenge
            ? "Enter the code from your authenticator app, or a recovery code."
            : "For the people who run this msgproxy. Two-factor login is required."}
        </p>
        <form className="mt-6 flex flex-col gap-5" onSubmit={submit} noValidate>
          {error && <Notice tone="error">{errorMessage(error)}</Notice>}
          {!challenge ? (
            <>
              <Field label="E-mail address">
                {(p) => (
                  <Input {...p} type="email" autoComplete="username" value={email} onChange={(e) => setEmail(e.target.value)} />
                )}
              </Field>
              <Field label="Password">
                {(p) => (
                  <Input
                    {...p}
                    type="password"
                    autoComplete="current-password"
                    value={password}
                    onChange={(e) => setPassword(e.target.value)}
                  />
                )}
              </Field>
            </>
          ) : (
            <Field label="Code">
              {(p) => (
                <Input
                  {...p}
                  inputMode="numeric"
                  autoComplete="one-time-code"
                  autoFocus
                  value={code}
                  onChange={(e) => setCode(e.target.value)}
                />
              )}
            </Field>
          )}
          <Button type="submit" busy={first.isPending || second.isPending}>
            {challenge ? "Log in" : "Continue"}
          </Button>
        </form>
      </div>
    </div>
  );
}

// ---- the frame ----------------------------------------------------------------------------------

function RequireOperator() {
  const me = useConsoleMe();
  const location = useLocation();
  if (me.isPending) {
    return (
      <div className="grid min-h-dvh place-items-center">
        <Spinner label="Loading" />
      </div>
    );
  }
  if (me.isError) {
    return (
      <div className="grid min-h-dvh place-items-center p-6">
        <div className="flex max-w-md flex-col gap-4">
          <Notice tone="error">{errorMessage(me.error)}</Notice>
          <Button variant="secondary" onClick={() => me.refetch()}>
            Try again
          </Button>
        </div>
      </div>
    );
  }
  if (!me.data) {
    return <Navigate to={`/login?next=${encodeURIComponent(location.pathname + location.search)}`} replace />;
  }
  return <Outlet context={me.data} />;
}

const SECTIONS: { to: string; label: string; end?: boolean }[] = [
  { to: "/", label: "Overview", end: true },
  { to: "/tenants", label: "Tenants" },
  { to: "/deletions", label: "Deletions" },
  { to: "/plans", label: "Plans" },
  { to: "/billing", label: "Billing" },
  { to: "/nodes", label: "Nodes" },
  { to: "/numbers", label: "Numbers" },
  { to: "/messages", label: "Messages" },
  { to: "/webhooks", label: "Webhooks" },
  { to: "/audit", label: "Audit log" },
  { to: "/operators", label: "Operators" },
  { to: "/backups", label: "Backups" },
];

const CONSOLE_TABS: Tab[] = [
  { to: "/", label: "Overview", icon: "home", end: true },
  { to: "/tenants", label: "Tenants", icon: "tenants" },
  { to: "/nodes", label: "Nodes", icon: "nodes" },
  { to: "/messages", label: "Messages", icon: "messages" },
];

export function ConsoleShell({ children }: { children?: ReactNode }) {
  const me = useConsoleMe();
  const [open, setOpen] = useState(false);
  const close = useCallback(() => setOpen(false), []);
  const location = useLocation();
  const [seenPath, setSeenPath] = useState(location.pathname);
  if (seenPath !== location.pathname) {
    setSeenPath(location.pathname);
    setOpen(false);
  }
  useDrawer(open, close);
  const qc = useQueryClient();
  const navigate = useNavigate();
  const logout = useMutation({
    mutationFn: () => consoleApi.logout(),
    onSettled: () => {
      qc.clear();
      qc.setQueryData(ME_KEY, null);
      navigate("/login", { replace: true });
    },
  });
  return (
    <div className="min-h-dvh border-t-4 border-jute lg:grid lg:grid-cols-[15.5rem_1fr] lg:bg-[linear-gradient(to_right,var(--color-night)_15.5rem,transparent_15.5rem)]">
      <a
        href="#main"
        className="sr-only z-50 rounded bg-jute px-3 py-2 font-semibold text-ink focus:not-sr-only focus:fixed focus:top-2 focus:left-2"
      >
        Skip to the page
      </a>
      <TopBar
        tone="night"
        open={open}
        onToggle={() => setOpen(!open)}
        controls="console-rail"
        brand={
          <Link to="/" className="inline-flex items-center gap-2 rounded">
            <Mark className="size-7 text-jute" />
            <span className="font-display text-lg font-bold">Console</span>
          </Link>
        }
      />
      <Backdrop open={open} onClose={close} />
      <nav
        id="console-rail"
        aria-label="Console"
        className={cx(
          "flex flex-col gap-6 bg-night px-4 py-5 text-leaf lg:sticky lg:top-0 lg:h-[calc(100dvh-4px)] lg:py-7",
          drawerClass(open),
        )}
      >
        <div className="flex items-center justify-between">
          <Link to="/" className="inline-flex items-center gap-2.5 self-start rounded px-2">
            <Mark className="text-jute" />
            <span className="leading-tight">
              <span className="block font-display text-[1.3rem] font-bold tracking-tight">Console</span>
              <span className="block text-[0.8rem] text-leaf/55">msgproxy, for operators</span>
            </span>
          </Link>
          <button
            type="button"
            onClick={close}
            aria-label="Close the menu"
            className="grid size-11 place-items-center rounded-full hover:bg-leaf/10 lg:hidden"
          >
            <Icon name="close" />
          </button>
        </div>
        <ul className="flex flex-col gap-0.5 lg:overflow-y-auto">
          {SECTIONS.map((s) => (
            <li key={s.to}>
              <NavLink
                to={s.to}
                end={s.end}
                className={({ isActive }) =>
                  cx(
                    "flex min-h-10 items-center rounded-field border-l-[3px] px-3 text-[0.98rem] hover:bg-leaf/8",
                    isActive ? "border-jute bg-leaf/8 font-semibold text-jute-soft" : "border-transparent text-leaf/75",
                  )
                }
              >
                {s.label}
              </NavLink>
            </li>
          ))}
        </ul>
        <div className="mt-auto flex flex-col gap-1 border-t border-leaf/15 pt-4">
          <p className="px-3">
            <span className="block truncate font-semibold">{me.data?.user.name || "Operator"}</span>
            <span className="block truncate text-sm text-leaf/60">{me.data?.user.email}</span>
          </p>
          {me.data?.app_url && (
            <a href={me.data.app_url} className="rounded-field px-3 py-2 text-[0.95rem] text-leaf/75 hover:bg-leaf/8 hover:text-leaf">
              Open the App
            </a>
          )}
          <button
            type="button"
            onClick={() => logout.mutate()}
            className="min-h-10 rounded-field px-3 text-left text-[0.95rem] text-leaf/75 hover:bg-leaf/8 hover:text-leaf"
          >
            Log out
          </button>
        </div>
      </nav>
      <main id="main" tabIndex={-1} className="min-w-0 px-4 py-6 max-lg:pb-28 sm:px-8 sm:py-8 lg:px-12 lg:py-10">
        <div className="max-w-[72rem]">{children ?? <Outlet />}</div>
      </main>
      <TabBar label="Console pages" tabs={CONSOLE_TABS} onMore={() => setOpen(true)} moreOpen={open} controls="console-rail" />
    </div>
  );
}

function NotFound() {
  return (
    <>
      <h1 className="text-[2rem] font-bold">Page not found</h1>
      <p className="mt-2">
        There is nothing at this address.{" "}
        <Link className="font-semibold text-bottle underline underline-offset-4" to="/">
          Go to the overview
        </Link>
      </p>
    </>
  );
}

// The App's pages a viewer reads, at the App's own paths (`/w/:workspaceId/…`), so their links
// between each other work unchanged inside the Console.
export const routes: RouteObject[] = [
  { path: "/login", element: <ConsoleLoginPage /> },
  {
    element: <RequireOperator />,
    children: [
      {
        element: <ConsoleShell />,
        children: [
          { path: "/", element: <OverviewBoard /> },
          { path: "/tenants", element: <TenantsPage /> },
          { path: "/tenants/:tenantId", element: <TenantPage /> },
          { path: "/deletions", element: <DeletionsPage /> },
          { path: "/plans", element: <PlansPage /> },
          { path: "/billing", element: <BillingOverviewPage /> },
          { path: "/nodes", element: <NodesPage /> },
          { path: "/numbers", element: <NumbersOverviewPage /> },
          { path: "/messages", element: <MessageLookupPage /> },
          { path: "/messages/:messageId", element: <ConsoleMessagePage /> },
          { path: "/webhooks", element: <WebhooksPage /> },
          { path: "/audit", element: <AuditLogPage /> },
          { path: "/operators", element: <OperatorsPage /> },
          { path: "/backups", element: <BackupsPage /> },
          { path: "*", element: <NotFound /> },
        ],
      },
      {
        element: <ViewAsFrame />,
        children: [
          { path: "/w/:workspaceId", element: <OverviewPage /> },
          { path: "/w/:workspaceId/numbers", element: <NumbersPage /> },
          { path: "/w/:workspaceId/messages", element: <MessagesPage /> },
          { path: "/w/:workspaceId/messages/:messageId", element: <MessagePage /> },
          { path: "/w/:workspaceId/inbound", element: <InboundPage /> },
          { path: "/w/:workspaceId/usage", element: <UsagePage /> },
          { path: "/w/:workspaceId/members", element: <MembersPage /> },
          { path: "/w/:workspaceId/*", element: <NotFound /> },
        ],
      },
    ],
  },
];

export const BASENAME = "/console";

export function ConsoleApp({ queryClient }: { queryClient: QueryClient }) {
  const [router] = useState(() => createBrowserRouter(routes, { basename: BASENAME }));
  return (
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>
  );
}
