// Plans: `plan list / set / delete` as a page. An empty limit is no limit.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { errorMessage } from "../../api/errors";
import { Button, ConfirmDialog, Field, Input, Notice, PageHeader, Panel, Spinner, Table, cx, td, th } from "../../ui";
import { LIMITS, consoleApi, limitText, planChange, type LimitKey, type Plan } from "../api";

const PLAN_NAME = /^[a-z0-9][a-z0-9-]{0,62}$/;

export function PlansPage() {
  const plans = useQuery({ queryKey: ["console", "plans"], queryFn: consoleApi.plans });
  const [editing, setEditing] = useState<Plan | "new" | null>(null);
  const [deleting, setDeleting] = useState<Plan | null>(null);
  const qc = useQueryClient();
  const remove = useMutation({
    mutationFn: (name: string) => consoleApi.deletePlan(name),
    onSuccess: () => {
      setDeleting(null);
      void qc.invalidateQueries({ queryKey: ["console", "plans"] });
    },
  });
  return (
    <>
      <PageHeader title="Plans">
        Each tenant is on one plan; its limits apply at once. Prices come with billing.
      </PageHeader>
      <div className="mb-4">
        <Button onClick={() => setEditing("new")}>New plan</Button>
      </div>
      {editing && (
        <PlanForm
          key={editing === "new" ? "new" : editing.name}
          plan={editing === "new" ? undefined : editing}
          onDone={() => setEditing(null)}
        />
      )}
      {plans.isPending && <Spinner label="Loading plans" />}
      {plans.isError && <Notice tone="error">{errorMessage(plans.error)}</Notice>}
      {plans.data && (
        <Table caption="Plans">
          <thead>
            <tr>
              <th className={th}>Plan</th>
              {LIMITS.map(([key, label]) => (
                <th key={key} className={cx(th, "text-right")}>
                  {label}
                </th>
              ))}
              <th className={cx(th, "text-right")}>Tenants</th>
              <th className={th}>
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {plans.data.map((p) => (
              <tr key={p.name}>
                <td className={cx(td, "font-semibold")}>{p.name}</td>
                {LIMITS.map(([key]) => (
                  <td key={key} className={cx(td, "text-right tabular-nums", p[key] === null && "text-moss")}>
                    {limitText(p[key])}
                  </td>
                ))}
                <td className={cx(td, "text-right tabular-nums")}>{p.tenants}</td>
                <td className={cx(td, "whitespace-nowrap")}>
                  <Button size="sm" variant="quiet" onClick={() => setEditing(p)}>
                    Edit<span className="sr-only"> {p.name}</span>
                  </Button>
                  {p.name !== "default" && p.tenants === 0 && (
                    <Button size="sm" variant="quiet" onClick={() => setDeleting(p)}>
                      Delete<span className="sr-only"> {p.name}</span>
                    </Button>
                  )}
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
      <ConfirmDialog
        open={deleting !== null}
        title={`Delete plan ${deleting?.name ?? ""}?`}
        confirmLabel="Delete plan"
        busy={remove.isPending}
        error={remove.error ? errorMessage(remove.error) : null}
        onConfirm={() => deleting && remove.mutate(deleting.name)}
        onClose={() => {
          setDeleting(null);
          remove.reset();
        }}
      >
        No tenant is on it.
      </ConfirmDialog>
    </>
  );
}

function PlanForm({ plan, onDone }: { plan?: Plan; onDone: () => void }) {
  const [name, setName] = useState(plan?.name ?? "");
  const [fields, setFields] = useState<Partial<Record<LimitKey, string>>>(() =>
    Object.fromEntries(LIMITS.map(([k]) => [k, plan?.[k] == null ? "" : String(plan[k])])),
  );
  const [problem, setProblem] = useState<string | null>(null);
  const qc = useQueryClient();
  const save = useMutation({
    mutationFn: (args: { name: string; change: Parameters<typeof consoleApi.setPlan>[1] }) =>
      consoleApi.setPlan(args.name, args.change),
    onSuccess: async () => {
      await qc.invalidateQueries({ queryKey: ["console", "plans"] });
      onDone();
    },
  });
  const submit = (e: FormEvent) => {
    e.preventDefault();
    const n = name.trim();
    if (!PLAN_NAME.test(n)) {
      setProblem("Name: lower-case letters, digits and hyphens, starting with a letter or digit.");
      return;
    }
    const result = planChange(fields, plan);
    if ("error" in result) {
      setProblem(result.error);
      return;
    }
    setProblem(null);
    save.mutate({ name: n, change: result.change });
  };
  return (
    <Panel className="mb-6" title={plan ? `Plan ${plan.name}` : "New plan"} description="Leave a limit empty for no limit.">
      <form className="flex flex-col gap-4" onSubmit={submit} noValidate>
        {(problem || save.error) && <Notice tone="error">{problem ?? errorMessage(save.error)}</Notice>}
        {!plan && (
          <div className="max-w-xs">
            <Field label="Name">{(p) => <Input {...p} value={name} onChange={(e) => setName(e.target.value)} />}</Field>
          </div>
        )}
        <div className="grid gap-4 sm:grid-cols-3">
          {LIMITS.map(([key, label]) => (
            <Field key={key} label={label}>
              {(p) => (
                <Input
                  {...p}
                  inputMode="numeric"
                  placeholder="no limit"
                  value={fields[key] ?? ""}
                  onChange={(e) => setFields({ ...fields, [key]: e.target.value })}
                />
              )}
            </Field>
          ))}
        </div>
        <div className="flex gap-2">
          <Button type="submit" busy={save.isPending}>
            Save plan
          </Button>
          <Button variant="secondary" onClick={onDone}>
            Cancel
          </Button>
        </div>
      </form>
    </Panel>
  );
}
