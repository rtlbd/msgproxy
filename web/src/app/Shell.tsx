// The frame of the logged-in pages: the workspace switcher and its pages on bottle green, the
// page on paddy. On a phone the rail becomes a drawer behind a menu button.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useCallback, useEffect, useId, useRef, useState, type ReactNode } from "react";
import { Link, NavLink, Navigate, Outlet, useLocation, useNavigate, useParams } from "react-router";
import { api } from "../api/client";
import { errorMessage } from "../api/errors";
import { atLeast, keys, useMe } from "../api/queries";
import type { Me, Workspace } from "../api/types";
import { Mark } from "../ui/brand";
import { BillingBanner } from "./pages/billing";
import { Button, Notice, Spinner, cx, formatDate } from "../ui";
import { Backdrop, Icon, TabBar, TopBar, drawerClass, useDrawer, type Tab } from "../ui/mobile";

const LAST_WORKSPACE = "msgproxy.workspace";

export function rememberWorkspace(id: string) {
  try {
    localStorage.setItem(LAST_WORKSPACE, id);
  } catch {
    // Not remembered: the first workspace opens next time.
  }
}

export function lastWorkspace(workspaces: Workspace[]): Workspace | undefined {
  let id: string | null = null;
  try {
    id = localStorage.getItem(LAST_WORKSPACE);
  } catch {
    id = null;
  }
  return workspaces.find((w) => w.id === id) ?? workspaces[0];
}

/** Renders its pages only for a logged-in person; everyone else goes to the login. */
export function RequireLogin() {
  const me = useMe();
  const location = useLocation();
  if (me.isPending) return <FullPageSpinner />;
  if (me.isError) return <FullPageError error={me.error} retry={() => me.refetch()} />;
  if (!me.data) {
    const next = location.pathname + location.search;
    return <Navigate to={`/login?next=${encodeURIComponent(next)}`} replace />;
  }
  return <Shell me={me.data} />;
}

function FullPageSpinner() {
  return (
    <div className="grid min-h-dvh place-items-center">
      <Spinner label="Loading" />
    </div>
  );
}

function FullPageError({ error, retry }: { error: unknown; retry: () => void }) {
  return (
    <div className="grid min-h-dvh place-items-center p-6">
      <div className="flex max-w-md flex-col gap-4">
        <Notice tone="error">{errorMessage(error)}</Notice>
        <Button variant="secondary" onClick={retry}>
          Try again
        </Button>
      </div>
    </div>
  );
}

function Shell({ me }: { me: Me }) {
  const [open, setOpen] = useState(false);
  const close = useCallback(() => setOpen(false), []);
  const location = useLocation();
  // A page change closes the drawer on phones.
  const [seenPath, setSeenPath] = useState(location.pathname);
  if (seenPath !== location.pathname) {
    setSeenPath(location.pathname);
    setOpen(false);
  }
  useDrawer(open, close);
  const tabs = useTabs(me);
  return (
    <div className="min-h-dvh lg:grid lg:grid-cols-[17rem_1fr]">
      <a
        href="#main"
        className="sr-only z-50 rounded bg-jute px-3 py-2 font-semibold text-ink focus:not-sr-only focus:fixed focus:top-2 focus:left-2"
      >
        Skip to the page
      </a>
      <TopBar
        tone="bottle"
        open={open}
        onToggle={() => setOpen(!open)}
        controls="rail"
        brand={
          <Link to="/" className="inline-flex items-center gap-2 rounded">
            <Mark className="size-7" />
            <span className="font-display text-lg font-bold">msgproxy</span>
          </Link>
        }
      />
      <Backdrop open={open} onClose={close} />
      <Rail me={me} open={open} onClose={close} />
      <main
        id="main"
        tabIndex={-1}
        className={cx("min-w-0 px-4 py-6 sm:px-8 sm:py-8 lg:px-12 lg:py-12", tabs && "max-lg:pb-28")}
      >
        {!me.user.email_verified && <VerifyBanner email={me.user.email} />}
        <CurrentBillingBanner me={me} />
        <div className="max-w-[56rem]">
          <Outlet />
        </div>
      </main>
      {tabs && <TabBar label="Pages" tabs={tabs} onMore={() => setOpen(true)} moreOpen={open} controls="rail" />}
    </div>
  );
}

/** The phone's tab bar: the workspace's pages used most. Outside a workspace there is none. */
function useTabs(me: Me): Tab[] | null {
  const { workspaceId } = useParams();
  const current = workspaceId ? me.workspaces.find((w) => w.id === workspaceId) : undefined;
  if (!current) return null;
  const base = `/w/${current.id}`;
  return [
    { to: base, label: "Overview", icon: "home", end: true },
    { to: `${base}/messages`, label: "Messages", icon: "messages" },
    { to: `${base}/numbers`, label: "Numbers", icon: "numbers" },
    atLeast(current.role, "developer")
      ? { to: `${base}/send`, label: "Send", icon: "send" }
      : { to: `${base}/usage`, label: "Usage", icon: "usage" },
  ];
}

