// Plans: `plan list / set / delete` as a page. An empty limit is no limit; an empty price is
// none (the plan cannot be bought in that currency and interval). Public plans are offered in
// the App and on the pricing page.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { errorMessage } from "../../api/errors";
import { Button, ConfirmDialog, Field, Input, Notice, PageHeader, Panel, Spinner, Table, cx, td, th } from "../../ui";
import { formatMoney } from "../../app/pages/billing";
import {
  LIMITS,
  PRICE_SLOTS,
  amountText,
  consoleApi,
  limitText,
  planChange,
  priceChanges,
  priceKey,
  retentionChange,
  retentionText,
  type LimitKey,
  type Plan,
} from "../api";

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
        Each tenant is on one plan; its limits apply at once. Prices are what workspaces pay
        each period; public plans are the ones they can choose.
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
              <th className={cx(th, "text-right")}>Texts kept</th>
              <th className={th}>Prices</th>
              <th className={cx(th, "text-right")}>Tenants</th>
              <th className={th}>
                <span className="sr-only">Actions</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {plans.data.map((p) => (
              <tr key={p.name}>
                <td className={cx(td, "font-semibold")}>
                  {p.name}
                  <span className="block text-sm font-normal text-moss">{p.public ? "Public" : "Not offered"}</span>
                </td>
                {LIMITS.map(([key]) => (
                  <td key={key} className={cx(td, "text-right tabular-nums", p[key] === null && "text-moss")}>
                    {limitText(p[key])}
                  </td>
                ))}
                <td className={cx(td, "text-right whitespace-nowrap tabular-nums", p.retention_days === null && "text-moss")}>
                  {retentionText(p.retention_days)}
                </td>
                <td className={cx(td, "text-sm whitespace-nowrap tabular-nums")}>
                  {p.prices.length === 0 ? (
                    <span className="text-moss">none</span>
                  ) : (
                    p.prices.map((x) => (
                      <span key={priceKey(x.currency, x.interval)} className="block">
                        {formatMoney(x.amount, x.currency)} a {x.interval}
                      </span>
                    ))
                  )}
                </td>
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
  const [prices, setPrices] = useState<Record<string, string>>(() =>
    Object.fromEntries(
      PRICE_SLOTS.map(([c, i]) => {
        const amount = plan?.prices.find((x) => x.currency === c && x.interval === i)?.amount;
        return [priceKey(c, i), amount === undefined ? "" : amountText(amount)];
      }),
    ),
  );
  const [isPublic, setPublic] = useState(plan?.public ?? false);
  // A new plan keeps texts 90 days unless told otherwise, as msgproxy does.
  const [retention, setRetention] = useState(
    plan ? (plan.retention_days === null ? "" : String(plan.retention_days)) : "90",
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
    const priced = priceChanges(prices, plan);
    if ("error" in priced) {
      setProblem(priced.error);
      return;
    }
    const kept = retentionChange(retention, plan);
    if ("error" in kept) {
      setProblem(kept.error);
      return;
    }
    setProblem(null);
    const change = { ...result.change, ...kept, ...(priced.prices.length ? { prices: priced.prices } : {}) };
    if (!plan || plan.public !== isPublic) change.public = isPublic;
    save.mutate({ name: n, change });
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
        <div className="max-w-xs">
          <Field label="Texts kept, days" hint="Message and inbound texts are cleared after this; counts and invoices stay. Empty keeps them.">
            {(p) => (
              <Input {...p} inputMode="numeric" placeholder="forever" value={retention} onChange={(e) => setRetention(e.target.value)} />
            )}
          </Field>
        </div>
        <fieldset className="flex flex-col gap-3">
          <legend className="mb-2 font-semibold text-ink">Prices a period, before VAT</legend>
          <div className="grid gap-4 sm:grid-cols-4">
            {PRICE_SLOTS.map(([c, i]) => (
              <Field key={priceKey(c, i)} label={`${c} ${i === "month" ? "monthly" : "yearly"}`}>
                {(p) => (
                  <Input
                    {...p}
                    inputMode="decimal"
                    placeholder="none"
                    value={prices[priceKey(c, i)] ?? ""}
                    onChange={(e) => setPrices({ ...prices, [priceKey(c, i)]: e.target.value })}
                  />
                )}
              </Field>
            ))}
          </div>
          <label className="flex items-center gap-2">
            <input type="checkbox" className="size-4 accent-bottle" checked={isPublic} onChange={(e) => setPublic(e.target.checked)} />
            Public: offered on the pricing page and in the App
          </label>
        </fieldset>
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
