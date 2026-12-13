// A workspace's home: is it getting messages through, and is anything in the way?

import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { atLeast, useOverview } from "../../api/queries";
import type { EndpointState, NumberView, Overview, Workspace } from "../../api/types";
import { DailyChart, GROUPS, grouped } from "../../ui/chart";
import { Meter, Notice, PageHeader, Panel, Spinner, cx, formatCount, formatDateTime, relativeTime } from "../../ui";
import { Scoped, textLink } from "./scope";

export function OverviewPage() {
  return <Scoped title="Overview" page={OverviewView} />;
}

function OverviewView({ workspace }: { workspace: Workspace }) {
  const overview = useOverview(workspace.id);
  return (
    <>
      <PageHeader title={workspace.display_name}>How your messages are doing, today and over the last 30 days.</PageHeader>
      {overview.isPending && <Spinner label="Loading the overview" />}
      {overview.isError && <Notice tone="error">{errorMessage(overview.error)}</Notice>}
      {overview.data && <Body workspace={workspace} o={overview.data} />}
    </>
  );
}

function Body({ workspace, o }: { workspace: Workspace; o: Overview }) {
  const today = grouped(o.today.by_status);
  const base = `/w/${workspace.id}`;
  return (
    <div className="flex flex-col gap-6">
      <section aria-label="Today" className="flex flex-col gap-5 rounded-panel border border-line bg-leaf p-5 sm:p-6">
        <div className="flex flex-wrap items-end justify-between gap-x-10 gap-y-4">
          <div>
            <p className="text-[0.95rem] text-moss">Messages accepted today (UTC)</p>
            <p className="font-display text-[3.4rem] leading-none font-bold text-bottle">{formatCount(o.today.accepted)}</p>
          </div>
          <dl className="grid grid-cols-3 gap-x-6 gap-y-1">
            {GROUPS.map((g) => (
              <div key={g.key} className="flex flex-col">
                <dt className="inline-flex items-center gap-1.5 text-[0.85rem] text-moss">
                  <span aria-hidden="true" className="inline-block size-2.5 rounded-[2px]" style={{ background: g.color }} />
                  {g.label}
                </dt>
                <dd className="text-[1.4rem] font-semibold text-ink">{formatCount(today[g.key])}</dd>
              </div>
            ))}
          </dl>
        </div>
        <p className="text-sm text-moss">
          This month: {formatCount(o.month.accepted)} accepted. Counts by status are{" "}
          {o.stats_updated_at ? `from ${relativeTime(o.stats_updated_at)}` : "not counted yet"} and are refreshed about every{" "}
          {o.stats_interval_secs >= 120 ? `${Math.round(o.stats_interval_secs / 60)} minutes` : "minute"}.
        </p>
      </section>

      <Panel title="Last 30 days" description="Every message accepted each day, by what became of it so far.">
        <DailyChart days={o.chart.days} />
      </Panel>

      <div className="grid gap-6 md:grid-cols-2">
        <Panel
          title="Numbers"
          actions={
            <Link className={textLink} to={`${base}/numbers`}>
              All numbers
            </Link>
          }
        >
          {o.numbers.total === 0 ? (
            <p className="text-[0.95rem] text-moss">
              No numbers yet.{" "}
              {atLeast(workspace.role, "admin") ? (
                <Link className={textLink} to={`${base}/numbers`}>
                  Add one
                </Link>
              ) : (
                "An admin can add one."
              )}
            </p>
          ) : (
            <>
              <p className="text-ink">
                <span className="text-[1.4rem] font-semibold">{o.numbers.ready}</span> of {o.numbers.total} ready to send
              </p>
              <Attention numbers={o.numbers.attention} base={base} />
            </>
          )}
        </Panel>
        <Panel
          title="Webhook"
          actions={
            atLeast(workspace.role, "developer") ? (
              <Link className={textLink} to={`${base}/webhook`}>
                Endpoint and deliveries
              </Link>
            ) : undefined
          }
        >
          <EndpointHealth state={o.webhook.state} />
          {o.webhook.url && <p className="mt-2 font-mono text-[0.85rem] break-all text-moss">{o.webhook.url}</p>}
          {o.webhook.paused_until && (
            <p className="mt-2 text-[0.95rem]">Paused until {formatDateTime(o.webhook.paused_until)}.</p>
          )}
          {o.webhook.last_error && o.webhook.state !== "healthy" && (
            <p className="mt-2 text-[0.95rem] text-brick">Last error: {o.webhook.last_error}</p>
          )}
          {o.webhook.last_success_at && (
            <p className="mt-2 text-sm text-moss">Last delivered {relativeTime(o.webhook.last_success_at)}.</p>
          )}
        </Panel>
      </div>

      <Panel
        title="Plan limits"
        description={`On the ${o.usage.plan} plan. Days and months are counted in UTC.`}
        actions={
          <Link className={textLink} to={`${base}/usage`}>
            Usage
          </Link>
        }
      >
        <div className="grid gap-5 sm:grid-cols-2">
          <Meter label="Messages today" used={o.usage.messages.day.used} limit={o.usage.messages.day.limit} />
          <Meter label="Messages this month" used={o.usage.messages.month.used} limit={o.usage.messages.month.limit} />
          <Meter label="Waiting to be sent" used={o.usage.queue.waiting} limit={o.usage.queue.limit} />
          <Meter label="Numbers" used={o.usage.sessions.used} limit={o.usage.sessions.limit} />
        </div>
      </Panel>
    </div>
  );
}

function Attention({ numbers, base }: { numbers: NumberView[]; base: string }) {
  if (numbers.length === 0) {
    return <p className="mt-2 text-[0.95rem] text-moss">Nothing needs your attention.</p>;
  }
  return (
    <ul className="mt-3 flex flex-col gap-3" aria-label="Numbers that need attention">
      {numbers.map((n) => (
        <li key={n.id} className="border-l-4 border-jute pl-3">
          <Link className={textLink} to={`${base}/numbers#${n.id}`}>
            {n.phone ? `+${n.phone}` : n.name || "A number not linked yet"}
          </Link>
          <ul className="text-[0.95rem] text-ink/90">
            {n.explanations.map((e) => (
              <li key={e.code}>{e.text}</li>
            ))}
          </ul>
        </li>
      ))}
    </ul>
  );
}

const ENDPOINT_WORDS: Record<EndpointState, { text: string; tone: string }> = {
  none: { text: "No endpoint set: events are not sent anywhere.", tone: "text-moss" },
  disabled: { text: "Turned off: events are kept but not sent.", tone: "text-moss" },
  paused: { text: "Paused after failures; msgproxy tries again later.", tone: "text-brick" },
  failing: { text: "Failing: the last request did not succeed.", tone: "text-brick" },
  healthy: { text: "Healthy: events are getting through.", tone: "text-bottle" },
};

export function EndpointHealth({ state }: { state: EndpointState }) {
  const w = ENDPOINT_WORDS[state];
  return (
    <p className={cx("inline-flex items-center gap-2 font-semibold", w.tone)}>
      <span aria-hidden="true" className={cx("inline-block size-2.5 rounded-full", state === "healthy" ? "bg-bottle" : state === "none" || state === "disabled" ? "bg-moss/50" : "bg-brick")} />
      {w.text}
    </p>
  );
}
