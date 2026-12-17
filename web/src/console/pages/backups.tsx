// Backups: the state of the database backups, as the backup service records it and PostgreSQL's
// WAL archiver shows it (docs/console-api.md, "Backups"). A backup can be asked for here (the
// backup service takes it); a restore only runs on the server: this page writes its command,
// and afterwards lists what to check.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type ReactNode } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { formatBytes } from "../../app/pages/data";
import { localToRfc3339 } from "../../app/pages/messages";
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
  Table,
  cx,
  formatDateTime,
  relativeTime,
  td,
  th,
} from "../../ui";
import {
  BACKUP_STATE_TITLE,
  consoleApi,
  restoreCommand,
  type BackupRequest,
  type BackupRun,
  type Backups,
  type RestorePlan,
  type Restored,
} from "../api";
import { Figure } from "./overview";

const DAY = 86_400_000;
const WEEKDAYS = ["", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

const STATE_TONE = { ok: "success", warning: "warning", failing: "error", off: "warning" } as const;

/** A request the backup service has not finished. */
export function requestOpen(r: BackupRequest | null | undefined) {
  return !!r && r.finished_at === null;
}

export function BackupsPage() {
  const backups = useQuery({
    queryKey: ["console", "backups"],
    queryFn: consoleApi.backups,
    // Every few seconds while a backup asked for here is on its way.
    refetchInterval: (q) => (requestOpen(q.state.data?.request) ? 5_000 : 60_000),
  });
  return (
    <>
      <PageHeader title="Backups">
        The database&rsquo;s backups, as the backup service reports them (docs/operations.md,
        &ldquo;Backups and restore&rdquo;). A backup can be asked for here; a restore runs on the
        server, and this page writes its command. Refreshed every minute.
      </PageHeader>
      {backups.isPending && <Spinner label="Loading the backups" />}
      {backups.isError && <Notice tone="error">{errorMessage(backups.error)}</Notice>}
      {backups.data && <Board b={backups.data} />}
    </>
  );
}

/** `2 h 5 min`, from milliseconds. */
function took(ms: number) {
  const mins = Math.round(ms / 60_000);
  if (mins < 1) return "under a minute";
  if (mins < 60) return `${mins} min`;
  return `${Math.floor(mins / 60)} h ${mins % 60} min`;
}

function Board({ b }: { b: Backups }) {
  const now = new Date(b.at).getTime();
  const age = (iso: string | null | undefined) => (iso ? now - new Date(iso).getTime() : Infinity);
  const archiveFails =
    b.archiver.last_failed_at !== null &&
    (b.archiver.last_archived_at === null || b.archiver.last_failed_at > b.archiver.last_archived_at);
  const archiving = b.archiver.mode !== "off";
  return (
    <div className="flex flex-col gap-6">
      <Notice tone={STATE_TONE[b.state]} title={BACKUP_STATE_TITLE[b.state]}>
        {b.state === "off" ? (
          <p>
            This database is not backed up. Set BACKUP_S3_PREFIX, the bucket&rsquo;s keys and the
            public key in .env, then start the postgres and backup services again
            (docs/operations.md, &ldquo;Backups and restore&rdquo;).
          </p>
        ) : b.problems.length > 0 ? (
          <ul className="flex list-disc flex-col gap-1 pl-5">
            {b.problems.map((p) => (
              <li key={p.text}>
                {p.level === "failing" && <span className="font-semibold">Now: </span>}
                {p.text}
              </li>
            ))}
          </ul>
        ) : (
          b.window && (
            <p>
              A restore can bring back any moment from {formatDateTime(b.window.from)} to{" "}
              {formatDateTime(b.window.to)}.
            </p>
          )
        )}
      </Notice>

      {b.restored && !b.restored.reviewed && <Checklist r={b.restored} now={now} />}
      {b.restored?.reviewed && age(b.restored.at) < 14 * DAY && (
        <Notice tone="info" title={`Restored from a backup ${relativeTime(b.restored.at, now)}`}>
          <p>
            {b.restored.by ?? "Someone"} ran msgproxy after-restore on {formatDateTime(b.restored.at)};{" "}
            {b.restored.reviewed.by ?? "an operator"} went through the checklist{" "}
            {relativeTime(b.restored.reviewed.at, now)}.
          </p>
        </Notice>
      )}

      {b.state !== "off" && <AskForBackup b={b} now={now} />}

      {b.state !== "off" && (
        <div className="grid grid-cols-2 gap-2.5 sm:gap-3 lg:grid-cols-4">
          <Figure
            label="Newest backup"
            value={b.last_backup ? relativeTime(b.last_backup.finished_at, now) : "none"}
            note={b.last_backup ? formatDateTime(b.last_backup.finished_at) : "no backup has finished"}
            alarm={age(b.last_backup?.finished_at) > 26 * 3_600_000}
          />
          <Figure
            label="Restores reach back to"
            value={b.window ? relativeTime(b.window.from, now) : "—"}
            note={b.window ? `any moment until ${relativeTime(b.window.to, now)}` : "nothing to restore yet"}
          />
          <Figure
            label="WAL archive"
            value={!archiving ? "off" : archiveFails ? "failing" : "working"}
            note={
              archiveFails
                ? `failing since ${relativeTime(b.archiver.last_failed_at, now)}`
                : `last segment ${relativeTime(b.archiver.last_archived_at, now)}`
            }
            alarm={!archiving || archiveFails}
          />
          <Figure
            label="Last test restore"
            value={b.last_verify ? relativeTime(b.last_verify.finished_at, now) : "never"}
            note={b.last_verify ? formatDateTime(b.last_verify.finished_at) : "msgproxy-backup verify"}
            alarm={age(b.last_verify?.finished_at) > 8 * DAY}
          />
        </div>
      )}

      <div className="grid gap-6 lg:grid-cols-[minmax(0,2fr)_minmax(0,1fr)]">
        <Panel title="Jobs" description="The backup service's daily backups and test restores, newest first.">
          <Jobs runs={b.runs} now={now} />
        </Panel>
        <Panel title="Setup">
          <Setup b={b} now={now} />
        </Panel>
      </div>

      {b.state !== "off" && <RestorePlanner b={b} />}
    </div>
  );
}

function Setup({ b, now }: { b: Backups; now: number }) {
  const s = b.service;
  const rows: [string, ReactNode][] = [];
  if (!s) {
    rows.push([
      "Backup service",
      b.state === "off" ? "not set up" : <span className="font-semibold text-brick">has not reported</span>,
    ]);
  } else {
    rows.push(
      ["Bucket", <span className="font-mono text-[0.88rem] break-all">{s.bucket || "none"}</span>],
      ["Daily backup", `${s.backup_at} UTC`],
      ["Kept", `${s.keep_days} day${s.keep_days === 1 ? "" : "s"}`],
      [
        "Test restore",
        s.verify_possible
          ? `every ${WEEKDAYS[s.verify_day] ?? `day ${s.verify_day}`}`
          : "by hand, with the private key (the service has only the public one)",
      ],
      ["Told when it fails", s.heartbeat ? "yes (BACKUP_HEARTBEAT_URL)" : "no one"],
      [
        "Service's check",
        s.check_ok === null ? (
          "not run yet"
        ) : s.check_ok ? (
          `passing (${relativeTime(s.check_at, now)})`
        ) : (
          <span className="font-semibold text-brick">failing: {s.check_detail}</span>
        ),
      ],
      ["Service started", relativeTime(s.started_at, now)],
    );
  }
  rows.push(
    ["WAL archiving", b.archiver.mode === "off" ? "off" : `${b.archiver.archived_count.toLocaleString()} segments stored since PostgreSQL started`],
    ["Database size", formatBytes(b.database_bytes)],
  );
  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-2 text-[0.95rem]">
      {rows.map(([k, v]) => (
        <div key={k} className="contents">
          <dt className="text-moss">{k}</dt>
          <dd className="min-w-0">{v}</dd>
        </div>
      ))}
    </dl>
  );
}

