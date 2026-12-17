// The message log, a message's page, inbound messages and the test send.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { atLeast, useInbound, useMe, useMessage, useMessages, useNumbers } from "../../api/queries";
import {
  MESSAGE_STATUSES,
  type MessageDetail,
  type MessageFilters,
  type WorkspaceEvent,
  type Workspace,
} from "../../api/types";
import {
  Button,
  CopyField,
  Empty,
  Field,
  Input,
  Notice,
  PageHeader,
  Panel,
  Select,
  Spinner,
  StatusPill,
  Table,
  cx,
  formatDateTime,
  td,
  th,
} from "../../ui";
import { Scoped, textLink } from "./scope";

// ---- the log -----------------------------------------------------------------------------------

const FILTER_KEYS = ["recipient", "status", "session", "since", "until", "idempotency_key", "id"] as const;

export function filtersFrom(params: URLSearchParams): MessageFilters {
  const out: MessageFilters = {};
  for (const k of FILTER_KEYS) {
    const v = params.get(k);
    if (v) out[k] = v;
  }
  return out;
}

/** A `datetime-local` value (the browser's time zone) as RFC 3339, or nothing. */
export function localToRfc3339(value: string): string | undefined {
  if (!value) return undefined;
  const d = new Date(value);
  return Number.isNaN(d.getTime()) ? undefined : d.toISOString();
}

