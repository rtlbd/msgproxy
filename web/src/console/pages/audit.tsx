// The whole audit log: every tenant, every kind of actor, the operators' reads on request.

import { keepPreviousData, useInfiniteQuery } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link, useSearchParams } from "react-router";
import type { AuditRecord } from "../../api/types";
import { errorMessage } from "../../api/errors";
import { Button, Empty, Field, Input, Notice, PageHeader, Panel, Select, Spinner, Table, cx, formatDateTime, td, th } from "../../ui";
import { consoleApi, type ConsoleAuditRecord } from "../api";

const ACTORS: Record<string, string> = {
  api_key: "API key",
  user: "Person",
  operator: "Operator",
  system: "msgproxy",
};

function actorText(r: AuditRecord) {
  const who = r.actor.name ?? r.actor.id ?? "";
  return who ? `${ACTORS[r.actor.type] ?? r.actor.type}: ${who}` : (ACTORS[r.actor.type] ?? r.actor.type);
}

function detailText(detail: unknown) {
  if (detail == null) return "";
  const text = JSON.stringify(detail);
  return text === "{}" ? "" : text;
}

/** Audit records as a table: when, who, what, on what. */
export function AuditTable({
  records,
  withTenant,
  phoneRows,
}: {
  records: (AuditRecord | ConsoleAuditRecord)[];
  withTenant?: boolean;
  phoneRows?: number;
}) {
  if (records.length === 0) return <Empty title="No records" />;
  return (
    <Table caption="Audit records" phoneRows={phoneRows}>
      <thead>
        <tr>
          <th className={th}>When</th>
          {withTenant && <th className={th}>Tenant</th>}
          <th className={th}>Who</th>
          <th className={th}>What</th>
          <th className={th}>Detail</th>
        </tr>
      </thead>
      <tbody>
        {records.map((r) => {
          const tenant = (r as ConsoleAuditRecord).tenant_name;
          const tenantId = (r as ConsoleAuditRecord).tenant_id;
          return (
            <tr key={r.id}>
              <td className={cx(td, "whitespace-nowrap")}>{formatDateTime(r.at)}</td>
              {withTenant && (
                <td className={td}>
                  {tenant && tenantId ? (
                    <Link className="font-semibold text-bottle underline underline-offset-4" to={`/tenants/${tenantId}`}>
                      {tenant}
                    </Link>
                  ) : (
                    <span className="text-moss">—</span>
                  )}
                </td>
              )}
              <td className={cx(td, "break-words")}>{actorText(r)}</td>
              <td className={cx(td, "font-mono text-[0.88rem] whitespace-nowrap")}>{r.action}</td>
              <td className={cx(td, "max-w-[28rem] font-mono text-[0.8rem] break-all text-moss")}>
                {r.target && <span className="block text-ink">{`${r.target.type} ${r.target.id ?? ""}`}</span>}
                {detailText(r.detail)}
              </td>
            </tr>
          );
        })}
      </tbody>
    </Table>
  );
}

export function AuditLogPage() {
  const [params, setParams] = useSearchParams();
  const filters = {
    tenant: params.get("tenant") ?? undefined,
    action: params.get("action") ?? undefined,
    actor_type: params.get("actor_type") ?? undefined,
    reads: params.get("reads") === "true",
  };
  const [action, setAction] = useState(filters.action ?? "");
  const log = useInfiniteQuery({
    queryKey: ["console", "audit", filters],
    queryFn: ({ pageParam }) => consoleApi.audit(filters, pageParam),
    initialPageParam: null as number | null,
    getNextPageParam: (last) => last.next_before,
    placeholderData: keepPreviousData,
  });
  const set = (key: string, value: string | undefined) => {
    const next = new URLSearchParams(params);
    if (value) next.set(key, value);
    else next.delete(key);
    setParams(next);
  };
  const submit = (e: FormEvent) => {
    e.preventDefault();
    set("action", action.trim() || undefined);
  };
  const records = log.data?.pages.flatMap((p) => p.records) ?? [];
  return (
    <>
      <PageHeader title="Audit log">
        Who did what, in every tenant: people, API keys, operators and msgproxy itself.
      </PageHeader>
      <Panel className="mb-6">
        <form className="flex flex-wrap items-end gap-3" onSubmit={submit}>
          <div className="w-56">
            <Field label="Action" hint="For example tenant.suspend">
              {(p) => <Input {...p} value={action} onChange={(e) => setAction(e.target.value)} />}
            </Field>
          </div>
          <div className="w-44">
            <Field label="Who">
              {(p) => (
                <Select {...p} value={filters.actor_type ?? ""} onChange={(e) => set("actor_type", e.target.value || undefined)}>
                  <option value="">Anyone</option>
                  {Object.entries(ACTORS).map(([k, v]) => (
                    <option key={k} value={k}>
                      {v}
                    </option>
                  ))}
                </Select>
              )}
            </Field>
          </div>
          <label className="flex min-h-11 items-center gap-2">
            <input
              type="checkbox"
              className="size-4 accent-bottle"
              checked={filters.reads}
              onChange={(e) => set("reads", e.target.checked ? "true" : undefined)}
            />
            Operators' reads too
          </label>
          <Button type="submit" variant="secondary">
            Filter
          </Button>
          {filters.tenant && (
            <Button variant="quiet" onClick={() => set("tenant", undefined)}>
              Every tenant
            </Button>
          )}
        </form>
      </Panel>
      {log.isPending && <Spinner label="Loading the audit log" />}
      {log.isError && <Notice tone="error">{errorMessage(log.error)}</Notice>}
      {log.data && <AuditTable records={records} withTenant />}
      {log.hasNextPage && (
        <div className="mt-4">
          <Button variant="secondary" busy={log.isFetchingNextPage} onClick={() => log.fetchNextPage()}>
            Older records
          </Button>
        </div>
      )}
    </>
  );
}