function Jobs({ runs, now }: { runs: BackupRun[]; now: number }) {
  if (runs.length === 0) {
    return <Empty title="No job recorded yet">The backup service records each backup and test restore here.</Empty>;
  }
  return (
    <Table caption="Backup jobs" phoneRows={5}>
      <thead>
        <tr>
          <th className={th}>Finished</th>
          <th className={th}>Job</th>
          <th className={th}>Result</th>
          <th className={th}>Details</th>
        </tr>
      </thead>
      <tbody>
        {runs.map((r) => (
          <tr key={r.id}>
            <td className={cx(td, "whitespace-nowrap")}>
              <span className="block">{formatDateTime(r.finished_at)}</span>
              <span className="block text-sm text-moss">
                {relativeTime(r.finished_at, now)}, took{" "}
                {took(new Date(r.finished_at).getTime() - new Date(r.started_at).getTime())}
              </span>
            </td>
            <td className={td}>{r.kind === "backup" ? "Backup" : "Test restore"}</td>
            <td className={td}>
              <span
                className={cx(
                  "inline-flex rounded-full px-2.5 py-0.5 text-[0.8rem] font-semibold whitespace-nowrap",
                  r.ok ? "bg-bottle/12 text-bottle" : "bg-brick-soft text-brick",
                )}
              >
                {r.ok ? "done" : "failed"}
              </span>
            </td>
            <td className={cx(td, "text-[0.9rem]")}>
              {r.detail && <span className={cx("block", !r.ok && "text-brick")}>{r.detail}</span>}
              {r.dump_name && (
                <span className="block font-mono text-[0.82rem] break-all text-moss">
                  {r.dump_name}
                  {r.dump_bytes !== null && ` (${formatBytes(r.dump_bytes)})`}
                </span>
              )}
            </td>
          </tr>
        ))}
      </tbody>
    </Table>
  );
}

