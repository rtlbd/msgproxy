// Deletions: the workspaces in their grace period, and cancelling one (docs/console-api.md).
// The purge job deletes each when its time comes; invoices and payments stay.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { Button, ConfirmDialog, Empty, Notice, PageHeader, Spinner, Table, cx, formatDateTime, relativeTime, td, th } from "../../ui";
import { consoleApi, type ConsoleDeletion } from "../api";
import { link } from "./tenants";

/** Who asked for a deletion, in words. */
export function requester(d: Pick<ConsoleDeletion, "requested_by">) {
  const by = d.requested_by;
  if (by.type === "operator") return `operator ${by.name ?? ""}`.trim();
  if (by.type === "user") return by.name ?? "the owner";
  return by.type;
}

export function DeletionsPage() {
  const list = useQuery({ queryKey: ["console", "deletions"], queryFn: consoleApi.deletions });
  const [cancelling, setCancelling] = useState<ConsoleDeletion | null>(null);
  const [done, setDone] = useState<string | null>(null);
  const qc = useQueryClient();
  const cancel = useMutation({
    mutationFn: (d: ConsoleDeletion) => consoleApi.cancelDeletion(d.tenant_id),
    onSuccess: (r, d) => {
      setCancelling(null);
      setDone(`${d.display_name} is kept: it is ${r.status} again.`);
      void qc.invalidateQueries({ queryKey: ["console"] });
    },
  });
  return (
    <>
      <PageHeader title="Deletions">
        Workspaces their owner asked to delete. They send nothing; their data goes at the time
        shown{list.data ? `, ${list.data.grace_days} days after the request` : ""}. Until then,
        the deletion can be cancelled here or by the owner. Invoices and payments are kept.
      </PageHeader>
      {done && <Notice tone="success" className="mb-4">{done}</Notice>}
      {list.isPending && <Spinner label="Loading deletions" />}
      {list.isError && <Notice tone="error">{errorMessage(list.error)}</Notice>}
      {list.data && list.data.deletions.length === 0 && <Empty title="No workspace is being deleted" />}
      {list.data && list.data.deletions.length > 0 && (
        <Table caption="Pending deletions">
          <thead>
            <tr>
              <th className={th}>Workspace</th>
              <th className={th}>Asked</th>
              <th className={th}>Data goes</th>
              <th className={th}>
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {list.data.deletions.map((d) => (
              <tr key={d.tenant_id}>
                <td className={td}>
                  <Link className={link} to={`/tenants/${d.tenant_id}`}>
                    {d.display_name}
                  </Link>
                  <span className="block font-mono text-sm text-moss">{d.name}</span>
                </td>
                <td className={td}>
                  <span className="block whitespace-nowrap">{formatDateTime(d.requested_at)}</span>
                  <span className="block text-sm text-moss">by {requester(d)}</span>
                </td>
                <td className={cx(td, "whitespace-nowrap")}>
                  {d.purging ? (
                    <span className="font-semibold text-brick">being deleted now</span>
                  ) : (
                    <>
                      <span className="block">{formatDateTime(d.purge_at)}</span>
                      <span className="block text-sm text-moss">{relativeTime(d.purge_at)}</span>
                    </>
                  )}
                </td>
                <td className={cx(td, "whitespace-nowrap")}>
                  {!d.purging && (
                    <Button
                      size="sm"
                      variant="secondary"
                      aria-label={`Cancel the deletion of ${d.display_name}`}
                      onClick={() => setCancelling(d)}
                    >
                      Cancel
                    </Button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      <ConfirmDialog
        open={cancelling !== null}
        title={`Keep ${cancelling?.display_name ?? ""}?`}
        confirmLabel="Cancel the deletion"
        tone="primary"
        busy={cancel.isPending}
        error={cancel.error ? errorMessage(cancel.error) : null}
        onConfirm={() => cancelling && cancel.mutate(cancelling)}
        onClose={() => {
          setCancelling(null);
          cancel.reset();
        }}
      >
        It gets back the standing it had ({cancelling?.status_before}). Its numbers were removed
        when the deletion started and do not come back. The owner is told by e-mail.
      </ConfirmDialog>
    </>
  );
}
