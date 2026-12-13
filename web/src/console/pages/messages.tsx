// Messages of any tenant, without their texts. Opening a text is a deliberate act, recorded in
// the tenant's audit log before the text is shown.

import { keepPreviousData, useInfiniteQuery, useMutation, useQuery } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link, useParams, useSearchParams } from "react-router";
import { isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { MESSAGE_STATUSES } from "../../api/types";
import {
  Button,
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
import { consoleApi } from "../api";
import { link, useTenants } from "./tenants";

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function MessageLookupPage() {
  const [params, setParams] = useSearchParams();
  const tenants = useTenants();
  const tenant = params.get("tenant") ?? "";
  const id = params.get("id") ?? "";
  const status = params.get("status") ?? "";
  const recipient = params.get("recipient") ?? "";
  const [draft, setDraft] = useState({ id, recipient });
  const [problem, setProblem] = useState<string | null>(null);
  const filters = { tenant: tenant || undefined, id: id || undefined, status: status || undefined, recipient: recipient || undefined };
  const enabled = Boolean(tenant || id);
  const messages = useInfiniteQuery({
    queryKey: ["console", "messages", filters],
    queryFn: ({ pageParam }) => consoleApi.messages({ ...filters, before: pageParam ?? undefined }),
    initialPageParam: null as string | null,
    getNextPageParam: (last) => last.next_before,
    placeholderData: keepPreviousData,
    enabled,
  });
  const set = (changes: Record<string, string>) => {
    const next = new URLSearchParams(params);
    for (const [k, v] of Object.entries(changes)) {
      if (v) next.set(k, v);
      else next.delete(k);
    }
    setParams(next);
  };
  const submit = (e: FormEvent) => {
    e.preventDefault();
    const lookup = draft.id.trim();
    if (lookup && !UUID.test(lookup)) {
      setProblem("A message id looks like 0b6f…-…: 36 characters.");
      return;
    }
    setProblem(null);
    set({ id: lookup, recipient: draft.recipient.trim() });
  };
  const rows = messages.data?.pages.flatMap((p) => p.messages) ?? [];
  const names = new Map((tenants.data ?? []).map((t) => [t.id, t.display_name]));
  return (
    <>
      <PageHeader title="Messages">
        Any tenant's messages, without their texts. Choose a tenant, or look a message up by its id.
      </PageHeader>
      <Panel className="mb-6">
        <form className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4" onSubmit={submit} noValidate>
          <Field label="Tenant">
            {(p) => (
              <Select {...p} value={tenant} onChange={(e) => set({ tenant: e.target.value })}>
                <option value="">Choose a tenant</option>
                {(tenants.data ?? []).map((t) => (
                  <option key={t.id} value={t.id}>
                    {t.display_name}
                  </option>
                ))}
              </Select>
            )}
          </Field>
          <Field label="Status">
            {(p) => (
              <Select {...p} value={status} onChange={(e) => set({ status: e.target.value })}>
                <option value="">Any</option>
                {MESSAGE_STATUSES.map((s) => (
                  <option key={s} value={s}>
                    {s}
                  </option>
                ))}
              </Select>
            )}
          </Field>
          <Field label="Recipient">
            {(p) => <Input {...p} inputMode="tel" value={draft.recipient} onChange={(e) => setDraft({ ...draft, recipient: e.target.value })} />}
          </Field>
          <Field label="Message id">
            {(p) => <Input {...p} value={draft.id} onChange={(e) => setDraft({ ...draft, id: e.target.value })} />}
          </Field>
          <div className="sm:col-span-2 lg:col-span-4">
            <Button type="submit" variant="secondary">
              Look up
            </Button>
          </div>
        </form>
      </Panel>
      {problem && <Notice tone="error" className="mb-4">{problem}</Notice>}
      {!enabled && <Empty title="Choose a tenant first">Or enter a message's id to find it in any tenant.</Empty>}
      {enabled && messages.isPending && <Spinner label="Loading messages" />}
      {messages.isError && <Notice tone="error">{errorMessage(messages.error)}</Notice>}
      {messages.data && rows.length === 0 && <Empty title="No message matches" />}
      {rows.length > 0 && (
        <Table caption="Messages">
          <thead>
            <tr>
              <th className={th}>Accepted</th>
              <th className={th}>Tenant</th>
              <th className={th}>To</th>
              <th className={th}>Status</th>
              <th className={cx(th, "text-right")}>Text</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((m) => (
              <tr key={m.id}>
                <td className={cx(td, "whitespace-nowrap")}>
                  <Link className={link} to={`/messages/${m.id}`}>
                    {formatDateTime(m.created_at)}
                  </Link>
                </td>
                <td className={td}>{names.get(m.tenant_id) ?? m.tenant_id}</td>
                <td className={cx(td, "font-mono")}>{m.to}</td>
                <td className={td}>
                  <StatusPill status={m.status} />
                  {m.error && <span className="block text-sm text-brick">{m.error}</span>}
                </td>
                <td className={cx(td, "text-right tabular-nums text-moss")}>{m.template ? "template" : `${m.text_length} characters`}</td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      {messages.hasNextPage && (
        <div className="mt-4">
          <Button variant="secondary" busy={messages.isFetchingNextPage} onClick={() => messages.fetchNextPage()}>
            Older messages
          </Button>
        </div>
      )}
    </>
  );
}

export function ConsoleMessagePage() {
  const { messageId = "" } = useParams();
  const page = useQuery({ queryKey: ["console", "message", messageId], queryFn: () => consoleApi.message(messageId) });
  const open = useMutation({ mutationFn: () => consoleApi.openText(messageId) });
  if (page.isPending) return <Spinner label="Loading the message" />;
  if (page.isError) {
    return isApiError(page.error, "not_found") ? (
      <>
        <PageHeader title="Message not found" />
        <Link className={link} to="/messages">
          Look up another
        </Link>
      </>
    ) : (
      <Notice tone="error">{errorMessage(page.error)}</Notice>
    );
  }
  const d = page.data;
  const m = d.message;
  return (
    <>
      <p className="text-moss">
        <Link className={link} to={`/tenants/${d.tenant.id}`}>
          {d.tenant.name}
        </Link>
      </p>
      <h1 className="mt-1 mb-6 flex flex-wrap items-center gap-3 text-[1.6rem] font-bold sm:text-[2rem]">
        Message to <span className="font-mono">{m.to}</span> <StatusPill status={m.status} />
      </h1>
      <div className="flex flex-col gap-6">
        <Panel title="Text" description="Hidden until you open it. Opening it is recorded in the tenant's audit log, which its members read.">
          {open.data ? (
            open.data.text !== null ? (
              <p className="rounded-field border border-line bg-white px-4 py-3 whitespace-pre-wrap break-words">{open.data.text}</p>
            ) : (
              <pre className="overflow-x-auto rounded-field border border-line bg-white px-4 py-3 text-sm">
                {JSON.stringify(open.data.template, null, 2)}
              </pre>
            )
          ) : (
            <div className="flex flex-wrap items-center gap-3">
              <Button variant="secondary" busy={open.isPending} onClick={() => open.mutate()}>
                Show the {d.template ? "template's parameters" : "text"}
              </Button>
              <span className="text-moss">{d.template ? `template ${d.template.name}` : `${d.text_length} characters`}</span>
            </div>
          )}
          {open.error && <Notice tone="error" className="mt-3">{errorMessage(open.error)}</Notice>}
        </Panel>
        <Panel title="Details">
          <dl className="grid gap-x-8 gap-y-2 sm:grid-cols-[11rem_1fr]">
            <dt className="text-moss">Id</dt>
            <dd className="font-mono text-sm break-all">{m.id}</dd>
            <dt className="text-moss">Accepted</dt>
            <dd>{formatDateTime(m.created_at)}</dd>
            <dt className="text-moss">Pool</dt>
            <dd>{m.pool}</dd>
            <dt className="text-moss">Number</dt>
            <dd>{m.session?.phone ?? "—"}</dd>
            <dt className="text-moss">Attempts</dt>
            <dd>{m.attempts}</dd>
            <dt className="text-moss">Queued by</dt>
            <dd>{d.queued_by.type === "api_key" ? `API key ${d.queued_by.prefix}…` : "the dashboard"}</dd>
            {m.error && (
              <>
                <dt className="text-moss">Error</dt>
                <dd className="text-brick">{m.error}</dd>
              </>
            )}
          </dl>
        </Panel>
        <Panel title="Timeline">
          <ol className="flex flex-col gap-2">
            {d.timeline.map((s, i) => (
              <li key={i} className="flex flex-wrap items-baseline gap-3">
                <StatusPill status={s.status} />
                <span className="text-moss">{formatDateTime(s.at)}</span>
                {s.note && <span>{s.note}</span>}
              </li>
            ))}
          </ol>
        </Panel>
        {d.attempts.length > 0 && (
          <Panel title="Attempts">
            <Table caption="Attempts">
              <thead>
                <tr>
                  <th className={th}>Started</th>
                  <th className={th}>Outcome</th>
                  <th className={th}>Detail</th>
                </tr>
              </thead>
              <tbody>
                {d.attempts.map((a, i) => (
                  <tr key={i}>
                    <td className={cx(td, "whitespace-nowrap")}>{formatDateTime(a.started_at)}</td>
                    <td className={td}>{a.outcome}</td>
                    <td className={cx(td, "text-moss")}>{a.detail ?? "—"}</td>
                  </tr>
                ))}
              </tbody>
            </Table>
          </Panel>
        )}
      </div>
    </>
  );
}
