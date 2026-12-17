// API keys, the webhook endpoint with its delivery log, usage and the audit log.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent, type ReactNode } from "react";
import { Link, useNavigate } from "react-router";
import { api } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { keys, useApiKeys, useAuditLog, useDeliveries, useUsage, useWebhook } from "../../api/queries";
import type { ApiKey, AuditRecord, Endpoint, WebhookInfo, Workspace } from "../../api/types";
import { holdKey } from "../../lib/heldKey";
import type { DocsLinkState } from "./apidocs";
import {
  Button,
  ConfirmDialog,
  CopyField,
  Empty,
  Field,
  Input,
  Meter,
  Notice,
  PageHeader,
  Panel,
  Select,
  Spinner,
  Table,
  cx,
  formatDateTime,
  relativeTime,
  td,
  th,
} from "../../ui";
import { EndpointHealth } from "./overview";
import { Scoped, textLink } from "./scope";

// ---- API keys ----------------------------------------------------------------------------------

export function ApiKeysPage() {
  return <Scoped need="developer" title="API keys" page={ApiKeysView} />;
}

function ApiKeysView({ workspace }: { workspace: Workspace }) {
  const list = useApiKeys(workspace.id);
  const qc = useQueryClient();
  const [name, setName] = useState("");
  const [created, setCreated] = useState<ApiKey | null>(null);
  const [revoking, setRevoking] = useState<ApiKey | null>(null);
  const navigate = useNavigate();
  const docs = `/w/${workspace.id}/api`;
  const refresh = () => qc.invalidateQueries({ queryKey: keys.apiKeys(workspace.id) });
  const create = useMutation({
    mutationFn: () => api.createApiKey(workspace.id, name.trim()),
    onSuccess: async (k) => {
      setCreated(k);
      setName("");
      await refresh();
    },
  });
  const revoke = useMutation({
    mutationFn: (k: ApiKey) => api.revokeApiKey(workspace.id, k.id),
    onSuccess: async () => {
      setRevoking(null);
      await refresh();
    },
  });
  return (
    <>
      <PageHeader title="API keys">
        Your applications send messages with these. Give each application its own key, so you can
        revoke one without stopping the others.
      </PageHeader>
      <div className="flex flex-col gap-6">
        <Panel title="Create a key">
          <form
            className="flex flex-col gap-4 sm:flex-row sm:items-end"
            onSubmit={(e: FormEvent) => {
              e.preventDefault();
              create.mutate();
            }}
          >
            <div className="flex-1">
              <Field label="Name" hint="What uses it, for example Shop backend." error={create.error ? errorMessage(create.error) : null}>
                {(p) => <Input {...p} required maxLength={100} value={name} onChange={(e) => setName(e.target.value)} />}
              </Field>
            </div>
            <Button type="submit" busy={create.isPending} disabled={!name.trim()}>
              Create key
            </Button>
          </form>
          {created?.key && (
            <div className="mt-5 flex flex-col gap-2 rounded-field border border-jute bg-jute-soft/60 p-4" role="status">
              <p className="font-semibold">Copy the key for {created.name} now: it is not shown again.</p>
              <CopyField label="New API key" value={created.key} />
              <div className="flex flex-wrap gap-2">
                <Button
                  size="sm"
                  onClick={() => {
                    // In memory only: the docs page reads it from there, never from the URL.
                    holdKey(workspace.id, created.key!);
                    navigate(docs);
                  }}
                >
                  Open API docs with this key
                </Button>
                <Button variant="quiet" size="sm" onClick={() => setCreated(null)}>
                  I have stored it
                </Button>
              </div>
            </div>
          )}
        </Panel>
        {list.isPending && <Spinner label="Loading keys" />}
        {list.isError && <Notice tone="error">{errorMessage(list.error)}</Notice>}
        {list.data && list.data.length === 0 && <Empty title="No keys yet">Create one above for your first application.</Empty>}
        {list.data && list.data.length > 0 && (
          <Table caption="API keys">
            <thead>
              <tr>
                <th className={th}>Name</th>
                <th className={th}>Key</th>
                <th className={th}>Created</th>
                <th className={th}>Last used</th>
                <th className={th}>
                  <span className="sr-only">Actions</span>
                </th>
              </tr>
            </thead>
            <tbody>
              {list.data.map((k) => (
                <tr key={k.id}>
                  <td className={cx(td, "font-semibold")}>{k.name}</td>
                  <td className={cx(td, "font-mono text-[0.88rem] whitespace-nowrap")}>{k.prefix}…</td>
                  <td className={td}>
                    {formatDateTime(k.created_at)}
                    <span className="block text-sm text-moss">
                      {k.created_by ? `by ${k.created_by.email ?? "a former member"}` : "by the operator"}
                    </span>
                  </td>
                  <td className={cx(td, "whitespace-nowrap")}>{k.last_used_at ? relativeTime(k.last_used_at) : "Never"}</td>
                  <td className={cx(td, "text-right whitespace-nowrap")}>
                    <span className="inline-flex flex-wrap justify-end gap-2">
                      <Button
                        size="sm"
                        variant="secondary"
                        aria-label={`API docs with ${k.name}`}
                        onClick={() => navigate(docs, { state: { keyName: k.name, prefix: k.prefix } satisfies DocsLinkState })}
                      >
                        Docs
                      </Button>
                      <Button size="sm" variant="secondary" onClick={() => setRevoking(k)}>
                        Revoke
                      </Button>
                    </span>
                  </td>
                </tr>
              ))}
            </tbody>
          </Table>
        )}
      </div>
      <ConfirmDialog
        open={revoking !== null}
        title={`Revoke ${revoking?.name ?? "the key"}?`}
        confirmLabel="Revoke key"
        busy={revoke.isPending}
        error={revoke.error ? errorMessage(revoke.error) : null}
        onConfirm={() => revoking && revoke.mutate(revoking)}
        onClose={() => setRevoking(null)}
      >
        Requests with {revoking?.prefix}… are refused from now on. This cannot be undone.
      </ConfirmDialog>
    </>
  );
}

