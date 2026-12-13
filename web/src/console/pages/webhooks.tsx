// Tenants' webhook endpoints that fail or are paused, and replaying their failed events on the
// tenant's behalf (recorded in the tenant's audit log as the operator's).

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { Button, Empty, Notice, PageHeader, Spinner, Table, cx, relativeTime, td, th } from "../../ui";
import { consoleApi, type TroubledEndpoint } from "../api";
import { link } from "./tenants";

/** The day before, as an RFC 3339 time: the default start of a replay. */
export function dayBefore(now = Date.now()) {
  return new Date(now - 24 * 3600 * 1000).toISOString().replace(/\.\d{3}Z$/, "Z");
}

export function WebhooksPage() {
  const endpoints = useQuery({ queryKey: ["console", "webhooks"], queryFn: consoleApi.webhooks, refetchInterval: 30_000 });
  return (
    <>
      <PageHeader title="Webhooks">
        Tenants' endpoints whose last request failed, or that msgproxy paused after failures.
      </PageHeader>
      {endpoints.isPending && <Spinner label="Loading endpoints" />}
      {endpoints.isError && <Notice tone="error">{errorMessage(endpoints.error)}</Notice>}
      {endpoints.data && endpoints.data.length === 0 && (
        <Empty title="Every endpoint is taking its events">Nothing failing, nothing paused.</Empty>
      )}
      {endpoints.data && endpoints.data.length > 0 && (
        <Table caption="Endpoints in trouble">
          <thead>
            <tr>
              <th className={th}>Tenant</th>
              <th className={th}>State</th>
              <th className={th}>Last error</th>
              <th className={th}>Failed events</th>
              <th className={th}>
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {endpoints.data.map((e) => (
              <Row key={e.tenant_id} e={e} />
            ))}
          </tbody>
        </Table>
      )}
    </>
  );
}

function Row({ e }: { e: TroubledEndpoint }) {
  const qc = useQueryClient();
  const [result, setResult] = useState<string | null>(null);
  const replay = useMutation({
    mutationFn: () => consoleApi.replayFailed(e.tenant_id, dayBefore()),
    onSuccess: (r) => {
      setResult(`${r.replayed} event(s) sent again${r.more ? "; more remain" : ""}.`);
      void qc.invalidateQueries({ queryKey: ["console", "webhooks"] });
    },
  });
  return (
    <tr>
      <td className={td}>
        <Link className={link} to={`/tenants/${e.tenant_id}`}>
          {e.tenant_name}
        </Link>
        <span className="block max-w-[20rem] font-mono text-sm break-all text-moss">{e.url}</span>
      </td>
      <td className={td}>
        <span className={cx("font-semibold", e.state === "paused" ? "text-brick" : "text-ink")}>{e.state}</span>
        <span className="block text-sm text-moss">
          {e.consecutive_failures} failures in a row
          {e.paused_until && `, until ${relativeTime(e.paused_until)}`}
        </span>
      </td>
      <td className={cx(td, "max-w-[22rem] text-moss")}>
        {e.last_error ?? "—"}
        <span className="block text-sm">last success {relativeTime(e.last_success_at)}</span>
      </td>
      <td className={cx(td, "tabular-nums")}>{e.failed_events}</td>
      <td className={cx(td, "whitespace-nowrap")}>
        <Button size="sm" variant="secondary" busy={replay.isPending} onClick={() => replay.mutate()}>
          Replay the last day's failures
        </Button>
        {result && <span role="status" className="block text-sm text-bottle">{result}</span>}
        {replay.error && <span role="alert" className="block text-sm text-brick">{errorMessage(replay.error)}</span>}
      </td>
    </tr>
  );
}
