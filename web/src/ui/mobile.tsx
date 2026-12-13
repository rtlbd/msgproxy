// The frame's pieces for phones: a slim top bar, the navigation as a drawer over the page, and a
// tab bar along the bottom for the pages used most. From `lg` up none of it shows: the rail
// stands beside the page instead.

import { useEffect, type ReactNode } from "react";
import { NavLink } from "react-router";
import { cx } from "./index";

/** Stroke icons, 24 units, drawn in the text colour. */
const PATHS: Record<IconName, ReactNode> = {
  home: (
    <>
      <path d="M4 10.5 12 4l8 6.5V19a1 1 0 0 1-1 1h-4.5v-5.5h-5V20H5a1 1 0 0 1-1-1z" />
    </>
  ),
  messages: (
    <>
      <path d="M5 5h14a1 1 0 0 1 1 1v9.5a1 1 0 0 1-1 1H10l-4.5 3.5v-3.5H5a1 1 0 0 1-1-1V6a1 1 0 0 1 1-1z" />
      <path d="M8 9.5h8M8 12.5h5" />
    </>
  ),
  numbers: (
    <>
      <rect x="7" y="3" width="10" height="18" rx="2" />
      <path d="M11 17.5h2" />
    </>
  ),
  send: (
    <>
      <path d="M20 4 3.5 10.5l6.5 3 3 6.5z" />
      <path d="m10 13.5 4-4" />
    </>
  ),
  usage: (
    <>
      <path d="M5 20V11M12 20V5M19 20v-6" />
    </>
  ),
  menu: (
    <>
      <path d="M4 7h16M4 12h16M4 17h16" />
    </>
  ),
  close: (
    <>
      <path d="M6 6l12 12M18 6 6 18" />
    </>
  ),
  tenants: (
    <>
      <path d="M4 20V8l6-3v15M10 20h10V10l-6-2" />
      <path d="M13.5 12.5h3M13.5 15.5h3M6.5 11h1M6.5 14h1" />
    </>
  ),
  nodes: (
    <>
      <rect x="4" y="4" width="16" height="6" rx="1.5" />
      <rect x="4" y="14" width="16" height="6" rx="1.5" />
      <path d="M7.5 7h.01M7.5 17h.01" />
    </>
  ),
};

export type IconName =
  | "home"
  | "messages"
  | "numbers"
  | "send"
  | "usage"
  | "menu"
  | "close"
  | "tenants"
  | "nodes";

export function Icon({ name, className }: { name: IconName; className?: string }) {
  return (
    <svg
      viewBox="0 0 24 24"
      aria-hidden="true"
      fill="none"
      stroke="currentColor"
      strokeWidth="1.8"
      strokeLinecap="round"
      strokeLinejoin="round"
      className={cx("size-6", className)}
    >
      {PATHS[name]}
    </svg>
  );
}

/**
 * While the drawer is open on a phone: the page behind does not scroll, and Escape closes it.
 * From `lg` up the drawer is the rail and nothing is locked.
 */
export function useDrawer(open: boolean, close: () => void) {
  useEffect(() => {
    if (!open) return;
    const wide = window.matchMedia?.("(min-width: 64rem)").matches;
    const root = document.documentElement;
    const before = root.style.overflow;
    if (!wide) root.style.overflow = "hidden";
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") close();
    };
    document.addEventListener("keydown", onKey);
    return () => {
      root.style.overflow = before;
      document.removeEventListener("keydown", onKey);
    };
  }, [open, close]);
}

/** The classes that make a rail a drawer on phones: fixed at the left, slid away when closed. */
export function drawerClass(open: boolean) {
  return cx(
    "max-lg:fixed max-lg:inset-y-0 max-lg:left-0 max-lg:z-50 max-lg:w-[min(20rem,86vw)] max-lg:overflow-y-auto max-lg:overscroll-contain",
    "max-lg:pb-[max(1.25rem,env(safe-area-inset-bottom))] max-lg:shadow-[12px_0_40px_-12px_rgba(0,0,0,0.45)]",
    "max-lg:transition-[translate,visibility] max-lg:duration-200 max-lg:ease-out",
    !open && "max-lg:invisible max-lg:-translate-x-full",
  );
}