// ---- webhook -----------------------------------------------------------------------------------

export function WebhookPage() {
  return <Scoped need="developer" title="Webhook" page={WebhookView} />;
}

function WebhookView({ workspace }: { workspace: Workspace }) {
  const info = useWebhook(workspace.id);
  // Kept here: saving the endpoint reloads (and so remounts) the form.
  const [secret, setSecret] = useState<{ value: string; from: "form" | "tools" } | null>(null);
  return (
    <>
      <PageHeader title="Webhook">
        msgproxy tells your endpoint what becomes of each message, and passes on the messages
        people send you. Each request is signed with the endpoint&apos;s secret.
      </PageHeader>
      {info.isPending && <Spinner label="Loading the endpoint" />}
      {info.isError && <Notice tone="error">{errorMessage(info.error)}</Notice>}
      {info.data && (
        <div className="flex flex-col gap-6">
          {secret?.from === "form" && <SecretShown secret={secret.value} onDone={() => setSecret(null)} />}
          <EndpointForm
            key={info.data.endpoint?.updated_at ?? "none"}
            workspaceId={workspace.id}
            info={info.data}
            onSecret={(value) => setSecret({ value, from: "form" })}
          />
          {info.data.endpoint && (
            <EndpointTools
              workspaceId={workspace.id}
              endpoint={info.data.endpoint}
              state={info.data.state}
              onSecret={(value) => setSecret({ value, from: "tools" })}
              secret={secret?.from === "tools" ? <SecretShown secret={secret.value} onDone={() => setSecret(null)} /> : null}
            />
          )}
          <DeliveryLog workspaceId={workspace.id} />
        </div>
      )}
    </>
  );
}

