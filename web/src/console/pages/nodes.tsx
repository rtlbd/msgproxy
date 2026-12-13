// Nodes: `node list / add / remove / enable / disable / reset` as a page. A node's key and
// secrets go to msgproxy once, are sealed there, and are never shown again.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { errorMessage } from "../../api/errors";
import { Button, ConfirmDialog, CopyField, Field, Input, Notice, PageHeader, Panel, Select, Spinner, Table, cx, relativeTime, td, th } from "../../ui";
import { consoleApi, type NodeAdd, type NodeInfo } from "../api";

// The words of `node list`. An unknown state (a newer server) is shown as it comes.
const CIRCUIT: Record<NodeInfo["circuit"], string> = { closed: "closed", open: "open", probing: "probing" };

export function NodesPage() {
  const nodes = useQuery({ queryKey: ["console", "nodes"], queryFn: consoleApi.nodes, refetchInterval: 15_000 });
  const [adding, setAdding] = useState(false);
  const [removing, setRemoving] = useState<NodeInfo | null>(null);
  const [note, setNote] = useState<string | null>(null);
  const qc = useQueryClient();
  const refresh = () => qc.invalidateQueries({ queryKey: ["console", "nodes"] });
  const action = useMutation({
    mutationFn: (a: { name: string; action: "enable" | "disable" | "reset" }) => consoleApi.nodeAction(a.name, a.action),
    onSuccess: (_, a) => {
      setNote(`Node ${a.name}: ${a.action === "reset" ? "circuit closed" : `${a.action}d`}.`);
      void refresh();
    },
  });
  const remove = useMutation({
    mutationFn: (n: NodeInfo) => consoleApi.removeNode(n.name, n.assigned_sessions > 0),
    onSuccess: (r) => {
      setRemoving(null);
      setNote(`Node ${r.removed} removed${r.assigned_sessions ? `; ${r.assigned_sessions} number(s) unassigned` : ""}.`);
      void refresh();
    },
  });
  return (
    <>
      <PageHeader title="Nodes">
        The gateways and Cloud API accounts msgproxy sends through. Nodes from the configuration file are changed there.
      </PageHeader>
      {note && <Notice tone="success" className="mb-4">{note}</Notice>}
      {action.error && <Notice tone="error" className="mb-4">{errorMessage(action.error)}</Notice>}
      {nodes.data && (
        <div className="mb-4">
          {nodes.data.can_add ? (
            <Button onClick={() => setAdding(!adding)}>{adding ? "Close the form" : "Add a node"}</Button>
          ) : (
            <Notice>Nodes cannot be added here: msgproxy has no secret key to seal their keys with.</Notice>
          )}
        </div>
      )}
      {adding && (
        <AddNode
          onDone={(text) => {
            setAdding(false);
            setNote(text);
            void refresh();
          }}
        />
      )}
      {nodes.isPending && <Spinner label="Loading nodes" />}
      {nodes.isError && <Notice tone="error">{errorMessage(nodes.error)}</Notice>}
      {nodes.data && (
        <Table caption="Nodes">
          <thead>
            <tr>
              <th className={th}>Node</th>
              <th className={th}>In use</th>
              <th className={cx(th, "text-right")}>Numbers</th>
              <th className={th}>Circuit</th>
              <th className={th}>Last good poll</th>
              <th className={th}>
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {nodes.data.nodes.map((n) => (
              <tr key={n.name}>
                <td className={td}>
                  <span className="font-semibold">{n.name}</span>
                  <span className="block text-sm text-moss">
                    {n.provider === "meta-cloud" ? "Cloud API" : "wa-gateway"}, from {n.source === "config" ? "the configuration file" : n.source === "database" ? "the Console or CLI" : "the database, not usable here"}
                  </span>
                </td>
                <td className={cx(td, n.in_use !== "yes" && "font-semibold text-brick")}>{n.in_use}</td>
                <td className={cx(td, "text-right tabular-nums")}>
                  {n.assigned_sessions} of {n.sessions}
                  {n.max_sessions !== null && <span className="block text-sm text-moss">room for {n.max_sessions}</span>}
                </td>
                <td className={td}>
                  <span className={cx("font-semibold", n.circuit === "closed" ? "text-bottle" : "text-brick")}>{CIRCUIT[n.circuit] ?? n.circuit}</span>
                  {n.consecutive_failures > 0 && <span className="block text-sm text-moss">{n.consecutive_failures} failures in a row</span>}
                  {/* The last error is kept after the node recovers; shown only while it still fails. */}
                  {n.last_error && (n.consecutive_failures > 0 || n.circuit !== "closed") && (
                    <span className="block max-w-[22rem] text-sm break-words text-moss">{n.last_error}</span>
                  )}
                </td>
                <td className={cx(td, "whitespace-nowrap text-moss")}>{n.polled ? relativeTime(n.last_success_at) : "never"}</td>
                <td className={cx(td, "whitespace-nowrap")}>
                  {n.in_use === "disabled" ? (
                    <Button size="sm" variant="quiet" onClick={() => action.mutate({ name: n.name, action: "enable" })}>
                      Enable<span className="sr-only"> {n.name}</span>
                    </Button>
                  ) : (
                    <Button size="sm" variant="quiet" onClick={() => action.mutate({ name: n.name, action: "disable" })}>
                      Disable<span className="sr-only"> {n.name}</span>
                    </Button>
                  )}
                  {n.circuit !== "closed" && (
                    <Button size="sm" variant="quiet" onClick={() => action.mutate({ name: n.name, action: "reset" })}>
                      Close circuit<span className="sr-only"> of {n.name}</span>
                    </Button>
                  )}
                  {n.source !== "config" && (
                    <Button size="sm" variant="quiet" onClick={() => setRemoving(n)}>
                      Remove<span className="sr-only"> {n.name}</span>
                    </Button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      <ConfirmDialog
        open={removing !== null}
        title={`Remove node ${removing?.name ?? ""}?`}
        confirmLabel="Remove node"
        busy={remove.isPending}
        error={remove.error ? errorMessage(remove.error) : null}
        onConfirm={() => removing && remove.mutate(removing)}
        onClose={() => {
          setRemoving(null);
          remove.reset();
        }}
      >
        {removing && removing.assigned_sessions > 0
          ? `Its ${removing.assigned_sessions} assigned number(s) are unassigned: their tenants can no longer send through them.`
          : "No number on it is assigned."}
      </ConfirmDialog>
    </>
  );
}

function AddNode({ onDone }: { onDone: (note: string) => void }) {
  const [form, setForm] = useState<NodeAdd>({ name: "", provider: "openwa", api_key: "" });
  const [maxSessions, setMaxSessions] = useState("");
  const [added, setAdded] = useState<string | null>(null);
  const add = useMutation({
    mutationFn: (node: NodeAdd) => consoleApi.addNode(node),
    onSuccess: (r) => {
      const what = `Node ${form.name.trim()} ${r.created ? "added" : "changed"}${r.answered ? `: it answered with ${r.answered[0]} ${r.answered[1]}` : ""}.`;
      if (r.verify_token) setAdded(r.verify_token);
      else onDone(what);
    },
  });
  const meta = form.provider === "meta-cloud";
  const set = (k: keyof NodeAdd) => (e: { target: { value: string } }) => setForm({ ...form, [k]: e.target.value });
  const submit = (e: FormEvent) => {
    e.preventDefault();
    const max = maxSessions.trim() ? Number(maxSessions) : undefined;
    add.mutate({
      ...form,
      name: form.name.trim(),
      base_url: form.base_url?.trim() || undefined,
      webhook_secret: form.webhook_secret || undefined,
      account_id: form.account_id?.trim() || undefined,
      verify_token: form.verify_token || undefined,
      max_sessions: Number.isInteger(max) ? max : undefined,
    });
  };
  if (added) {
    return (
      <Panel className="mb-6" title="Tell Meta this verify token">
        <p className="mb-3">It was made up now and is shown this once. Enter it in the Meta app's webhook settings.</p>
        <CopyField label="Verify token" value={added} />
        <div className="mt-4">
          <Button onClick={() => onDone(`Node ${form.name.trim()} added.`)}>Done</Button>
        </div>
      </Panel>
    );
  }
  return (
    <Panel className="mb-6" title="Add a node" description="msgproxy calls the node first, then stores its key and secrets sealed.">
      <form className="flex flex-col gap-4" onSubmit={submit} noValidate>
        {add.error && <Notice tone="error">{errorMessage(add.error)}</Notice>}
        <div className="grid gap-4 sm:grid-cols-2">
          <Field label="Name" hint="Stable: numbers are stored by it.">
            {(p) => <Input {...p} value={form.name} onChange={set("name")} />}
          </Field>
          <Field label="Kind">
            {(p) => (
              <Select {...p} value={form.provider} onChange={set("provider")}>
                <option value="openwa">wa-gateway node</option>
                <option value="meta-cloud">Cloud API business account</option>
              </Select>
            )}
          </Field>
          {!meta && (
            <Field label="Address" hint="For example http://10.77.0.13:2785, without /api">
              {(p) => <Input {...p} type="url" value={form.base_url ?? ""} onChange={set("base_url")} />}
            </Field>
          )}
          {meta && (
            <Field label="Business account id">
              {(p) => <Input {...p} value={form.account_id ?? ""} onChange={set("account_id")} />}
            </Field>
          )}
          <Field label={meta ? "Access token" : "API key"}>
            {(p) => <Input {...p} type="password" autoComplete="off" value={form.api_key} onChange={set("api_key")} />}
          </Field>
          <Field label={meta ? "App secret" : "Webhook secret"} hint={meta ? "Required." : "Empty: msgproxy makes one up."}>
            {(p) => <Input {...p} type="password" autoComplete="off" value={form.webhook_secret ?? ""} onChange={set("webhook_secret")} />}
          </Field>
          {meta ? (
            <Field label="Verify token" hint="Empty: msgproxy makes one up and shows it once.">
              {(p) => <Input {...p} autoComplete="off" value={form.verify_token ?? ""} onChange={set("verify_token")} />}
            </Field>
          ) : (
            <Field label="Room for numbers" hint="Empty: no limit.">
              {(p) => <Input {...p} inputMode="numeric" value={maxSessions} onChange={(e) => setMaxSessions(e.target.value)} />}
            </Field>
          )}
        </div>
        <div className="flex flex-wrap gap-5">
          <label className="flex items-center gap-2">
            <input type="checkbox" className="size-4 accent-bottle" checked={form.replace ?? false} onChange={(e) => setForm({ ...form, replace: e.target.checked })} />
            Replace a node of this name
          </label>
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              className="size-4 accent-bottle"
              checked={form.check === false}
              onChange={(e) => setForm({ ...form, check: e.target.checked ? false : undefined })}
            />
            Add it without calling it first
          </label>
        </div>
        <div>
          <Button type="submit" busy={add.isPending}>
            Add node
          </Button>
        </div>
      </form>
    </Panel>
  );
}
