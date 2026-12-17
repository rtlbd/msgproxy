// Backups: the state of the database backups, as the backup service records it and PostgreSQL's
// WAL archiver shows it (docs/console-api.md, "Backups"). Read only: backups are taken and
// restored with the service's commands on the server, never from a browser.

import { useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { errorMessage } from "../../api/errors";
import { formatBytes } from "../../app/pages/data";
import { Empty, Notice, PageHeader, Panel, Spinner, Table, cx, formatDateTime, relativeTime, td, th } from "../../ui";
import { BACKUP_STATE_TITLE, consoleApi, type BackupRun, type Backups } from "../api";
import { Figure } from "./overview";

const DAY = 86_400_000;
const WEEKDAYS = ["", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

const STATE_TONE = { ok: "success", warning: "warning", failing: "error", off: "warning" } as const;

export function BackupsPage() {
  const backups = useQuery({ queryKey: ["console", "backups"], queryFn: consoleApi.backups, refetchInterval: 60_000 });
  return (
    <>
      <PageHeader title="Backups">
        The database&rsquo;s backups, as the backup service reports them. Nothing is changed from
        here: backups are taken and restored with its commands on the server
        (docs/operations.md, &ldquo;Backups and restore&rdquo;). Refreshed every minute.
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
  const restoredLately = b.restored && age(b.restored.at) < 14 * DAY;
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

      {restoredLately && b.restored && (
        <Notice tone="info" title={`Restored from a backup ${relativeTime(b.restored.at, now)}`}>
          <p>
            {b.restored.by ? `${b.restored.by} ran` : "Someone ran"} msgproxy after-restore on{" "}
            {formatDateTime(b.restored.at)}: {b.restored.messages_unknown} message
            {b.restored.messages_unknown === 1 ? "" : "s"} that were waiting ended as unknown
            {b.restored.tenants ? ` in ${b.restored.tenants} workspace${b.restored.tenants === 1 ? "" : "s"}` : ""}, and{" "}
            {b.restored.logins_ended} login{b.restored.logins_ended === 1 ? "" : "s"} ended. What happened between the
            backup and the restore is not in the database: payments and sign-ups of that time
            are best checked against the payment provider.
          </p>
        </Notice>
      )}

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

      <Panel
        title="Restoring"
        description="On the server, never from here: it stops msgproxy, keeps a copy of the current data, and ends every waiting message as unknown so nothing is sent twice."
      >
        <pre className="overflow-x-auto rounded-field bg-paddy px-4 py-3 font-mono text-[0.85rem] leading-relaxed">
          {"export WALG_PGP_KEY_PASSPHRASE='…'\n"}
          {"# as it was at a moment (UTC); without --to, up to the newest WAL\n"}
          {"ops/backup/restore.sh --key backup-private.asc --to 2026-12-17T08:30:00Z\n"}
          {"# from a daily dump, when the WAL cannot be used\n"}
          {"ops/backup/restore.sh --key backup-private.asc --dump latest"}
        </pre>
        <p className="mt-3 text-[0.95rem] text-moss">
          docs/operations.md, &ldquo;Restoring&rdquo;, has the steps and what to check afterwards.
        </p>
      </Panel>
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