function CurrentBillingBanner({ me }: { me: Me }) {
  const { workspaceId } = useParams();
  const current = workspaceId ? me.workspaces.find((w) => w.id === workspaceId) : undefined;
  if (!current) return null;
  if (current.status === "deleting") return <DeletingBanner workspace={current} />;
  return <BillingBanner workspace={current} />;
}

/** On every page of a workspace being deleted: it sends nothing, and when its data goes. */
function DeletingBanner({ workspace }: { workspace: Workspace }) {
  return (
    <div className="mb-8 max-w-[56rem] rounded-panel border border-brick/40 bg-brick-soft px-5 py-4" role="status">
      <p className="font-semibold text-ink">
        {workspace.display_name} is being deleted
        {workspace.purge_at ? ` on ${formatDate(workspace.purge_at)}` : ""}.
      </p>
      <p className="mt-1 text-[0.95rem] text-ink/80">
        It sends nothing and changes nothing until then.{" "}
        {atLeast(workspace.role, "admin") ? (
          <Link className="font-semibold text-bottle underline underline-offset-4" to={`/w/${workspace.id}/data`}>
            {workspace.role === "owner" ? "Keep it or export its data" : "Export its data"}
          </Link>
        ) : (
          "Ask the owner if it should stay."
        )}
      </p>
    </div>
  );
}

function VerifyBanner({ email }: { email: string }) {
  const resend = useMutation({ mutationFn: () => api.resendVerification() });
  return (
    <div className="mb-8 max-w-[56rem] rounded-panel border border-jute/60 bg-jute-soft px-5 py-4">
      <p className="font-semibold text-ink">Verify {email} to create or join a workspace.</p>
      <p className="mt-1 text-[0.95rem] text-ink/80">
        Open the link we e-mailed you.{" "}
        {resend.isSuccess ? (
          <span role="status">A new link is on its way.</span>
        ) : (
          <button
            type="button"
            className="font-semibold text-bottle underline underline-offset-4"
            onClick={() => resend.mutate()}
            disabled={resend.isPending}
          >
            Send a new link
          </button>
        )}
      </p>
      {resend.error && <p role="alert" className="mt-1 text-sm font-medium text-brick">{errorMessage(resend.error)}</p>}
    </div>
  );
}

function Rail({ me, open, onClose }: { me: Me; open: boolean; onClose: () => void }) {
  const { workspaceId } = useParams();
  // Outside a workspace's pages (the account, say), the last one opened stays in the rail.
  const current = workspaceId
    ? me.workspaces.find((w) => w.id === workspaceId)
    : lastWorkspace(me.workspaces);
  const qc = useQueryClient();
  const navigate = useNavigate();
  const logout = useMutation({
    mutationFn: () => api.logout(),
    onSettled: () => {
      qc.clear();
      qc.setQueryData(keys.me, null);
      navigate("/login", { replace: true });
    },
  });
  return (
    <nav
      id="rail"
      aria-label="Main"
      className={cx(
        "flex flex-col gap-6 bg-bottle px-4 py-5 text-leaf lg:sticky lg:top-0 lg:h-dvh lg:gap-5 lg:py-6",
        drawerClass(open),
      )}
    >
      <div className="flex items-center justify-between">
        <Link to="/" className="inline-flex items-center gap-2 self-start rounded px-2">
          <Mark />
          <span className="font-display text-[1.35rem] font-bold tracking-tight">msgproxy</span>
        </Link>
        <button
          type="button"
          onClick={onClose}
          aria-label="Close the menu"
          className="grid size-11 place-items-center rounded-full hover:bg-leaf/10 lg:hidden"
        >
          <Icon name="close" />
        </button>
      </div>
      <WorkspaceSwitcher workspaces={me.workspaces} current={current} />
      {current && (
        <div className="flex flex-col gap-3 lg:overflow-y-auto">
          <ul className="flex flex-col gap-0.5" aria-label="Messages">
            <RailLink to={`/w/${current.id}`} end>
              Overview
            </RailLink>
            <RailLink to={`/w/${current.id}/numbers`}>Numbers</RailLink>
            <RailLink to={`/w/${current.id}/messages`}>Messages</RailLink>
            <RailLink to={`/w/${current.id}/inbound`}>Inbound</RailLink>
            {atLeast(current.role, "developer") && <RailLink to={`/w/${current.id}/send`}>Send a test</RailLink>}
          </ul>
          <ul className="flex flex-col gap-0.5 border-t border-leaf/15 pt-3" aria-label="Integration">
            {atLeast(current.role, "developer") && (
              <>
                <RailLink to={`/w/${current.id}/keys`}>API keys</RailLink>
                <RailLink to={`/w/${current.id}/webhook`}>Webhook</RailLink>
              </>
            )}
            <RailLink to={`/w/${current.id}/api`}>API docs</RailLink>
            <RailLink to={`/w/${current.id}/usage`}>Usage</RailLink>
            {atLeast(current.role, "developer") && <RailLink to={`/w/${current.id}/audit`}>Audit log</RailLink>}
          </ul>
          <ul className="flex flex-col gap-0.5 border-t border-leaf/15 pt-3" aria-label="Workspace">
            <RailLink to={`/w/${current.id}/members`}>Members</RailLink>
            {atLeast(current.role, "admin") && <RailLink to={`/w/${current.id}/invitations`}>Invitations</RailLink>}
            {current.role === "owner" && current.billing && <RailLink to={`/w/${current.id}/billing`}>Billing</RailLink>}
            {atLeast(current.role, "admin") && <RailLink to={`/w/${current.id}/data`}>Data</RailLink>}
            <RailLink to={`/w/${current.id}/settings`}>Settings</RailLink>
          </ul>
        </div>
      )}
      <div className="mt-auto flex flex-col gap-1 border-t border-leaf/15 pt-4">
        <NavLink
          to="/account"
          className={({ isActive }) =>
            cx("rounded-field px-3 py-2 hover:bg-leaf/8", isActive && "bg-leaf/10")
          }
        >
          <span className="block truncate font-semibold">{me.user.name || "Your account"}</span>
          <span className="block truncate text-sm text-leaf/65">{me.user.email}</span>
        </NavLink>
        <button
          type="button"
          onClick={() => logout.mutate()}
          className="min-h-10 rounded-field px-3 text-left text-[0.95rem] text-leaf/80 hover:bg-leaf/8 hover:text-leaf"
        >
          Log out
        </button>
      </div>
    </nav>
  );
}

