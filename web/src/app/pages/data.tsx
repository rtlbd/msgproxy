// A workspace's data: how long message texts are kept, its exports, and its deletion
// (docs/app-api.md#data). Admins read the page and download exports; only the owner asks for an
// export, deletes the workspace or cancels its deletion.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { useSearchParams } from "react-router";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { keys, useDataPage } from "../../api/queries";
import type { DataExport, DataPage as Data, DeletionStarted, Workspace } from "../../api/types";
import {
  Button,
  Empty,
  Field,
  Input,
  Notice,
  PageHeader,
  Panel,
  Spinner,
  Table,
  cx,
  formatCount,
  formatDate,
  formatDateTime,
  relativeTime,
  td,
  th,
} from "../../ui";
import { Scoped } from "./scope";

export function DataPage() {
  return <Scoped need="admin" title="Data" page={DataView} />;
}

/** `1536` → `1.5 KB`. */
export function formatBytes(n: number | null | undefined): string {
  if (n === null || n === undefined) return "—";
  if (n < 1024) return `${n} B`;
  const units = ["KB", "MB", "GB", "TB"];
  let v = n / 1024;
  let u = 0;
  while (v >= 1024 && u < units.length - 1) {
    v /= 1024;
    u += 1;
  }
  return `${v >= 10 ? Math.round(v) : v.toFixed(1)} ${units[u]}`;
}

/** What the plan's retention means, in one sentence. */
export function retentionText(days: number | null): string {
  if (days === null) return "Message texts are kept for as long as the workspace exists.";
  const span = days === 1 ? "1 day" : `${formatCount(days)} days`;
  return `Message texts are cleared ${span} after a message was sent or received.`;
}

/** Whether a ready export can still be downloaded at `now`. */
export function downloadable(e: DataExport, now = Date.now()): boolean {
  return e.status === "ready" && !!e.expires_at && new Date(e.expires_at).getTime() > now;
}

const EXPORT_STATUS: Record<DataExport["status"], { text: string; style: string }> = {
  queued: { text: "Waiting", style: "bg-paddy text-moss border border-line" },
  running: { text: "Preparing", style: "bg-jute-soft text-ink" },
  ready: { text: "Ready", style: "bg-bottle/12 text-bottle" },
  failed: { text: "Failed", style: "bg-brick-soft text-brick" },
  expired: { text: "Expired", style: "bg-paddy text-moss border border-line" },
};

function DataView({ workspace }: { workspace: Workspace }) {
  const page = useDataPage(workspace.id);
  return (
    <>
      <PageHeader title="Data">
        How long {workspace.display_name} keeps message texts, a copy of everything it holds, and
        deleting it.
      </PageHeader>
      {page.isPending && <Spinner label="Loading" />}
      {page.isError && <Notice tone="error">{errorMessage(page.error)}</Notice>}
      {page.data && <DataPanels workspace={workspace} data={page.data} />}
    </>
  );
}

function DataPanels({ workspace, data }: { workspace: Workspace; data: Data }) {
  const owner = data.role === "owner";
  return (
    <div className="flex flex-col gap-6">
      {data.deletion && <DeletionNotice workspace={workspace} data={data} />}
      <Panel title="Retention" description={`Set by the ${workspace.plan} plan.`}>
        <p className="max-w-[62ch]">{retentionText(data.retention_days)}</p>
        <p className="mt-2 max-w-[62ch] text-[0.95rem] text-moss">
          Only the text goes: who a message went to, its status and when, the counts on the
          Usage page and invoices stay. A message still waiting to be sent keeps its text until
          it is sent or fails.
        </p>
      </Panel>
      <ExportsPanel workspace={workspace} data={data} owner={owner} />
      {owner && !data.deletion && <DeletePanel workspace={workspace} data={data} />}
    </div>
  );
}

function DeletionNotice({ workspace, data }: { workspace: Workspace; data: Data }) {
  const deletion = data.deletion!;
  const qc = useQueryClient();
  const cancel = useMutation({
    mutationFn: () => api.cancelDeletion(workspace.id),
    onSuccess: async () => {
      await Promise.all([
        qc.invalidateQueries({ queryKey: ["workspace", workspace.id] }),
        qc.invalidateQueries({ queryKey: keys.me }),
      ]);
    },
  });
  const who = deletion.requested_by.type === "operator" ? "an operator" : (deletion.requested_by.name ?? "the owner");
  return (
    <section
      aria-labelledby="deletion-title"
      className="rounded-panel border-2 border-brick/45 bg-brick-soft p-5 sm:p-6"
    >
      <p className="text-[0.8rem] font-semibold tracking-[0.12em] text-brick uppercase">Being deleted</p>
      <h2 id="deletion-title" className="mt-1 text-2xl font-bold">
        {deletion.purging ? "Its data is being deleted now" : `Its data goes on ${formatDate(deletion.purge_at)}`}
      </h2>
      <p className="mt-2 max-w-[62ch]">
        Asked by {who} {relativeTime(deletion.requested_at)}. {workspace.display_name} sends
        nothing and changes nothing until then; you can still read it and export its data.
        Invoices and payments are kept, as the law requires.
      </p>
      {cancel.error && <Notice tone="error" className="mt-4">{errorMessage(cancel.error)}</Notice>}
      {data.role === "owner" && !deletion.purging && (
        <div className="mt-4 flex flex-wrap items-center gap-3">
          <Button variant="secondary" busy={cancel.isPending} onClick={() => cancel.mutate()}>
            Keep the workspace
          </Button>
          <span className="text-[0.95rem] text-ink/80">
            It comes back {deletion.status_before === "suspended" ? "suspended, as it was" : "as it was"}; its
            numbers do not: add them again.
          </span>
        </div>
      )}
    </section>
  );
}

