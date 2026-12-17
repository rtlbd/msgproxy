// The Console's overview: the figures of /metrics, for people without Grafana. What needs a
// person comes first: the queue's age, nodes with an open circuit, numbers that cannot send.

import { useQuery } from "@tanstack/react-query";
import { useId, useState } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { Notice, PageHeader, Panel, Spinner, Table, cx, formatCount, relativeTime, td, th } from "../../ui";
import { BACKUP_STATE_TITLE, consoleApi, duration, type Overview } from "../api";

/** Outcomes of a call to a node, in the order they are stacked; colours as the App's chart. */
export const OUTCOMES = [
  { key: "sent", label: "Sent", color: "#2e8b57" },
  { key: "ambiguous", label: "Answer lost", color: "#d6a419" },
  { key: "not_sent", label: "Not sent (retried)", color: "#2d6a8e" },
  { key: "rejected", label: "Rejected", color: "#c2412b" },
  { key: "unknown", label: "Unknown", color: "#7a4e8c" },
] as const;

export function OverviewBoard() {
  const overview = useQuery({ queryKey: ["console", "overview"], queryFn: consoleApi.overview, refetchInterval: 15_000 });
  return (
    <>
      <PageHeader title="Overview">
        The whole service at a glance, every tenant and node. Refreshed every 15 seconds.
      </PageHeader>
      {overview.isPending && <Spinner label="Loading the overview" />}
      {overview.isError && <Notice tone="error">{errorMessage(overview.error)}</Notice>}
      {overview.data && <Board o={overview.data} />}
    </>
  );
}

export function Figure({ label, value, note, alarm }: { label: string; value: string; note?: string; alarm?: boolean }) {
  return (
    <div
      className={cx(
        "rounded-field border-l-4 bg-leaf px-3 py-2.5 shadow-[0_1px_2px_rgba(15,59,44,0.05)] sm:px-4 sm:py-3",
        alarm ? "border-brick" : "border-line",
      )}
    >
      <p className="text-[0.8rem] leading-snug text-moss sm:text-[0.9rem]">{label}</p>
      <p
        className={cx(
          "font-display text-[1.5rem] leading-tight font-bold tabular-nums sm:text-[1.9rem]",
          alarm ? "text-brick" : "text-bottle",
        )}
      >
        {value}
      </p>
      {note && <p className="text-[0.8rem] leading-snug text-moss sm:text-sm">{note}</p>}
    </div>
  );
}

function Board({ o }: { o: Overview }) {
  const oldStuck = o.queue.oldest_due_secs >= 60;
  const backups = o.backups;
  return (
    <div className="flex flex-col gap-6">
      {backups.restore_to_review && (
        <Notice tone="warning" title={`Restored from a backup ${relativeTime(backups.restore_to_review)}`}>
          <p>
            Payments, sign-ups and messages of the time lost need a look.{" "}
            <Link className="font-semibold underline underline-offset-4" to="/backups">
              Go through the checklist
            </Link>
          </p>
        </Notice>
      )}
      {(backups.state === "failing" || backups.state === "off") && (
        <Notice tone={backups.state === "failing" ? "error" : "warning"} title={BACKUP_STATE_TITLE[backups.state]}>
          <p>
            {backups.state === "off"
              ? "This database is not backed up."
              : backups.problems.filter((p) => p.level === "failing")[0]?.text}{" "}
            <Link className="font-semibold underline underline-offset-4" to="/backups">
              See the backups
            </Link>
          </p>
        </Notice>
      )}
      <div className="grid grid-cols-2 gap-2.5 sm:gap-3 lg:grid-cols-4">
        <Figure
          label="Waiting to be sent"
          value={formatCount(o.queue.due)}
          note={o.queue.due ? `oldest waiting ${duration(o.queue.oldest_due_secs)}` : "nothing waiting"}
          alarm={oldStuck}
        />
        <Figure label="Sending now" value={formatCount(o.queue.sending)} note={`${formatCount(o.queue.queued)} queued in all`} />
        <Figure
          label="Nodes with an open circuit"
          value={`${o.nodes.open.length} of ${o.nodes.total}`}
          note={o.nodes.disabled.length ? `${o.nodes.disabled.length} not in use` : "all in use"}
          alarm={o.nodes.open.length > 0}
        />
        <Figure
          label="Numbers that cannot send"
          value={`${o.numbers.not_ready.length} of ${o.numbers.assigned}`}
          note={`${o.numbers.unassigned} waiting for a tenant`}
          alarm={o.numbers.not_ready.length > 0}
        />
      </div>
      <Panel title="Sends per minute" description="Calls to the nodes' send endpoints in the last 30 minutes, by what the node answered.">
        <SendsChart minutes={o.sends.minutes} />
      </Panel>
      <div className="grid gap-6 lg:grid-cols-2">
        <Panel title="Webhooks" description="Tenants' endpoints that fail or are paused, and events on their way.">
          <dl className="grid grid-cols-[1fr_auto] gap-y-1.5">
            <dt>Paused endpoints</dt>
            <dd className={cx("tabular-nums font-semibold", o.webhooks.paused > 0 && "text-brick")}>{o.webhooks.paused}</dd>
            <dt>Failing endpoints</dt>
            <dd className="tabular-nums font-semibold">{o.webhooks.failing}</dd>
            <dt>Events waiting</dt>
            <dd className="tabular-nums">{formatCount(o.webhooks.events_pending)}</dd>
            <dt>Events being delivered</dt>
            <dd className="tabular-nums">{formatCount(o.webhooks.events_delivering)}</dd>
          </dl>
          <p className="mt-3">
            <Link className="font-semibold text-bottle underline underline-offset-4" to="/webhooks">
              See the endpoints
            </Link>
          </p>
        </Panel>
        <Panel title="Tenants">
          <dl className="grid grid-cols-[1fr_auto] gap-y-1.5">
            <dt>Tenants</dt>
            <dd className="tabular-nums font-semibold">{o.tenants.total}</dd>
            <dt>Suspended</dt>
            <dd className={cx("tabular-nums font-semibold", o.tenants.suspended > 0 && "text-brick")}>{o.tenants.suspended}</dd>
          </dl>
          <p className="mt-3">
            <Link className="font-semibold text-bottle underline underline-offset-4" to="/tenants">
              See the tenants
            </Link>
          </p>
        </Panel>
      </div>
      {o.nodes.open.length > 0 && (
        <Panel title="Open circuits" tone="danger">
          <Table caption="Nodes with an open circuit">
            <thead>
              <tr>
                <th className={th}>Node</th>
                <th className={th}>Failures in a row</th>
                <th className={th}>Open until</th>
                <th className={th}>Last error</th>
              </tr>
            </thead>
            <tbody>
              {o.nodes.open.map((n) => (
                <tr key={n.name}>
                  <td className={cx(td, "font-semibold")}>{n.name}</td>
                  <td className={td}>{n.consecutive_failures}</td>
                  <td className={td}>{relativeTime(n.circuit_open_until)}</td>
                  <td className={cx(td, "text-moss")}>{n.last_error ?? "—"}</td>
                </tr>
              ))}
            </tbody>
          </Table>
        </Panel>
      )}
      {o.numbers.not_ready.length > 0 && (
        <Panel title="Numbers that cannot send">
          <Table caption="Assigned numbers that cannot send">
            <thead>
              <tr>
                <th className={th}>Number</th>
                <th className={th}>Node</th>
                <th className={th}>Why</th>
              </tr>
            </thead>
            <tbody>
              {o.numbers.not_ready.map((s) => (
                <tr key={s.id}>
                  <td className={td}>{s.phone ?? s.remote_id}</td>
                  <td className={td}>{s.node}</td>
                  <td className={cx(td, "text-moss")}>{s.reasons.join(", ") || s.status}</td>
                </tr>
              ))}
            </tbody>
          </Table>
        </Panel>
      )}
    </div>
  );
}