function RailLink({ to, end, children }: { to: string; end?: boolean; children: ReactNode }) {
  return (
    <li>
      <NavLink
        to={to}
        end={end}
        className={({ isActive }) =>
          cx(
            "relative flex min-h-10 items-center rounded-field px-3 text-[0.98rem] hover:bg-leaf/8 lg:min-h-9",
            isActive
              ? "bg-leaf/10 font-semibold text-leaf before:absolute before:top-2 before:bottom-2 before:left-0 before:w-1 before:rounded-full before:bg-jute"
              : "text-leaf/80",
          )
        }
      >
        {children}
      </NavLink>
    </li>
  );
}

function WorkspaceSwitcher({ workspaces, current }: { workspaces: Workspace[]; current?: Workspace }) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  const listId = useId();
  useEffect(() => {
    if (!open) return;
    const onDown = (e: MouseEvent) => {
      if (ref.current && !ref.current.contains(e.target as Node)) setOpen(false);
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setOpen(false);
        ref.current?.querySelector("button")?.focus();
      }
    };
    document.addEventListener("mousedown", onDown);
    document.addEventListener("keydown", onKey);
    return () => {
      document.removeEventListener("mousedown", onDown);
      document.removeEventListener("keydown", onKey);
    };
  }, [open]);
  return (
    <div ref={ref} className="relative">
      <button
        type="button"
        aria-expanded={open}
        aria-controls={listId}
        onClick={() => setOpen(!open)}
        className="flex w-full items-center justify-between gap-3 rounded-field border border-leaf/20 bg-leaf/6 px-3 py-2.5 text-left hover:bg-leaf/10"
      >
        <span className="min-w-0">
          <span className="block text-[0.8rem] text-leaf/60">Workspace</span>
          <span className="block truncate font-semibold">
            {current ? current.display_name : workspaces.length ? "Choose a workspace" : "None yet"}
          </span>
        </span>
        <svg viewBox="0 0 12 12" aria-hidden="true" className={cx("size-3 shrink-0 transition-transform", open && "rotate-180")}>
          <path d="M2 4.5 L6 8 L10 4.5" fill="none" stroke="currentColor" strokeWidth="1.6" />
        </svg>
      </button>
      {open && (
        <div
          id={listId}
          className="absolute inset-x-0 top-full z-40 mt-2 overflow-hidden rounded-field border border-line bg-leaf text-ink shadow-[0_18px_40px_-18px_rgba(15,59,44,0.6)]"
        >
          <ul className="max-h-72 overflow-y-auto py-1">
            {workspaces.map((w) => (
              <li key={w.id}>
                <Link
                  to={`/w/${w.id}`}
                  aria-current={w.id === current?.id ? "page" : undefined}
                  onClick={() => setOpen(false)}
                  className={cx(
                    "flex items-center justify-between gap-3 px-3 py-2 hover:bg-paddy",
                    w.id === current?.id && "bg-paddy font-semibold",
                  )}
                >
                  <span className="min-w-0 truncate">{w.display_name}</span>
                  <span className="shrink-0 text-sm text-moss capitalize">{w.role}</span>
                </Link>
              </li>
            ))}
          </ul>
          <Link
            to="/workspaces/new"
            onClick={() => setOpen(false)}
            className="block border-t border-line px-3 py-2.5 font-semibold text-bottle hover:bg-paddy"
          >
            Create a workspace
          </Link>
        </div>
      )}
    </div>
  );
}