function EndpointForm({
  workspaceId,
  info,
  onSecret,
}: {
  workspaceId: string;
  info: WebhookInfo;
  onSecret: (secret: string) => void;
}) {
  const qc = useQueryClient();
  const current = info.endpoint;
  const [url, setUrl] = useState(current?.url ?? "");
  const [all, setAll] = useState(!current || current.events.length === 0);
  const [events, setEvents] = useState<string[]>(current?.events ?? []);
  const [enabled, setEnabled] = useState(current?.enabled ?? true);
  const [removing, setRemoving] = useState(false);
  const refresh = () => qc.invalidateQueries({ queryKey: ["workspace", workspaceId] });
  const save = useMutation({
    mutationFn: () => api.setWebhook(workspaceId, { url: url.trim(), events: all ? [] : events, enabled }),
    onSuccess: async (e: Endpoint) => {
      if (e.secret) onSecret(e.secret);
      await refresh();
    },
  });
  const remove = useMutation({
    mutationFn: () => api.deleteWebhook(workspaceId),
    onSuccess: async () => {
      setRemoving(false);
      await refresh();
    },
  });
  return (
    <Panel title="Endpoint" description={current ? undefined : "No endpoint yet: events are not sent anywhere."}>
      {current && (
        <div className="mb-4">
          <EndpointHealth state={info.state} />
        </div>
      )}
      <form
        className="flex flex-col gap-5"
        onSubmit={(e) => {
          e.preventDefault();
          save.mutate();
        }}
      >
        {save.error && <Notice tone="error">{errorMessage(save.error)}</Notice>}
        <Field label="URL" hint="https://, reachable from the internet.">
          {(p) => <Input {...p} type="url" required placeholder="https://example.com/msgproxy" value={url} onChange={(e) => setUrl(e.target.value)} />}
        </Field>
        <fieldset className="flex flex-col gap-2">
          <legend className="mb-1 text-[0.92rem] font-semibold">Events</legend>
          <label className="inline-flex items-center gap-2">
            <input type="radio" name="all" checked={all} onChange={() => setAll(true)} className="size-4 accent-bottle" />
            All, including types added later
          </label>
          <label className="inline-flex items-center gap-2">
            <input type="radio" name="all" checked={!all} onChange={() => setAll(false)} className="size-4 accent-bottle" />
            Only these:
          </label>
          {!all && (
            <div className="ml-6 grid gap-1 sm:grid-cols-2">
              {info.event_types.map((t) => (
                <label key={t} className="inline-flex items-center gap-2 font-mono text-[0.9rem]">
                  <input
                    type="checkbox"
                    className="size-4 accent-bottle"
                    checked={events.includes(t)}
                    onChange={(e) => setEvents(e.target.checked ? [...events, t] : events.filter((x) => x !== t))}
                  />
                  {t}
                </label>
              ))}
            </div>
          )}
        </fieldset>
        <label className="inline-flex items-center gap-2">
          <input type="checkbox" className="size-4 accent-bottle" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} />
          Send events (when off, they are kept and not sent)
        </label>
        <div className="flex flex-wrap gap-2">
          <Button type="submit" busy={save.isPending} disabled={!url.trim() || (!all && events.length === 0)}>
            {current ? "Save endpoint" : "Set endpoint"}
          </Button>
          {current && (
            <Button variant="secondary" className="text-brick! border-brick/40!" onClick={() => setRemoving(true)}>
              Remove endpoint
            </Button>
          )}
        </div>
        {save.isSuccess && !save.data?.secret && (
          <p role="status" className="text-sm text-bottle">
            Endpoint saved.
          </p>
        )}
      </form>
      <ConfirmDialog
        open={removing}
        title="Remove the endpoint?"
        confirmLabel="Remove endpoint"
        busy={remove.isPending}
        error={remove.error ? errorMessage(remove.error) : null}
        onConfirm={() => remove.mutate()}
        onClose={() => setRemoving(false)}
      >
        Events stop being sent. Setting an endpoint again gives it a new secret.
      </ConfirmDialog>
    </Panel>
  );
}

function SecretShown({ secret, onDone }: { secret: string; onDone: () => void }) {
  return (
    <div className="flex flex-col gap-2 rounded-field border border-jute bg-jute-soft/60 p-4" role="status">
      <p className="font-semibold">Copy the signing secret now: it is not shown again.</p>
      <CopyField label="Signing secret" value={secret} />
      <Button variant="quiet" size="sm" className="self-start" onClick={onDone}>
        I have stored it
      </Button>
    </div>
  );
}