function rfc3339ToLocal(value: string | undefined): string {
  if (!value) return "";
  const d = new Date(value);
  if (Number.isNaN(d.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

export function MessagesPage() {
  return <Scoped title="Messages" page={MessagesView} />;
}

function MessagesView({ workspace }: { workspace: Workspace }) {
  const [params, setParams] = useSearchParams();
  const filters = filtersFrom(params);
  const messages = useMessages(workspace.id, filters);
  const numbers = useNumbers(workspace.id);
  const [draft, setDraft] = useState<MessageFilters>(filters);
  const apply = (e: FormEvent) => {
    e.preventDefault();
    const next = new URLSearchParams();
    for (const k of FILTER_KEYS) {
      const v = draft[k]?.trim();
      if (v) next.set(k, v);
    }
    setParams(next);
  };
  const rows = messages.data?.pages.flatMap((p) => p.messages) ?? [];
  const filtered = Object.keys(filters).length > 0;
  // On a phone only the recipient and the status show until "More filters" is pressed (or one
  // of the others is in use).
  const [more, setMore] = useState(
    () => !!(filters.session || filters.since || filters.until || filters.idempotency_key || filters.id),
  );
  const extra = more ? "" : "max-sm:hidden";
  return (
    <>
      <PageHeader title="Messages">
        Every message this workspace sent, newest first.{" "}
        {atLeast(workspace.role, "admin")
          ? "Open one to see its text, its attempts and its events."
          : "Only admins and the owner see the texts; you see their length and first words."}
      </PageHeader>
      <Panel className="mb-6">
        <form onSubmit={apply} className="grid gap-4 sm:grid-cols-2 lg:grid-cols-3" aria-label="Filter messages">
          <Field label="Recipient">
            {(p) => (
              <Input {...p} inputMode="tel" placeholder="+8801712345678" value={draft.recipient ?? ""} onChange={(e) => setDraft({ ...draft, recipient: e.target.value })} />
            )}
          </Field>
          <Field label="Status">
            {(p) => (
              <Select {...p} value={draft.status ?? ""} onChange={(e) => setDraft({ ...draft, status: e.target.value })}>
                <option value="">Any</option>
                {MESSAGE_STATUSES.map((s) => (
                  <option key={s}>{s}</option>
                ))}
              </Select>
            )}
          </Field>
          <div className={extra}>
          <Field label="Number">
            {(p) => (
              <Select {...p} value={draft.session ?? ""} onChange={(e) => setDraft({ ...draft, session: e.target.value })}>
                <option value="">Any</option>
                {numbers.data?.sessions.map((n) => (
                  <option key={n.id} value={n.id}>
                    {n.phone ? `+${n.phone}` : n.name || n.id}
                  </option>
                ))}
              </Select>
            )}
          </Field>
          </div>
          <div className={extra}>
          <Field label="From">
            {(p) => (
              <Input {...p} type="datetime-local" value={rfc3339ToLocal(draft.since)} onChange={(e) => setDraft({ ...draft, since: localToRfc3339(e.target.value) })} />
            )}
          </Field>
          </div>
          <div className={extra}>
          <Field label="Until">
            {(p) => (
              <Input {...p} type="datetime-local" value={rfc3339ToLocal(draft.until)} onChange={(e) => setDraft({ ...draft, until: localToRfc3339(e.target.value) })} />
            )}
          </Field>
          </div>
          <div className={extra}>
          <Field label="Idempotency key">
            {(p) => <Input {...p} value={draft.idempotency_key ?? ""} onChange={(e) => setDraft({ ...draft, idempotency_key: e.target.value })} />}
          </Field>
          </div>
          <div className={extra}>
          <Field label="Message id">
            {(p) => <Input {...p} className="font-mono" value={draft.id ?? ""} onChange={(e) => setDraft({ ...draft, id: e.target.value })} />}
          </Field>
          </div>
          <div className="flex flex-wrap items-end gap-2 sm:col-span-2 lg:col-span-2">
            <Button type="submit">Show messages</Button>
            <Button variant="secondary" className="sm:hidden" aria-expanded={more} onClick={() => setMore(!more)}>
              {more ? "Fewer filters" : "More filters"}
            </Button>
            {filtered && (
              <Button
                variant="secondary"
                onClick={() => {
                  setDraft({});
                  setParams(new URLSearchParams());
                }}
              >
                Clear filters
              </Button>
            )}
            {!api.readOnly && (
              <a className={cx(textLink, "ml-auto self-center")} href={api.exportUrl(workspace.id, filters)} download>
                Download as CSV
              </a>
            )}
          </div>
        </form>
      </Panel>
      {messages.isError && <Notice tone="error">{errorMessage(messages.error)}</Notice>}
      {messages.isPending && <Spinner label="Loading messages" />}
      {messages.data && rows.length === 0 && (
        <Empty title={filtered ? "No message matches these filters" : "No messages yet"}>
          {filtered ? (
            "Change or clear the filters."
          ) : atLeast(workspace.role, "developer") ? (
            <>
              Send one with the API, or{" "}
              <Link className={textLink} to={`/w/${workspace.id}/send`}>
                send a test message
              </Link>
              .
            </>
          ) : (
            "Messages appear here once your applications send them."
          )}
        </Empty>
      )}
      {rows.length > 0 && (
        <Table caption="Messages">
          <thead>
            <tr>
              <th className={th}>Accepted</th>
              <th className={th}>To</th>
              <th className={th}>Status</th>
              <th className={th}>Text</th>
              <th className={th}>Number</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((m) => (
              <tr key={m.id} className="hover:bg-leaf">
                <td className={cx(td, "whitespace-nowrap")}>
                  <Link className={textLink} to={`/w/${workspace.id}/messages/${m.id}`}>
                    {formatDateTime(m.created_at)}
                  </Link>
                </td>
                <td className={cx(td, "whitespace-nowrap tabular-nums")}>+{m.to}</td>
                <td className={td}>
                  <StatusPill status={m.status} />
                </td>
                <td className={cx(td, "max-w-[22rem] text-moss")}>
                  {m.template ? (
                    <span>Template {m.template}</span>
                  ) : (
                    <span>
                      <span className="text-ink">{m.text_preview}</span>
                      {m.text_length > m.text_preview.length && "…"}{" "}
                      <span className="text-sm whitespace-nowrap">({m.text_length} characters)</span>
                    </span>
                  )}
                </td>
                <td className={cx(td, "whitespace-nowrap")}>{m.session?.phone ? `+${m.session.phone}` : "—"}</td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      {messages.hasNextPage && (
        <div className="mt-4">
          <Button variant="secondary" busy={messages.isFetchingNextPage} onClick={() => void messages.fetchNextPage()}>
            Show older messages
          </Button>
        </div>
      )}
    </>
  );
}

// ---- one message -------------------------------------------------------------------------------

export function MessagePage() {
  return <Scoped title="Message" page={MessageView} />;
}

function MessageView({ workspace }: { workspace: Workspace }) {
  const { messageId = "" } = useParams();
  const message = useMessage(workspace.id, messageId);
  return (
    <>
      <p className="mb-2">
        <Link className={textLink} to={`/w/${workspace.id}/messages`}>
          All messages
        </Link>
      </p>
      {message.isPending && <Spinner label="Loading the message" />}
      {message.isError &&
        (isApiError(message.error, "not_found") ? (
          <>
            <PageHeader title="Message not found" />
            <p>There is no such message in this workspace.</p>
          </>
        ) : (
          <Notice tone="error">{errorMessage(message.error)}</Notice>
        ))}
      {message.data && <MessageBody workspace={workspace} d={message.data} />}
    </>
  );
}

function MessageBody({ workspace, d }: { workspace: Workspace; d: MessageDetail }) {
  const m = d.message;
  return (
    <>
      <header className="mb-6 flex flex-wrap items-center gap-3">
        <h1 className="text-[1.6rem] font-bold sm:text-[2rem]">To +{m.to}</h1>
        <StatusPill status={m.status} />
      </header>
      <div className="flex flex-col gap-6">
        <Panel title="What was sent">
          {d.template ? (
            <div className="flex flex-col gap-2">
              <p>
                Template <span className="font-semibold">{d.template.name}</span> ({d.template.language})
              </p>
              {d.text_visible && d.template.components != null && (
                <pre className="overflow-x-auto rounded-field bg-white p-3 font-mono text-[0.85rem]">
                  {JSON.stringify(d.template.components, null, 2)}
                </pre>
              )}
            </div>
          ) : d.text_visible ? (
            <p className="rounded-field border border-line bg-white px-4 py-3 whitespace-pre-wrap">{d.text}</p>
          ) : (
            <p>
              <span className="text-ink">{d.text_preview}</span>
              {d.text_length > d.text_preview.length && "…"}{" "}
              <span className="text-moss">
                ({d.text_length} characters; only admins and the owner see the whole text)
              </span>
            </p>
          )}
          <dl className="mt-4 grid gap-x-8 gap-y-2 text-[0.95rem] sm:grid-cols-[11rem_1fr]">
            <dt className="text-moss">Message id</dt>
            <dd className="font-mono text-[0.85rem] break-all">{m.id}</dd>
            <dt className="text-moss">Queued by</dt>
            <dd>{d.queued_by.type === "api_key" ? `API key ${d.queued_by.prefix}` : "A test send in the dashboard"}</dd>
            {m.idempotency_key && (
              <>
                <dt className="text-moss">Idempotency key</dt>
                <dd className="font-mono text-[0.85rem] break-all">{m.idempotency_key}</dd>
              </>
            )}
            <dt className="text-moss">Pool</dt>
            <dd>{m.pool}</dd>
            <dt className="text-moss">Number</dt>
            <dd>{m.session?.phone ? `+${m.session.phone}` : "Not chosen yet"}</dd>
            {d.pinned && (
              <>
                <dt className="text-moss">Pinned</dt>
                <dd>Only to its number: an earlier attempt may have gone through.</dd>
              </>
            )}
            <dt className="text-moss">Expires</dt>
            <dd>{formatDateTime(m.expires_at)}</dd>
            {m.error && (
              <>
                <dt className="text-moss">Error</dt>
                <dd className="text-brick">{m.error}</dd>
              </>
            )}
          </dl>
        </Panel>

        <Panel title="Its way">
          <ol className="flex flex-col">
            {d.timeline.map((s, i) => (
              <li key={`${s.status}-${i}`} className="relative grid grid-cols-[1.5rem_1fr] gap-3 pb-4 last:pb-0">
                <span aria-hidden="true" className="relative flex justify-center">
                  <span className={cx("mt-1.5 size-3 rounded-full border-2 border-leaf", s.status === "failed" || s.status === "unknown" ? "bg-brick" : "bg-bottle")} />
                  {i < d.timeline.length - 1 && <span className="absolute top-5 bottom-[-0.25rem] w-0.5 bg-line" />}
                </span>
                <div>
                  <p>
                    <span className="font-semibold">{s.status}</span>{" "}
                    <span className="text-moss">{formatDateTime(s.at)}</span>
                  </p>
                  {s.note && <p className="text-[0.95rem] text-ink/85">{s.note}</p>}
                </div>
              </li>
            ))}
          </ol>
        </Panel>

        {d.attempts.length > 0 && (
          <Panel title="Attempts" description="Each time msgproxy handed the message to a number.">
            <Table caption="Attempts">
              <thead>
                <tr>
                  <th className={th}>Started</th>
                  <th className={th}>Number</th>
                  <th className={th}>Outcome</th>
                  <th className={th}>Took</th>
                  <th className={th}>Detail</th>
                </tr>
              </thead>
              <tbody>
                {d.attempts.map((a, i) => (
                  <tr key={i}>
                    <td className={cx(td, "whitespace-nowrap")}>{formatDateTime(a.started_at)}</td>
                    <td className={cx(td, "whitespace-nowrap")}>{a.session.phone ? `+${a.session.phone}` : "—"}</td>
                    <td className={td}>{a.outcome.replace(/_/g, " ")}</td>
                    <td className={cx(td, "tabular-nums")}>{a.duration_ms} ms</td>
                    <td className={cx(td, "text-moss")}>{a.detail ?? (a.http_status ? `HTTP ${a.http_status}` : "")}</td>
                  </tr>
                ))}
              </tbody>
            </Table>
          </Panel>
        )}

        <Panel
          title="Webhook events"
          description="What your endpoint was told about this message, and what it answered."
        >
          {d.events.length === 0 ? (
            <p className="text-moss">No events: the workspace had no endpoint for them, or none happened yet.</p>
          ) : (
            <ul className="flex flex-col gap-4">
              {d.events.map((e) => (
                <EventItem key={e.id} workspace={workspace} event={e} />
              ))}
            </ul>
          )}
        </Panel>
      </div>
    </>
  );
}

function EventItem({ workspace, event }: { workspace: Workspace; event: WorkspaceEvent }) {
  const qc = useQueryClient();
  const replay = useMutation({
    mutationFn: () => api.replayEvent(workspace.id, event.id),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["workspace", workspace.id] }),
  });
  const canReplay = atLeast(workspace.role, "developer");
  return (
    <li className="rounded-field border border-line bg-white p-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p>
          <span className="font-semibold">{event.type}</span>{" "}
          <span className="text-moss">
            {event.status}, {formatDateTime(event.created_at)}
          </span>
        </p>
        {canReplay && (
          <Button size="sm" variant="secondary" busy={replay.isPending} onClick={() => replay.mutate()}>
            Send again
          </Button>
        )}
      </div>
      {replay.isSuccess && (
        <p role="status" className="mt-1 text-sm text-bottle">
          Queued to be sent again.
        </p>
      )}
      {replay.error && <Notice tone="error" className="mt-2">{errorMessage(replay.error)}</Notice>}
      {event.log && event.log.length > 0 && (
        <ul className="mt-3 flex flex-col gap-1 text-[0.9rem]">
          {event.log.map((l, i) => (
            <li key={i} className="flex flex-wrap gap-x-3">
              <span className={l.success ? "text-bottle" : "text-brick"}>
                {l.success ? "Delivered" : "Failed"}
                {l.http_status ? ` (HTTP ${l.http_status})` : ""}
              </span>
              <span className="text-moss">
                {formatDateTime(l.started_at)}, {l.duration_ms} ms{l.replay > 0 ? ", sent again" : ""}
              </span>
              {(l.error || l.response_excerpt) && (
                <span className="w-full font-mono text-[0.8rem] break-all text-ink/80">{l.error ?? l.response_excerpt}</span>
              )}
            </li>
          ))}
        </ul>
      )}
    </li>
  );
}

// ---- inbound -----------------------------------------------------------------------------------

export function InboundPage() {
  return <Scoped title="Inbound" page={InboundView} />;
}

function InboundView({ workspace }: { workspace: Workspace }) {
  const inbound = useInbound(workspace.id);
  const rows = inbound.data?.pages.flatMap((p) => p.messages) ?? [];
  const receiving = inbound.data?.pages[0]?.receiving ?? false;
  return (
    <>
      <PageHeader title="Inbound">
        Messages people wrote to your numbers. msgproxy keeps them as events of your webhook
        endpoint, so they appear here only while the endpoint takes message.received, and for as
        long as events are kept.
      </PageHeader>
      {inbound.isPending && <Spinner label="Loading inbound messages" />}
      {inbound.isError && <Notice tone="error">{errorMessage(inbound.error)}</Notice>}
      {inbound.data && !receiving && (
        <Notice className="mb-6" title="Inbound messages are not being kept">
          {atLeast(workspace.role, "developer") ? (
            <>
              <Link className={textLink} to={`/w/${workspace.id}/webhook`}>
                Set a webhook endpoint
              </Link>{" "}
              that takes message.received to keep them.
            </>
          ) : (
            "A developer or admin can set a webhook endpoint that takes message.received."
          )}
        </Notice>
      )}
      {inbound.data && rows.length === 0 && <Empty title="No inbound messages yet" />}
      {rows.length > 0 && (
        <ul className="flex flex-col gap-3" aria-label="Inbound messages">
          {rows.map((m) => (
            <li key={m.event_id} className="rounded-panel border border-line bg-leaf p-4">
              <div className="flex flex-wrap items-baseline justify-between gap-2">
                <p className="font-semibold">
                  {m.sender_name ? `${m.sender_name}, ` : ""}
                  {m.from ? `+${m.from}` : m.chat_id ?? "Hidden number"}
                </p>
                <p className="text-sm text-moss">
                  {formatDateTime(m.received_at)}
                  {m.session?.phone ? `, to +${m.session.phone}` : ""}
                </p>
              </div>
              {m.text !== null ? (
                <p className="mt-1 whitespace-pre-wrap">{m.text}</p>
              ) : m.text_length > 0 ? (
                <p className="mt-1">
                  {m.text_preview}
                  {m.text_length > m.text_preview.length && "…"}{" "}
                  <span className="text-sm text-moss">({m.text_length} characters)</span>
                </p>
              ) : (
                <p className="mt-1 text-moss">{m.type ? `A ${m.type} message` : "No text"}</p>
              )}
            </li>
          ))}
        </ul>
      )}
      {inbound.hasNextPage && (
        <div className="mt-4">
          <Button variant="secondary" busy={inbound.isFetchingNextPage} onClick={() => void inbound.fetchNextPage()}>
            Show older messages
          </Button>
        </div>
      )}
    </>
  );
}

// ---- the test send -----------------------------------------------------------------------------

export function SendPage() {
  return <Scoped need="developer" title="Send a test message" page={SendView} />;
}

/** The `curl` that sends the same message through the API. */
export function curlFor(apiUrl: string, to: string, text: string) {
  const body = JSON.stringify({ to: to || "+8801712345678", text: text || "Hello from msgproxy" });
  return [
    `curl -X POST ${apiUrl.replace(/\/$/, "")}/v1/messages \\`,
    `  -H "Authorization: Bearer $MSGPROXY_KEY" \\`,
    `  -H "Content-Type: application/json" \\`,
    `  -H "Idempotency-Key: order-1234" \\`,
    `  -d '${body.replace(/'/g, "'\\''")}'`,
  ].join("\n");
}

function SendView({ workspace }: { workspace: Workspace }) {
  const me = useMe();
  const numbers = useNumbers(workspace.id);
  const navigate = useNavigate();
  const qc = useQueryClient();
  const [to, setTo] = useState("");
  const [text, setText] = useState("");
  const [pool, setPool] = useState("");
  const [key, setKey] = useState("");
  const send = useMutation({
    mutationFn: () => api.sendTest(workspace.id, { to, text, ...(pool ? { pool } : {}) }, key.trim() || undefined),
    onSuccess: async (m) => {
      await qc.invalidateQueries({ queryKey: ["workspace", workspace.id] });
      navigate(`/w/${workspace.id}/messages/${m.id}`);
    },
  });
  const apiUrl = me.data?.api_url ?? window.location.origin;
  return (
    <>
      <PageHeader title="Send a test message">
        It goes the way your applications&apos; messages go: it counts against your plan, and you
        follow it on its page.
      </PageHeader>
      <div className="grid grid-cols-[minmax(0,1fr)] gap-6 lg:grid-cols-[minmax(0,1fr)_minmax(0,1fr)]">
        <Panel>
          <form
            className="flex flex-col gap-5"
            onSubmit={(e) => {
              e.preventDefault();
              send.mutate();
            }}
          >
            {send.error && <Notice tone="error">{errorMessage(send.error)}</Notice>}
            <Field label="To" hint="In international format, for example +8801712345678.">
              {(p) => <Input {...p} required inputMode="tel" autoComplete="off" value={to} onChange={(e) => setTo(e.target.value)} />}
            </Field>
            <Field label="Text">
              {(p) => (
                <textarea
                  {...p}
                  required
                  rows={4}
                  maxLength={4096}
                  value={text}
                  onChange={(e) => setText(e.target.value)}
                  className="w-full rounded-field border border-line bg-white px-3 py-2 text-ink focus-visible:border-bottle"
                />
              )}
            </Field>
            {numbers.data && numbers.data.pools.length > 1 && (
              <Field label="Pool">
                {(p) => (
                  <Select {...p} value={pool} onChange={(e) => setPool(e.target.value)}>
                    <option value="">default</option>
                    {numbers.data.pools
                      .filter((x) => x !== "default")
                      .map((x) => (
                        <option key={x}>{x}</option>
                      ))}
                  </Select>
                )}
              </Field>
            )}
            <Field label="Idempotency key (optional)" hint="Sending again with the same key returns the first message instead of a new one.">
              {(p) => <Input {...p} value={key} onChange={(e) => setKey(e.target.value)} />}
            </Field>
            <div>
              <Button type="submit" busy={send.isPending} disabled={!to.trim() || !text.trim()}>
                Send message
              </Button>
            </div>
          </form>
        </Panel>
        <Panel title="The same with the API" description="With an API key of this workspace in MSGPROXY_KEY.">
          <pre aria-label="curl command" className="overflow-x-auto rounded-field bg-bottle p-4 font-mono text-[0.82rem] leading-relaxed text-leaf">
            {curlFor(apiUrl, to, text)}
          </pre>
          <div className="mt-3">
            <CopyField label="API address" value={`${apiUrl.replace(/\/$/, "")}/v1/messages`} />
          </div>
        </Panel>
      </div>
    </>
  );
}
