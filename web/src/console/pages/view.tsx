// "View as tenant": the App's own pages for one workspace, as a viewer sees them, read-only,
// under a banner that says so. Every page opened is recorded in the tenant's audit log.

import { Link, NavLink, Outlet, useParams } from "react-router";
import { useWorkspace } from "../../api/queries";
import { cx } from "../../ui";
import { Mark } from "../../ui/brand";

const PAGES: { to: string; label: string; end?: boolean }[] = [
  { to: "", label: "Overview", end: true },
  { to: "/numbers", label: "Numbers" },
  { to: "/messages", label: "Messages" },
  { to: "/inbound", label: "Inbound" },
  { to: "/usage", label: "Usage" },
  { to: "/members", label: "Members" },
];

export function ViewAsFrame() {
  const { workspaceId = "" } = useParams();
  const workspace = useWorkspace(workspaceId);
  const name = workspace.data?.display_name ?? "this workspace";
  return (
    <div className="min-h-dvh border-t-4 border-jute">
      <div
        role="note"
        aria-label="Read-only view"
        className="sticky top-0 z-30 bg-night text-leaf"
      >
        <div className="h-2 bg-[repeating-linear-gradient(135deg,var(--color-jute)_0_12px,var(--color-night)_12px_24px)]" aria-hidden="true" />
        <div className="flex flex-wrap items-center justify-between gap-3 px-5 py-3 sm:px-8">
          <p className="flex items-center gap-2">
            <Mark className="size-6 text-jute" />
            <span>
              <span className="font-semibold">Viewing {name} as a viewer, read-only.</span>{" "}
              <span className="text-leaf/70">Each page you open is recorded in its audit log.</span>
            </span>
          </p>
          <Link
            to={`/tenants/${workspaceId}`}
            className="rounded-field border border-leaf/30 px-3 py-1.5 font-semibold hover:bg-leaf/10"
          >
            Back to the Console
          </Link>
        </div>
        <nav aria-label="The workspace's pages" className="flex gap-1 overflow-x-auto px-3 pb-2 sm:px-6">
          {PAGES.map((p) => (
            <NavLink
              key={p.label}
              to={`/w/${workspaceId}${p.to}`}
              end={p.end}
              className={({ isActive }) =>
                cx(
                  "rounded-field px-3 py-1.5 whitespace-nowrap text-[0.95rem] hover:bg-leaf/8",
                  isActive ? "bg-leaf/12 font-semibold text-jute-soft" : "text-leaf/75",
                )
              }
            >
              {p.label}
            </NavLink>
          ))}
        </nav>
      </div>
      <main id="main" tabIndex={-1} className="min-w-0 px-5 py-8 sm:px-8 lg:px-12">
        <div className="max-w-[56rem]">
          <Outlet />
        </div>
      </main>
    </div>
  );
}