function EndpointTools({
  workspaceId,
  endpoint,
  state,
  onSecret,
  secret,
}: {
  workspaceId: string;
  endpoint: Endpoint;
  state: WebhookInfo["state"];
  onSecret: (secret: string) => void;
  /** The new secret, shown where it was asked for. */
  secret: ReactNode;
}) {
  const qc = useQueryClient();
  const [rotating, setRotating] = useState(false);
  const [since, setSince] = useState(() => {
    const d = new Date(Date.now() - 24 * 3600 * 1000);
    const pad = (n: number) => String(n).padStart(2, "0");
    return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}`;
  });
  const test = useMutation({ mutationFn: () => api.testWebhook(workspaceId) });
  const rotate = useMutation({
    mutationFn: () => api.rotateWebhookSecret(workspaceId),
    onSuccess: (e) => {
      setRotating(false);
      if (e.secret) onSecret(e.secret);
    },
  });
  const replay = useMutation({
    mutationFn: () => api.replayFailed(workspaceId, new Date(since).toISOString()),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["workspace", workspaceId] }),
  });
  return (
    <Panel title="Test and repair">
      <div className="grid gap-6 md:grid-cols-2">
        <div className="flex flex-col gap-3">
          <h3 className="text-lg font-semibold">Send a test event</h3>
          <p className="text-[0.95rem] text-moss">
            A signed webhook.test request to {new URL(endpoint.url).host}, now{state === "paused" || state === "disabled" ? ", even though it is " + state : ""}. Nothing is retried.
          </p>
          <div>
            <Button variant="secondary" busy={test.isPending} onClick={() => test.mutate()}>
              Send test event
            </Button>
          </div>
          {test.data && (
            <Notice tone={test.data.success ? "success" : "error"} title={test.data.success ? `Answered ${test.data.http_status}` : "The endpoint did not accept it"}>
              <p>
                {test.data.error ?? `HTTP ${test.data.http_status}`} in {test.data.duration_ms} ms.
              </p>
              {test.data.response_excerpt && (
                <pre className="mt-2 overflow-x-auto font-mono text-[0.8rem] whitespace-pre-wrap">{test.data.response_excerpt}</pre>
              )}
            </Notice>
          )}
          {test.error && <Notice tone="error">{errorMessage(test.error)}</Notice>}
        </div>
        <div className="flex flex-col gap-3">
          <h3 className="text-lg font-semibold">Send failed events again</h3>
          <form
            className="flex flex-col gap-3"
            onSubmit={(e) => {
              e.preventDefault();
              replay.mutate();
            }}
          >
            <Field label="Failed since">
              {(p) => <Input {...p} type="datetime-local" required value={since} onChange={(e) => setSince(e.target.value)} />}
            </Field>
            <div>
              <Button type="submit" variant="secondary" busy={replay.isPending}>
                Send them again
              </Button>
            </div>
          </form>
          {replay.data && (
            <p role="status" className="text-[0.95rem] text-bottle">
              {replay.data.replayed === 0
                ? "No failed events since then."
                : `${replay.data.replayed} event${replay.data.replayed === 1 ? "" : "s"} queued to be sent again${replay.data.more ? "; there are more: send again to continue" : ""}.`}
            </p>
          )}
          {replay.error && <Notice tone="error">{errorMessage(replay.error)}</Notice>}
        </div>
      </div>
      <div className="mt-6 flex flex-wrap items-center gap-3 border-t border-line pt-4">
        {secret && <div className="w-full">{secret}</div>}
        <Button variant="secondary" onClick={() => setRotating(true)}>
          Rotate the signing secret
        </Button>
        <span className="text-sm text-moss">Requests are signed with the new secret at once.</span>
      </div>
      <ConfirmDialog
        open={rotating}
        tone="primary"
        title="Rotate the signing secret?"
        confirmLabel="Rotate secret"
        busy={rotate.isPending}
        error={rotate.error ? errorMessage(rotate.error) : null}
        onConfirm={() => rotate.mutate()}
        onClose={() => setRotating(false)}
      >
        Your endpoint must check signatures with the new secret from now on; requests signed with
        the old one stop.
      </ConfirmDialog>
    </Panel>
  );
}

function DeliveryLog({ workspaceId }: { workspaceId: string }) {
  const [filter, setFilter] = useState<"" | "true" | "false">("");
  const success = filter === "" ? undefined : filter === "true";
  const log = useDeliveries(workspaceId, success);
  const rows = log.data?.pages.flatMap((p) => p.deliveries) ?? [];
  return (
    <Panel
      title="Delivery log"
      description="Every request to the endpoint, newest first, with the first bytes of its answer."
      actions={
        <label className="inline-flex items-center gap-2 text-[0.95rem]">
          Show
          <Select value={filter} onChange={(e) => setFilter(e.target.value as typeof filter)} className="min-h-9! w-auto">
            <option value="">all</option>
            <option value="false">failed</option>
            <option value="true">delivered</option>
          </Select>
        </label>
      }
    >
      {log.isPending && <Spinner label="Loading deliveries" />}
      {log.isError && <Notice tone="error">{errorMessage(log.error)}</Notice>}
      {log.data && rows.length === 0 && <Empty title="No requests yet" />}
      {rows.length > 0 && (
        <Table caption="Deliveries" phoneRows={8}>
          <thead>
            <tr>
              <th className={th}>When</th>
              <th className={th}>Event</th>
              <th className={th}>Answer</th>
              <th className={th}>Took</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((d) => (
              <tr key={d.id}>
                <td className={cx(td, "whitespace-nowrap")}>{formatDateTime(d.started_at)}</td>
                <td className={td}>
                  <span className="font-mono text-[0.88rem]">{d.type}</span>
                  {d.replay > 0 && <span className="block text-sm text-moss">sent again</span>}
                </td>
                <td className={td}>
                  <span className={cx("font-semibold", d.success ? "text-bottle" : "text-brick")}>
                    {d.success ? "Delivered" : "Failed"}
                    {d.http_status ? ` (HTTP ${d.http_status})` : ""}
                  </span>
                  {(d.error || d.response_excerpt) && (
                    <span className="block max-w-[28rem] font-mono text-[0.8rem] break-all text-ink/80">{d.error ?? d.response_excerpt}</span>
                  )}
                </td>
                <td className={cx(td, "tabular-nums whitespace-nowrap")}>{d.duration_ms} ms</td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      {log.hasNextPage && (
        <div className="mt-4">
          <Button variant="secondary" busy={log.isFetchingNextPage} onClick={() => void log.fetchNextPage()}>
            Show older requests
          </Button>
        </div>
      )}
    </Panel>
  );
}

// ---- usage -------------------------------------------------------------------------------------

export function UsagePage() {
  return <Scoped title="Usage" page={UsageView} />;
}

function UsageView({ workspace }: { workspace: Workspace }) {
  const usage = useUsage(workspace.id);
  const u = usage.data;
  return (
    <>
      <PageHeader title="Usage">What your plan allows, and how much of it is used. Days and months are counted in UTC.</PageHeader>
      {usage.isPending && <Spinner label="Loading usage" />}
      {usage.isError && <Notice tone="error">{errorMessage(usage.error)}</Notice>}
      {u && (
        <div className="flex flex-col gap-6">
          <Panel title={`The ${u.plan} plan`}>
            <div className="grid gap-6 sm:grid-cols-2">
              <Meter label="Messages today" used={u.messages.day.used} limit={u.messages.day.limit} note={`Starts again ${relativeTime(u.messages.day.resets_at)}.`} />
              <Meter label="Messages this month" used={u.messages.month.used} limit={u.messages.month.limit} note={`Starts again on ${formatDateTime(u.messages.month.resets_at)}.`} />
              <Meter label="Waiting to be sent" used={u.queue.waiting} limit={u.queue.limit} note="Messages accepted and not yet sent." />
              <Meter label="Numbers" used={u.sessions.used} limit={u.sessions.limit} note="Numbers this workspace added itself." />
            </div>
            <p className="mt-6 text-[0.95rem] text-moss">
              {u.rate_limit
                ? `API requests: up to ${u.rate_limit.requests_per_minute} a minute, ${u.rate_limit.burst} at once.`
                : "API requests have no rate limit on this plan."}{" "}
              A request over a limit is refused with 429 and nothing is sent.
            </p>
          </Panel>
        </div>
      )}
    </>
  );
}

// ---- audit log ---------------------------------------------------------------------------------

export function AuditPage() {
  return <Scoped need="developer" title="Audit log" page={AuditView} />;
}

const ACTOR_TYPES: Record<string, string> = {
  user: "a person in the dashboard",
  api_key: "an API key",
  operator: "the operator",
  system: "msgproxy",
};

function actorText(r: AuditRecord) {
  if (r.actor.type === "user") return r.actor.name ?? "A person";
  if (r.actor.type === "api_key") return `API key ${r.actor.name ?? ""}`.trim();
  if (r.actor.type === "operator") return `Operator ${r.actor.name ?? ""}`.trim();
  return `msgproxy (${r.actor.name ?? "system"})`;
}

function AuditView({ workspace }: { workspace: Workspace }) {
  const [actorType, setActorType] = useState("");
  const [action, setAction] = useState("");
  const [applied, setApplied] = useState<{ action?: string; actor_type?: string }>({});
  const log = useAuditLog(workspace.id, applied);
  const rows = log.data?.pages.flatMap((p) => p.records) ?? [];
  return (
    <>
      <PageHeader title="Audit log">
        Who changed what in this workspace: people in the dashboard, your API keys, the operator
        and msgproxy itself. Message texts, keys and secrets are never recorded.
      </PageHeader>
      <Panel className="mb-6">
        <form
          className="flex flex-col gap-4 sm:flex-row sm:items-end"
          onSubmit={(e) => {
            e.preventDefault();
            setApplied({ ...(action.trim() ? { action: action.trim() } : {}), ...(actorType ? { actor_type: actorType } : {}) });
          }}
        >
          <div className="sm:w-56">
            <Field label="Done by">
              {(p) => (
                <Select {...p} value={actorType} onChange={(e) => setActorType(e.target.value)}>
                  <option value="">Anyone</option>
                  {Object.entries(ACTOR_TYPES).map(([k, v]) => (
                    <option key={k} value={k}>
                      {v}
                    </option>
                  ))}
                </Select>
              )}
            </Field>
          </div>
          <div className="flex-1">
            <Field label="Action" hint="For example key.create or message.create.">
              {(p) => <Input {...p} className="font-mono" value={action} onChange={(e) => setAction(e.target.value)} />}
            </Field>
          </div>
          <Button type="submit">Show records</Button>
        </form>
      </Panel>
      {log.isPending && <Spinner label="Loading the audit log" />}
      {log.isError && <Notice tone="error">{errorMessage(log.error)}</Notice>}
      {log.data && rows.length === 0 && <Empty title="No records match" />}
      {rows.length > 0 && (
        <Table caption="Audit log">
          <thead>
            <tr>
              <th className={th}>When</th>
              <th className={th}>Who</th>
              <th className={th}>What</th>
              <th className={th}>Detail</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((r) => (
              <tr key={r.id}>
                <td className={cx(td, "whitespace-nowrap")}>{formatDateTime(r.at)}</td>
                <td className={td}>{actorText(r)}</td>
                <td className={td}>
                  <span className="font-mono text-[0.88rem]">{r.action}</span>
                  {r.target?.type === "message" && r.target.id && (
                    <Link className={cx(textLink, "block text-sm")} to={`/w/${workspace.id}/messages/${r.target.id}`}>
                      The message
                    </Link>
                  )}
                </td>
                <td className={cx(td, "max-w-[22rem] font-mono text-[0.8rem] break-all text-ink/80")}>
                  {detailText(r.detail)}
                  {r.ip && <span className="block text-moss">from {r.ip}</span>}
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      {log.hasNextPage && (
        <div className="mt-4">
          <Button variant="secondary" busy={log.isFetchingNextPage} onClick={() => void log.fetchNextPage()}>
            Show older records
          </Button>
        </div>
      )}
    </>
  );
}

export function detailText(detail: unknown): string {
  if (detail == null) return "";
  if (typeof detail !== "object") return String(detail);
  const entries = Object.entries(detail as Record<string, unknown>).filter(([, v]) => v !== null && v !== undefined && v !== "");
  return entries.map(([k, v]) => `${k}: ${typeof v === "object" ? JSON.stringify(v) : String(v)}`).join(", ");
}
