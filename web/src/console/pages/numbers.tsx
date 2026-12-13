// Numbers across every node: who has each, whether it can send, and `session assign /
// unassign`.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import { Button, ConfirmDialog, Empty, Field, Input, Notice, PageHeader, Select, Spinner, Table, cx, td, th } from "../../ui";
import { consoleApi, type SessionInfo } from "../api";
import { link } from "./tenants";

type Show = "all" | "assigned" | "unassigned";

export function NumbersOverviewPage() {
  const [show, setShow] = useState<Show>("all");
  const sessions = useQuery({
    queryKey: ["console", "sessions", show],
    queryFn: () => consoleApi.sessions(show === "all" ? {} : { unassigned: show === "unassigned" }),
    refetchInterval: 15_000,
  });
  const [assigning, setAssigning] = useState<SessionInfo | null>(null);
  const [unassigning, setUnassigning] = useState<SessionInfo | null>(null);
  const qc = useQueryClient();
  const unassign = useMutation({
    mutationFn: (s: SessionInfo) => consoleApi.unassign(s.node, s.remote_id),
    onSuccess: () => {
      setUnassigning(null);
      void qc.invalidateQueries({ queryKey: ["console"] });
    },
  });
  const names = new Map((sessions.data?.tenants ?? []).map((t) => [t.id, t.name]));
  return (
    <>
      <PageHeader title="Numbers">Every number on every node, with its health as routing sees it.</PageHeader>
      <div className="mb-4 w-56">
        <Field label="Show">
          {(p) => (
            <Select {...p} value={show} onChange={(e) => setShow(e.target.value as Show)}>
              <option value="all">Every number</option>
              <option value="assigned">Assigned to a tenant</option>
              <option value="unassigned">Waiting for a tenant</option>
            </Select>
          )}
        </Field>
      </div>
      {sessions.isPending && <Spinner label="Loading numbers" />}
      {sessions.isError && <Notice tone="error">{errorMessage(sessions.error)}</Notice>}
      {sessions.data && sessions.data.sessions.length === 0 && <Empty title="No numbers here" />}
      {sessions.data && sessions.data.sessions.length > 0 && (
        <Table caption="Numbers">
          <thead>
            <tr>
              <th className={th}>Number</th>
              <th className={th}>Node</th>
              <th className={th}>Tenant and pool</th>
              <th className={th}>Can send</th>
              <th className={th}>
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {sessions.data.sessions.map((s) => (
              <tr key={s.id}>
                <td className={td}>
                  <span className="font-semibold">{s.phone ?? s.name ?? "not linked"}</span>
                  <span className="block font-mono text-sm text-moss">{s.remote_id}</span>
                </td>
                <td className={td}>{s.node}</td>
                <td className={td}>
                  {s.tenant_id ? (
                    <>
                      <Link className={link} to={`/tenants/${s.tenant_id}`}>
                        {names.get(s.tenant_id) ?? s.tenant_id}
                      </Link>
                      <span className="block text-sm text-moss">pool {s.pool}</span>
                    </>
                  ) : (
                    <span className="text-moss">nobody</span>
                  )}
                </td>
                <td className={td}>
                  <span className={cx("font-semibold", s.eligible ? "text-bottle" : "text-brick")}>{s.eligible ? "yes" : s.status}</span>
                  {s.explanations.map((x) => (
                    <span key={x.code} className="block max-w-[24rem] text-sm text-moss">
                      {x.text}
                    </span>
                  ))}
                </td>
                <td className={cx(td, "whitespace-nowrap")}>
                  {s.tenant_id ? (
                    !s.self_service && (
                      <Button size="sm" variant="quiet" onClick={() => setUnassigning(s)}>
                        Unassign<span className="sr-only"> {s.remote_id}</span>
                      </Button>
                    )
                  ) : (
                    <Button size="sm" variant="quiet" onClick={() => setAssigning(s)}>
                      Assign<span className="sr-only"> {s.remote_id}</span>
                    </Button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      {assigning && sessions.data && (
        <AssignDialog session={assigning} tenants={sessions.data.tenants} onClose={() => setAssigning(null)} />
      )}
      <ConfirmDialog
        open={unassigning !== null}
        title={`Unassign ${unassigning?.phone ?? unassigning?.remote_id ?? ""}?`}
        confirmLabel="Unassign"
        busy={unassign.isPending}
        error={unassign.error ? errorMessage(unassign.error) : null}
        onConfirm={() => unassigning && unassign.mutate(unassigning)}
        onClose={() => {
          setUnassigning(null);
          unassign.reset();
        }}
      >
        Its tenant can no longer send through it. Messages pinned to it fail.
      </ConfirmDialog>
    </>
  );
}

function AssignDialog({
  session,
  tenants,
  onClose,
}: {
  session: SessionInfo;
  tenants: { id: string; name: string }[];
  onClose: () => void;
}) {
  const [tenant, setTenant] = useState(tenants[0]?.id ?? "");
  const [pool, setPool] = useState("default");
  const qc = useQueryClient();
  const assign = useMutation({
    mutationFn: () => consoleApi.assign({ node: session.node, session: session.remote_id, tenant_id: tenant, pool: pool.trim() }),
    onSuccess: () => {
      void qc.invalidateQueries({ queryKey: ["console"] });
      onClose();
    },
  });
  return (
    <ConfirmDialog
      open
      title={`Assign ${session.phone ?? session.remote_id}`}
      confirmLabel="Assign"
      tone="primary"
      busy={assign.isPending}
      error={assign.error ? errorMessage(assign.error) : null}
      onConfirm={() => assign.mutate()}
      onClose={onClose}
    >
      <form
        className="flex flex-col gap-4"
        onSubmit={(e: FormEvent) => {
          e.preventDefault();
          assign.mutate();
        }}
      >
        <Field label="Tenant">
          {(p) => (
            <Select {...p} value={tenant} onChange={(e) => setTenant(e.target.value)}>
              {tenants.map((t) => (
                <option key={t.id} value={t.id}>
                  {t.name}
                </option>
              ))}
            </Select>
          )}
        </Field>
        <Field label="Pool">{(p) => <Input {...p} value={pool} onChange={(e) => setPool(e.target.value)} />}</Field>
      </form>
    </ConfirmDialog>
  );
}