/** "Back up now", and how the last backup asked for here went. */
function AskForBackup({ b, now }: { b: Backups; now: number }) {
  const qc = useQueryClient();
  const ask = useMutation({
    mutationFn: consoleApi.backupNow,
    onSuccess: () => void qc.invalidateQueries({ queryKey: ["console", "backups"] }),
  });
  const r = b.request;
  const open = requestOpen(r);
  const age = (iso: string) => now - new Date(iso).getTime();
  let status: ReactNode = null;
  if (r && r.finished_at === null && r.started_at === null) {
    status =
      age(r.requested_at) > 2 * 60_000 ? (
        <Notice tone="warning" title="The backup service has not taken it yet">
          Asked for {relativeTime(r.requested_at, now)}. It looks every 30 seconds: is the backup
          service running (docker compose -f compose.prod.yaml ps backup)? After 10 minutes the
          request is given up and another can be made.
        </Notice>
      ) : (
        <Notice tone="info">
          Asked for {relativeTime(r.requested_at, now)} by {r.requested_by_name ?? "an operator"}: waiting for
          the backup service, which looks every 30 seconds.
        </Notice>
      );
  } else if (r && r.finished_at === null && r.started_at) {
    status = (
      <Notice tone="info">
        Backing up since {relativeTime(r.started_at, now)} (asked for by {r.requested_by_name ?? "an operator"}).
      </Notice>
    );
  } else if (r && r.finished_at && age(r.finished_at) < 24 * 3_600_000) {
    status = r.ok ? (
      <Notice tone="success">
        The backup asked for {relativeTime(r.requested_at, now)} is done ({relativeTime(r.finished_at, now)}).
      </Notice>
    ) : (
      <Notice tone="error" title="The backup asked for here did not succeed">
        {r.detail ?? "It failed: the job below, and the backup service's log, say why."}
      </Notice>
    );
  }
  return (
    <Panel
      title="Back up now"
      description="A base backup and a dump, as the daily one, taken by the backup service within 30 seconds. Before an upgrade or a risky change."
      actions={
        <Button onClick={() => ask.mutate()} busy={ask.isPending} disabled={open}>
          {open ? "Backup on its way" : "Back up now"}
        </Button>
      }
    >
      <div className="flex flex-col gap-3">
        {ask.isError && <Notice tone="error">{errorMessage(ask.error)}</Notice>}
        {status}
        {!status && !ask.isError && (
          <p className="text-[0.95rem] text-moss">Nothing asked for in the last day.</p>
        )}
      </div>
    </Panel>
  );
}