/** The dimmed page behind the open drawer; a tap on it closes the drawer. */
export function Backdrop({ open, onClose }: { open: boolean; onClose: () => void }) {
  return (
    <div
      aria-hidden="true"
      onClick={onClose}
      className={cx(
        "fixed inset-0 z-40 bg-black/45 backdrop-blur-[2px] transition-opacity duration-200 lg:hidden",
        open ? "opacity-100" : "pointer-events-none opacity-0",
      )}
    />
  );
}

/** The slim bar on top of a phone's screen: the brand, and the button that opens the drawer. */
export function TopBar({
  brand,
  open,
  onToggle,
  controls,
  tone,
}: {
  brand: ReactNode;
  open: boolean;
  onToggle: () => void;
  controls: string;
  tone: "bottle" | "night";
}) {
  return (
    <div
      className={cx(
        "sticky top-0 z-30 flex items-center justify-between gap-3 px-4 pt-[max(0.6rem,env(safe-area-inset-top))] pb-2.5 text-leaf backdrop-blur-md lg:hidden",
        tone === "bottle" ? "bg-bottle/95" : "bg-night/95",
      )}
    >
      {brand}
      <button
        type="button"
        aria-expanded={open}
        aria-controls={controls}
        aria-label={open ? "Close the menu" : "Open the menu"}
        onClick={onToggle}
        className="grid size-11 place-items-center rounded-full hover:bg-leaf/10"
      >
        <Icon name={open ? "close" : "menu"} />
      </button>
    </div>
  );
}

export interface Tab {
  to: string;
  label: string;
  icon: IconName;
  end?: boolean;
}

/**
 * The tab bar along the bottom of a phone's screen: up to four pages and "More", which opens the
 * drawer with every page.
 */
export function TabBar({
  tabs,
  onMore,
  moreOpen,
  controls,
  label,
}: {
  tabs: Tab[];
  onMore: () => void;
  moreOpen: boolean;
  controls: string;
  label: string;
}) {
  const item =
    "relative flex min-h-14 flex-col items-center justify-center gap-0.5 rounded-xl px-1 text-[0.72rem] font-semibold tracking-wide";
  return (
    <nav
      aria-label={label}
      className="fixed inset-x-0 bottom-0 z-30 border-t border-line/80 bg-leaf/92 px-2 pt-1.5 pb-[max(0.4rem,env(safe-area-inset-bottom))] shadow-[0_-8px_24px_-16px_rgba(15,59,44,0.35)] backdrop-blur-md lg:hidden"
    >
      <ul className="mx-auto grid max-w-md" style={{ gridTemplateColumns: `repeat(${tabs.length + 1}, minmax(0, 1fr))` }}>
        {tabs.map((t) => (
          <li key={t.to}>
            <NavLink
              to={t.to}
              end={t.end}
              className={({ isActive }) =>
                cx(item, isActive ? "text-bottle" : "text-moss hover:text-ink")
              }
            >
              {({ isActive }) => (
                <>
                  <span
                    className={cx(
                      "grid h-8 w-12 place-items-center rounded-full transition-colors",
                      isActive && "bg-bottle/10",
                    )}
                  >
                    <Icon name={t.icon} className="size-[1.35rem]" />
                  </span>
                  {t.label}
                </>
              )}
            </NavLink>
          </li>
        ))}
        <li>
          <button
            type="button"
            onClick={onMore}
            aria-expanded={moreOpen}
            aria-controls={controls}
            className={cx(item, "w-full text-moss hover:text-ink")}
          >
            <span className="grid h-8 w-12 place-items-center rounded-full">
              <Icon name="menu" className="size-[1.35rem]" />
            </span>
            More
          </button>
        </li>
      </ul>
    </nav>
  );
}