function ExportsPanel({ workspace, data, owner }: { workspace: Workspace; data: Data; owner: boolean }) {
  const [params] = useSearchParams();
  const linked = params.get("export");
  const qc = useQueryClient();
  const start = useMutation({
    mutationFn: () => api.requestExport(workspace.id),
    onSuccess: () => qc.invalidateQueries({ queryKey: keys.data(workspace.id) }),
  });
  const busy = data.exports.some((e) => e.status === "queued" || e.status === "running");
  return (
    <Panel
      title="Exports"
      description={`Every message, event and audit record, as one gzip file of JSON lines. We e-mail you when it is ready; it can be downloaded for ${data.export_link_hours} hours by the owner and admins.`}
      actions={
        owner ? (
          <Button onClick={() => start.mutate()} busy={start.isPending} disabled={busy}>
            {busy ? "Export in progress" : "Export the data"}
          </Button>
        ) : undefined
      }
    >
      {start.error && !isApiError(start.error, "export_running") && (
        <Notice tone="error" className="mb-4">{errorMessage(start.error)}</Notice>
      )}
      {!owner && <p className="mb-4 text-[0.95rem] text-moss">Only the owner can ask for an export.</p>}
      {data.exports.length === 0 ? (
        <Empty title="No exports yet" />
      ) : (
        <Table caption="Exports">
          <thead>
            <tr>
              <th className={th}>Asked</th>
              <th className={th}>Status</th>
              <th className={th}>Contents</th>
              <th className={th}>Size</th>
              <th className={th}>
                <span className="sr-only">Download</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {data.exports.map((e) => (
              <tr key={e.id} className={cx(e.id === linked && "bg-jute-soft/60")}>
                <td className={td}>
                  <span className="block whitespace-nowrap">{formatDateTime(e.created_at)}</span>
                  {e.requested_by && <span className="block text-sm text-moss">{e.requested_by}</span>}
                </td>
                <td className={td}>
                  <span
                    className={cx(
                      "inline-flex items-center rounded-full px-2.5 py-0.5 text-[0.8rem] font-semibold whitespace-nowrap",
                      EXPORT_STATUS[e.status].style,
                    )}
                  >
                    {EXPORT_STATUS[e.status].text}
                  </span>
                  {e.status === "failed" && e.error && <span className="mt-1 block text-sm text-brick">{e.error}</span>}
                </td>
                <td className={cx(td, "text-[0.95rem]")}>
                  {e.status === "ready" || e.status === "expired" ? (
                    <>
                      {formatCount(e.counts.messages ?? 0)} messages, {formatCount(e.counts.events ?? 0)} events,{" "}
                      {formatCount(e.counts.audit ?? 0)} audit records
                      {e.counts.truncated && <span className="block text-sm text-brick">Cut short at the size limit.</span>}
                    </>
                  ) : (
                    "—"
                  )}
                </td>
                <td className={cx(td, "whitespace-nowrap")}>{formatBytes(e.size_bytes)}</td>
                <td className={cx(td, "whitespace-nowrap")}>
                  {downloadable(e) ? (
                    <>
                      <a
                        href={api.exportDownloadUrl(workspace.id, e.id)}
                        download
                        className="font-semibold text-bottle underline underline-offset-4 hover:text-bottle-2"
                      >
                        Download
                      </a>
                      <span className="block text-sm text-moss">until {formatDateTime(e.expires_at)}</span>
                    </>
                  ) : null}
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
    </Panel>
  );
}

function DeletePanel({ workspace, data }: { workspace: Workspace; data: Data }) {
  const [typed, setTyped] = useState("");
  const [done, setDone] = useState<DeletionStarted | null>(null);
  const qc = useQueryClient();
  const remove = useMutation({
    mutationFn: () => api.deleteWorkspace(workspace.id, typed.trim()),
    onSuccess: async (r) => {
      setDone(r);
      setTyped("");
      await Promise.all([
        qc.invalidateQueries({ queryKey: ["workspace", workspace.id] }),
        qc.invalidateQueries({ queryKey: keys.me }),
      ]);
    },
  });
  const matches = typed.trim() === workspace.name;
  const days = data.deletion_grace_days;
  return (
    <Panel
      tone="danger"
      title="Delete this workspace"
      description={`It stops sending at once and its numbers are removed. ${days} ${days === 1 ? "day" : "days"} later its messages, events, members and settings are deleted for good; until then you can keep it. Invoices and payments are kept.`}
    >
      {done && (
        <Notice tone="success" className="mb-4">
          Deletion started. {done.numbers_deleted + done.numbers_unassigned === 0
            ? "It had no numbers."
            : `${done.numbers_deleted + done.numbers_unassigned} numbers were removed.`}
        </Notice>
      )}
      <form
        className="flex max-w-[30rem] flex-col gap-4"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          if (matches) remove.mutate();
        }}
      >
        <Field
          label={`Type ${workspace.name} to confirm`}
          error={remove.error ? (isApiError(remove.error, "confirmation") ? "Type the workspace's short name exactly." : errorMessage(remove.error)) : null}
        >
          {(p) => (
            <Input
              {...p}
              autoComplete="off"
              spellCheck={false}
              className="font-mono"
              value={typed}
              onChange={(e) => setTyped(e.target.value)}
            />
          )}
        </Field>
        <div>
          <Button type="submit" variant="danger" busy={remove.isPending} disabled={!matches}>
            Delete {workspace.display_name}
          </Button>
        </div>
      </form>
    </Panel>
  );
}