/** A `datetime-local` value for an RFC 3339 time, in the browser's time zone, to the second. */
function toLocalInput(iso: string) {
  const d = new Date(iso);
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`;
}

/** Writes the restore command: to a moment, to the newest data, or from a dump. */
function RestorePlanner({ b }: { b: Backups }) {
  const [mode, setMode] = useState<RestorePlan["mode"]>("moment");
  const [local, setLocal] = useState("");
  const [dump, setDump] = useState("latest");
  const [keepCopy, setKeepCopy] = useState(true);
  const dumps = b.runs.filter((r) => r.kind === "backup" && r.ok && r.dump_name).map((r) => r.dump_name!);
  const at = local ? localToRfc3339(local) : undefined;
  let error: string | undefined;
  const t = (iso: string) => new Date(iso).getTime();
  if (mode === "moment" && at && b.window) {
    if (t(at) < t(b.window.from)) error = `Too early: the oldest moment kept is ${formatDateTime(b.window.from)}.`;
    else if (t(at) > t(b.window.to)) error = `Later than the newest archived data (${formatDateTime(b.window.to)}): restore to the newest data instead.`;
  }
  const ready = mode !== "moment" || (at !== undefined && !error);
  const choice = (value: RestorePlan["mode"], label: string, hint: string) => (
    <label className="flex items-start gap-3">
      <input
        type="radio"
        name="restore-mode"
        className="mt-1.5 size-4 accent-bottle"
        checked={mode === value}
        onChange={() => setMode(value)}
      />
      <span>
        <span className="block font-semibold">{label}</span>
        <span className="block text-sm text-moss">{hint}</span>
      </span>
    </label>
  );
  return (
    <Panel
      title="Restore"
      description="Only on the server, in the folder of compose.prod.yaml, with the private key: nothing here restores. Choose what to bring back, then run the command it writes."
    >
      <div className="grid gap-6 lg:grid-cols-2">
        <fieldset className="flex flex-col gap-4">
          <legend className="sr-only">What to restore</legend>
          {choice("moment", "As it was at a moment", "Before a mistake: a deleted workspace, a bad change. What came after is lost.")}
          {mode === "moment" && (
            <div className="pl-7">
              <Field
                label="Moment (your time zone)"
                hint={at ? `= ${at.replace(/\.\d+Z$/, "Z")} in UTC` : b.window ? `Between ${formatDateTime(b.window.from)} and ${formatDateTime(b.window.to)}` : undefined}
                error={error}
              >
                {(p) => (
                  <Input
                    {...p}
                    type="datetime-local"
                    step={1}
                    min={b.window ? toLocalInput(b.window.from) : undefined}
                    max={b.window ? toLocalInput(b.window.to) : undefined}
                    value={local}
                    onChange={(e) => setLocal(e.target.value)}
                  />
                )}
              </Field>
            </div>
          )}
          {choice("newest", "Up to the newest data", "After losing the server or its disk: everything up to the last archived WAL.")}
          {choice("dump", "From a daily dump", "When the WAL cannot be used. The database as it was at that backup.")}
          {mode === "dump" && (
            <div className="pl-7">
              <Field label="Dump">
                {(p) => (
                  <Select {...p} value={dump} onChange={(e) => setDump(e.target.value)}>
                    <option value="latest">The newest</option>
                    {dumps.map((d) => (
                      <option key={d} value={d}>
                        {d}
                      </option>
                    ))}
                  </Select>
                )}
              </Field>
            </div>
          )}
          <label className="flex items-start gap-3">
            <input
              type="checkbox"
              className="mt-1.5 size-4 accent-bottle"
              checked={keepCopy}
              onChange={(e) => setKeepCopy(e.target.checked)}
            />
            <span>
              <span className="block font-semibold">Keep a copy of the data as it is now</span>
              <span className="block text-sm text-moss">In a Docker volume, to go back if the restore was the wrong one. Needs as much free disk as the database.</span>
            </span>
          </label>
        </fieldset>
        <div className="flex min-w-0 flex-col gap-3">
          <h3 className="font-semibold">The command</h3>
          {ready ? (
            <Command text={restoreCommand({ mode, at, dump, keepCopy })} />
          ) : (
            <p className="text-[0.95rem] text-moss">Choose a moment first.</p>
          )}
          <ol className="flex list-decimal flex-col gap-1 pl-5 text-[0.95rem] text-moss">
            <li>It shows what the bucket holds and asks you to type &ldquo;restore&rdquo;.</li>
            <li>It stops msgproxy, the backup service and PostgreSQL{keepCopy ? ", and copies the data" : ""}.</li>
            <li>It restores, then ends every waiting message as unknown and every login, so nothing is sent twice.</li>
            <li>It starts everything again and takes a backup. Then this page lists what to check.</li>
          </ol>
        </div>
      </div>
    </Panel>
  );
}

/** What to check after a restore, until an operator says it is done. */
function Checklist({ r, now }: { r: Restored; now: number }) {
  const qc = useQueryClient();
  const review = useMutation({
    mutationFn: consoleApi.reviewRestore,
    onSuccess: () => void qc.invalidateQueries({ queryKey: ["console"] }),
  });
  const until = r.data_until ? formatDateTime(r.data_until) : "the moment restored";
  const item = (done: boolean | null, title: ReactNode, body: ReactNode) => (
    <li className="flex gap-3">
      <span
        aria-hidden="true"
        className={cx(
          "mt-0.5 inline-flex size-6 shrink-0 items-center justify-center rounded-full text-sm font-bold",
          done === true ? "bg-bottle text-leaf" : done === false ? "bg-brick-soft text-brick" : "bg-jute-soft text-ink",
        )}
      >
        {done === true ? "✓" : done === false ? "!" : "?"}
      </span>
      <div className="min-w-0">
        <p className="font-semibold">
          {title}
          {done !== null && <span className="sr-only">{done ? " (done)" : " (not done)"}</span>}
        </p>
        <div className="text-[0.95rem] text-moss">{body}</div>
      </div>
    </li>
  );
  return (
    <Panel
      tone="danger"
      title={`After the restore ${relativeTime(r.at, now)}: what to check`}
      description={`${r.by ?? "Someone"} ran msgproxy after-restore on ${formatDateTime(r.at)}. The restored data ends around ${until}: what happened after it is not in the database.`}
    >
      <ol className="flex flex-col gap-4">
        {item(
          r.backed_up_since,
          r.backed_up_since ? "A backup was taken after the restore" : "No backup since the restore",
          r.backed_up_since
            ? "restore.sh took one; the restored database can be restored again."
            : "Ask for one above (Back up now): until then, a second failure would go back to before the restore.",
        )}
        {item(
          null,
          `${r.messages_unknown} waiting message${r.messages_unknown === 1 ? "" : "s"} ended as unknown`,
          r.per_tenant.length > 0 ? (
            <>
              <p>
                They may have been sent after the backup, so they are never sent again. Each
                workspace&rsquo;s webhook was told (message.unknown); tell those who need to know,
                and let them decide what to send again.
              </p>
              <ul className="mt-2 flex flex-col gap-1">
                {r.per_tenant.map((t) => (
                  <li key={t.tenant_id}>
                    {t.name ? (
                      <Link className="font-semibold text-bottle underline underline-offset-4" to={`/tenants/${t.tenant_id}`}>
                        {t.name}
                      </Link>
                    ) : (
                      <span className="font-mono text-sm">{t.tenant_id}</span>
                    )}
                    : {t.messages}
                  </li>
                ))}
              </ul>
            </>
          ) : (
            "None was waiting."
          ),
        )}
        {item(
          null,
          `Payments after ${until}`,
          "Payments made in that time are not recorded here. Compare the payment provider's dashboard (SSLCommerz, Stripe) with Billing, and record bank transfers again.",
        )}
        {item(
          null,
          "Sign-ups, workspaces, keys and settings of that time",
          <>
            New accounts, workspaces, API keys and webhook settings of that time are gone and must
            be made again. Numbers linked then are still on their nodes:{" "}
            <Link className="font-semibold text-bottle underline underline-offset-4" to="/numbers">
              Numbers
            </Link>{" "}
            lists those waiting for a workspace.
          </>,
        )}
        {item(
          null,
          "Changes of that time that were undone",
          "API keys revoked, workspaces suspended, deletions asked for and plan changes made then are undone: do them again (the people who made them, or the logs of that time, tell).",
        )}
        {item(
          true,
          `Everyone was logged out (${r.logins_ended} login${r.logins_ended === 1 ? "" : "s"})`,
          "Logins and password-reset links of before the backup would have worked again.",
        )}
        {item(
          null,
          "The copy of the data from before the restore",
          "restore.sh kept it in a Docker volume …_pgdata_before_restore_…: docker volume rm it once all is well.",
        )}
      </ol>
      <div className="mt-5 flex flex-wrap items-center gap-3">
        <Button onClick={() => review.mutate()} busy={review.isPending}>
          All checked
        </Button>
        <span className="text-sm text-moss">Recorded in the audit log; the Overview stops asking.</span>
      </div>
      {review.isError && (
        <Notice tone="error" className="mt-3">
          {errorMessage(review.error)}
        </Notice>
      )}
    </Panel>
  );
}

/** A command to run on the server, with a button that copies it. */
function Command({ text }: { text: string }) {
  const [copied, setCopied] = useState(false);
  return (
    <div className="flex flex-col items-start gap-2">
      <pre
        aria-label="The restore command"
        className="w-full rounded-field bg-paddy px-4 py-3 font-mono text-[0.85rem] leading-relaxed break-all whitespace-pre-wrap"
      >
        {text}
      </pre>
      <Button
        variant="secondary"
        size="sm"
        onClick={() => {
          void navigator.clipboard?.writeText(text).then(
            () => setCopied(true),
            () => setCopied(false),
          );
        }}
      >
        {copied ? "Copied" : "Copy the command"}
      </Button>
    </div>
  );
}