const H = 160;

/** Stacked columns, one a minute; the legend and a table repeat every value in words. */
export function SendsChart({ minutes }: { minutes: Overview["sends"]["minutes"] }) {
  const [hover, setHover] = useState<number | null>(null);
  const titleId = useId();
  const totals = minutes.map((m) => Object.values(m.by_outcome).reduce((a, b) => a + b, 0));
  const max = Math.max(1, ...totals);
  const w = 100 / Math.max(minutes.length, 1);
  const shown = hover ?? minutes.length - 1;
  const at = minutes[shown];
  const label = (iso: string) => new Date(iso).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" });
  return (
    <figure className="flex flex-col gap-3">
      <figcaption id={titleId} className="sr-only">
        Sends per minute over the last {minutes.length} minutes, by outcome
      </figcaption>
      <ul className="flex flex-wrap gap-x-5 gap-y-1 text-[0.9rem]" aria-label="Legend">
        {OUTCOMES.map((o) => (
          <li key={o.key} className="inline-flex items-center gap-2">
            <span aria-hidden="true" className="inline-block size-3 rounded-[3px]" style={{ background: o.color }} />
            {o.label}
          </li>
        ))}
      </ul>
      <svg
        viewBox={`0 0 100 ${H}`}
        preserveAspectRatio="none"
        role="img"
        aria-labelledby={titleId}
        className="h-40 w-full"
        onMouseLeave={() => setHover(null)}
      >
        <line x1={0} x2={100} y1={H - 0.5} y2={H - 0.5} stroke="#c7d2c1" strokeWidth={1} vectorEffect="non-scaling-stroke" />
        {minutes.map((m, i) => {
          let y = H;
          return (
            <g key={m.minute} onMouseEnter={() => setHover(i)}>
              <rect x={i * w} y={0} width={w} height={H} fill={hover === i ? "#e6ece2" : "transparent"} />
              {OUTCOMES.map((o) => {
                const n = m.by_outcome[o.key] ?? 0;
                if (!n) return null;
                const h = (n / max) * (H - 8);
                y -= h;
                return <rect key={o.key} x={i * w + w * 0.15} y={y} width={w * 0.7} height={h} fill={o.color} />;
              })}
            </g>
          );
        })}
      </svg>
      {at && (
        <p className="text-sm text-moss" aria-live="polite">
          {label(at.minute)}: {totals[shown] ? OUTCOMES.filter((o) => at.by_outcome[o.key]).map((o) => `${at.by_outcome[o.key]} ${o.label.toLowerCase()}`).join(", ") : "no sends"}
          . The busiest minute had {formatCount(Math.max(0, ...totals))}.
        </p>
      )}
    </figure>
  );
}
