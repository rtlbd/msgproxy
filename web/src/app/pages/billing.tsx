// Billing, the owner's: the plan and its period, what is due and how to pay it, changing plan,
// invoices and the details printed on them. And the public pricing.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router";
import { api } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { keys, useBilling, usePayment, usePricing } from "../../api/queries";
import type {
  BillingPage as Page,
  BillingStatus,
  Currency,
  Interval,
  Invoice,
  Payment,
  PlanOffer,
  Subscription,
  Workspace,
  WorkspaceBilling,
} from "../../api/types";
import { Wordmark } from "../../ui/brand";
import {
  Button,
  ConfirmDialog,
  Empty,
  Field,
  Input,
  Meter,
  Notice,
  PageHeader,
  Panel,
  Select,
  Spinner,
  Table,
  cx,
  formatCount,
  formatDate,
  td,
  th,
} from "../../ui";
import { Scoped, textLink } from "./scope";

// ---- pure helpers -----------------------------------------------------------------------------

/** `BDT 1,500.00` from minor units (poisha, cents): as on the invoices msgproxy prints. */
export function formatMoney(amount: number, currency: string) {
  const sign = amount < 0 ? "-" : "";
  const abs = Math.abs(amount);
  const whole = Math.floor(abs / 100).toLocaleString("en-US");
  const cents = String(abs % 100).padStart(2, "0");
  return `${sign}${currency} ${whole}.${cents}`;
}

export const STATUS_WORDS: Record<BillingStatus, string> = {
  trialing: "Trial",
  active: "Paid",
  past_due: "Payment due",
  suspended: "Suspended",
  cancelled: "Cancelled",
};

const PROVIDER_NAMES: Record<string, string> = {
  sslcommerz: "SSLCommerz",
  stripe: "Stripe",
  bank: "Bank transfer",
};

export function providerName(id: string) {
  return PROVIDER_NAMES[id] ?? id;
}

export function intervalWord(interval: Interval) {
  return interval === "year" ? "a year" : "a month";
}

/** The price of `plan` in `currency` per `interval`, or null when it has none. */
export function priceOf(plan: PlanOffer, currency: Currency, interval: Interval) {
  return plan.prices.find((p) => p.currency === currency && p.interval === interval)?.amount ?? null;
}

/**
 * What choosing `target` does, as msgproxy decides it (docs/app-api.md): during a trial or
 * while unpaid at once; while paid, a dearer plan at once after paying the difference, any other
 * at the end of the period.
 */
export function planMove(
  sub: Subscription,
  current: PlanOffer | undefined,
  target: PlanOffer,
  interval: Interval,
): "same" | "now" | "upgrade" | "at_period_end" {
  if (target.name === sub.plan && interval === sub.interval) return "same";
  if (sub.status !== "active") return "now";
  if (interval !== sub.interval) return "at_period_end";
  const from = current ? priceOf(current, sub.currency, interval) : null;
  const to = priceOf(target, sub.currency, interval);
  return from !== null && to !== null && to > from ? "upgrade" : "at_period_end";
}

/** Where the subscription stands, in a sentence, and how urgent it is. */
export function standing(
  b: WorkspaceBilling | Subscription,
  now = Date.now(),
): { tone: "info" | "warning" | "error" | null; text: string } {
  const days = (iso: string | null) =>
    iso ? Math.ceil((new Date(iso).getTime() - now) / 86_400_000) : null;
  const paidUntil = "paid_until" in b ? b.paid_until : b.current_period_end;
  switch (b.status) {
    case "trialing": {
      const left = days(b.trial_ends_at);
      if (left === null) return { tone: null, text: "On a trial." };
      if (left <= 0) return { tone: "warning", text: "The trial has ended. Pay to keep sending." };
      return {
        tone: left <= 3 ? "warning" : null,
        text: `The trial ends in ${left} ${left === 1 ? "day" : "days"}, on ${formatDate(b.trial_ends_at!)}.`,
      };
    }
    case "active":
      return { tone: null, text: paidUntil ? `Paid until ${formatDate(paidUntil)}.` : "Paid." };
    case "past_due":
      return { tone: "warning", text: "A payment is due. Pay it before sending is suspended." };
    case "suspended":
      return { tone: "error", text: "Sending is suspended until the payment is made. Everything else still works." };
    case "cancelled":
      return { tone: "error", text: "The subscription has ended. Pay to start it again." };
  }
}

// ---- the page ---------------------------------------------------------------------------------

export function BillingPage() {
  return <Scoped need="owner" title="Billing" page={BillingView} />;
}

function BillingView({ workspace }: { workspace: Workspace }) {
  const billing = useBilling(workspace.id);
  const [params, setParams] = useSearchParams();
  const returned = params.get("payment");
  const b = billing.data;
  return (
    <>
      <PageHeader title="Billing">
        Your plan, what it costs and how to pay. Nothing renews by itself: you pay each period
        when it is due, and no card is stored.
      </PageHeader>
      {returned && (
        <PaymentReturn
          workspaceId={workspace.id}
          paymentId={returned}
          onDone={() => {
            params.delete("payment");
            params.delete("result");
            setParams(params, { replace: true });
          }}
        />
      )}
      {billing.isPending && <Spinner label="Loading billing" />}
      {billing.isError && <Notice tone="error">{errorMessage(billing.error)}</Notice>}
      {b && !b.subscription && (
        <Panel title={`The ${b.plan.name} plan`}>
          <p className="max-w-[60ch]">
            This workspace is not billed in the dashboard: the operator sets its plan. Contact
            them to change it.
          </p>
        </Panel>
      )}
      {b?.subscription && <Billed workspace={workspace} page={b} sub={b.subscription} />}
    </>
  );
}

function Billed({ workspace, page, sub }: { workspace: Workspace; page: Page; sub: Subscription }) {
  const upgrades = page.invoices.filter((i) => i.status === "open" && i.kind === "upgrade");
  return (
    <div className="flex flex-col gap-6">
      <PeriodPanel page={page} sub={sub} />
      {upgrades.map((i) => (
        <Panel
          key={i.id}
          title={`Pay for the ${i.plan} plan`}
          description={`The difference for the rest of this period, until ${formatDate(i.period_end)}. The plan changes as soon as it is paid.`}
        >
          <Amounts subtotal={i.subtotal} vat={i.vat} total={i.total} vatRate={i.vat_rate} currency={i.currency} />
          <PayButtons workspaceId={workspace.id} page={page} currency={i.currency} invoiceId={i.id} />
        </Panel>
      ))}
      <DuePanel workspace={workspace} page={page} sub={sub} />
      <PlansPanel workspace={workspace} page={page} sub={sub} />
      <Panel title="Usage this period">
        <div className="grid gap-6 sm:grid-cols-2">
          <Meter label="Messages this month" used={page.usage.messages.month.used} limit={page.usage.messages.month.limit} />
          <Meter label="Messages today" used={page.usage.messages.day.used} limit={page.usage.messages.day.limit} />
          <Meter label="Numbers" used={page.usage.sessions.used} limit={page.usage.sessions.limit} />
          <Meter label="Waiting to be sent" used={page.usage.queue.waiting} limit={page.usage.queue.limit} />
        </div>
      </Panel>
      <InvoicesPanel workspaceId={workspace.id} invoices={page.invoices} payments={page.payments} />
      <DetailsForm workspaceId={workspace.id} page={page} sub={sub} />
      <CancelPanel workspaceId={workspace.id} sub={sub} />
    </div>
  );
}

/**
 * The period as a ribbon: where it started, where it ends, where today is, and, when a payment is
 * late, the days of grace left before sending stops.
 */
export function PeriodRibbon({ sub, now: given }: { sub: Subscription; now?: number }) {
  const [mounted] = useState(() => Date.now());
  const now = given ?? mounted;
  const start = sub.status === "trialing" ? null : sub.current_period_start;
  const end = sub.status === "trialing" ? sub.trial_ends_at : sub.current_period_end;
  if (!end) return null;
  const endAt = new Date(end).getTime();
  const startAt = start ? new Date(start).getTime() : new Date(sub.status_changed_at).getTime();
  const late = sub.suspends_at && (sub.status === "past_due" || (sub.status === "trialing" && now > endAt));
  const stopAt = late ? new Date(sub.suspends_at!).getTime() : endAt;
  const span = Math.max(stopAt - startAt, 1);
  const at = (t: number) => `${Math.min(100, Math.max(0, ((t - startAt) / span) * 100))}%`;
  const label =
    sub.status === "trialing" ? "Trial" : sub.status === "active" ? "Paid period" : "Last period";
  return (
    <figure className="mt-5" aria-label={`${label}: ${formatDate(new Date(startAt).toISOString())} to ${formatDate(end)}`}>
      <div className="relative h-3 rounded-full bg-bottle/8">
        {/* The period, and the part of it gone by. */}
        <div
          className={cx("absolute inset-y-0 left-0 rounded-full", sub.status === "trialing" ? "bg-jute-soft" : "bg-bottle/25")}
          style={{ width: at(Math.min(endAt, stopAt)) }}
        />
        <div
          className={cx("absolute inset-y-0 left-0 rounded-full", sub.status === "trialing" ? "bg-jute" : "bg-bottle")}
          style={{ width: at(Math.min(now, endAt)) }}
        />
        {late && (
          <div
            className="absolute inset-y-0 rounded-r-full bg-[repeating-linear-gradient(135deg,var(--color-brick)_0_4px,var(--color-brick-soft)_4px_8px)]"
            style={{ left: at(endAt), right: 0 }}
          />
        )}
        <div
          className="absolute -top-1.5 h-6 w-1 -translate-x-1/2 rounded-full bg-ink ring-2 ring-leaf"
          style={{ left: at(now) }}
          aria-hidden="true"
        />
      </div>
      <figcaption className="mt-2 flex justify-between gap-3 text-sm text-moss tabular-nums">
        <span>{formatDate(new Date(startAt).toISOString())}</span>
        <span className={cx(late && "font-semibold text-ink")}>
          {late ? `Ended ${formatDate(end)}` : `Ends ${formatDate(end)}`}
        </span>
        {late && <span className="font-semibold text-brick">Sending stops {formatDate(sub.suspends_at!)}</span>}
      </figcaption>
    </figure>
  );
}

function PeriodPanel({ page, sub }: { page: Page; sub: Subscription }) {
  const s = standing(sub);
  return (
    <section className="rounded-panel border border-line bg-leaf p-5 sm:p-6">
      <div className="flex flex-wrap items-baseline justify-between gap-x-6 gap-y-2">
        <h2 className="text-[1.6rem] font-bold">
          The {sub.plan} plan
          <span className="ml-3 align-middle text-base font-semibold text-moss">{STATUS_WORDS[sub.status]}</span>
        </h2>
        <p className="text-moss">
          {sub.currency}, paid {sub.interval === "year" ? "yearly" : "monthly"}
        </p>
      </div>
      <p className={cx("mt-1", s.tone === "error" ? "font-semibold text-brick" : s.tone === "warning" ? "font-semibold text-ink" : "text-ink")}>
        {s.text}
      </p>
      {sub.next_plan && (sub.next_plan_at ?? sub.current_period_end) && (
        <p className="mt-1 text-moss">
          Moves to the {sub.next_plan} plan on {formatDate(sub.next_plan_at ?? sub.current_period_end ?? "")}.
        </p>
      )}
      {sub.cancel_at_period_end && (
        <p className="mt-1 text-moss">Cancelled: it ends with this period and is not renewed.</p>
      )}
      {page.tenant_status === "suspended" && sub.status !== "suspended" && sub.status !== "cancelled" && (
        <p className="mt-1 font-semibold text-brick">The operator has suspended this workspace.</p>
      )}
      <PeriodRibbon sub={sub} />
    </section>
  );
}

function Amounts({
  subtotal,
  vat,
  total,
  vatRate,
  currency,
}: {
  subtotal: number;
  vat: number;
  total: number;
  vatRate: number;
  currency: string;
}) {
  return (
    <dl className="grid max-w-[24rem] grid-cols-[1fr_auto] gap-x-6 gap-y-1 tabular-nums">
      {vat > 0 && (
        <>
          <dt className="text-moss">Plan</dt>
          <dd className="text-right">{formatMoney(subtotal, currency)}</dd>
          <dt className="text-moss">VAT {vatRate}%</dt>
          <dd className="text-right">{formatMoney(vat, currency)}</dd>
        </>
      )}
      <dt className="font-semibold">Total</dt>
      <dd className="text-right font-display text-[1.35rem] font-bold text-bottle">{formatMoney(total, currency)}</dd>
    </dl>
  );
}

function DuePanel({ workspace, page, sub }: { workspace: Workspace; page: Page; sub: Subscription }) {
  const due = page.due;
  const paidAhead = sub.status === "active";
  const title = paidAhead ? "Pay for the next period" : "Pay now";
  if (!due) {
    return (
      <Panel title={title}>
        <p className="max-w-[60ch] text-moss">
          The {sub.plan} plan has no price in {sub.currency} {sub.interval === "year" ? "yearly" : "monthly"}. Choose
          another plan or currency below, or contact the operator.
        </p>
      </Panel>
    );
  }
  return (
    <Panel
      title={title}
      description={`The ${due.plan} plan from ${formatDate(due.period_start)} to ${formatDate(due.period_end)}.${
        paidAhead ? " Paying early adds the period after the one you have." : ""
      }`}
    >
      <Amounts subtotal={due.subtotal} vat={due.vat} total={due.total} vatRate={page.vat_rate} currency={due.currency} />
      <PayButtons workspaceId={workspace.id} page={page} currency={due.currency} />
    </Panel>
  );
}

function PayButtons({
  workspaceId,
  page,
  currency,
  invoiceId,
}: {
  workspaceId: string;
  page: Page;
  currency: Currency;
  invoiceId?: string;
}) {
  const pay = useMutation({
    mutationFn: (provider: string) => api.checkout(workspaceId, provider, invoiceId),
    onSuccess: (c) => window.location.assign(c.url),
  });
  const usable = page.providers.filter((p) => p.currency === currency);
  const other = page.providers.filter((p) => p.currency !== currency);
  return (
    <div className="mt-5 flex flex-col gap-3">
      {pay.error && <Notice tone="error">{errorMessage(pay.error)}</Notice>}
      <div className="flex flex-wrap gap-3">
        {usable.map((p) => (
          <Button
            key={p.id}
            busy={pay.isPending && pay.variables === p.id}
            disabled={pay.isPending || pay.isSuccess}
            onClick={() => pay.mutate(p.id)}
          >
            Pay with {providerName(p.id)}
          </Button>
        ))}
      </div>
      {usable.length > 0 && (
        <p className="text-sm text-moss">
          {usable.some((p) => p.id === "sslcommerz") && "SSLCommerz takes cards, bKash, Nagad and internet banking. "}
          {usable.some((p) => p.id === "stripe") && "Stripe takes cards. "}
          You leave the dashboard to pay and come back here.
        </p>
      )}
      {other.length > 0 && (
        <p className="text-sm text-moss">
          To pay with {other.map((p) => providerName(p.id)).join(" or ")}, change the billing currency to{" "}
          {other[0]!.currency} below.
        </p>
      )}
      {page.bank_transfer && (
        <BankTransfer workspaceId={workspaceId} instructions={page.bank_transfer} invoiceId={invoiceId} invoices={page.invoices} />
      )}
      {usable.length === 0 && !page.bank_transfer && (
        <p className="text-moss">No way of paying in {currency} is set up. Contact the operator.</p>
      )}
    </div>
  );
}

function BankTransfer({
  workspaceId,
  instructions,
  invoiceId,
  invoices,
}: {
  workspaceId: string;
  instructions: string;
  invoiceId?: string;
  invoices: Invoice[];
}) {
  const qc = useQueryClient();
  const known = invoiceId
    ? invoices.find((i) => i.id === invoiceId)
    : invoices.find((i) => i.status === "open" && i.kind === "renewal");
  const issue = useMutation({
    mutationFn: () => api.issueInvoice(workspaceId),
    onSuccess: () => qc.invalidateQueries({ queryKey: keys.billing(workspaceId) }),
  });
  const invoice = known ?? issue.data?.invoice;
  return (
    <details className="rounded-field border border-line px-4 py-3">
      <summary className="cursor-pointer font-semibold text-bottle">Pay by bank transfer</summary>
      <p className="mt-2 whitespace-pre-line">{instructions}</p>
      {invoice ? (
        <p className="mt-2">
          Use <strong className="font-semibold">{invoice.number}</strong> as the reference and transfer{" "}
          <strong className="font-semibold">{formatMoney(invoice.total, invoice.currency)}</strong>.{" "}
          <a className={textLink} href={api.invoicePrintUrl(workspaceId, invoice.id)} target="_blank" rel="noopener">
            Print the invoice<span className="sr-only"> (opens in a new tab)</span>
          </a>
        </p>
      ) : (
        <div className="mt-3">
          <Button size="sm" variant="secondary" busy={issue.isPending} onClick={() => issue.mutate()}>
            Get an invoice to pay
          </Button>
          {issue.error && <p role="alert" className="mt-2 text-sm font-medium text-brick">{errorMessage(issue.error)}</p>}
        </div>
      )}
      <p className="mt-2 text-sm text-moss">
        The operator marks it paid when the money arrives; that can take a working day.
      </p>
    </details>
  );
}

const RETURN_TEXT: Record<Payment["status"], { tone: "success" | "info" | "warning" | "error"; title: string; body: string }> = {
  paid: { tone: "success", title: "Payment received", body: "Thank you. The receipt is below and on its way by e-mail." },
  pending: {
    tone: "info",
    title: "Waiting for the payment to be confirmed",
    body: "This usually takes a few seconds. You can leave this page; it is applied as soon as it is confirmed.",
  },
  review: {
    tone: "warning",
    title: "The payment is being checked",
    body: "It arrived, but it needs a look from the operator before it counts. You will get an e-mail.",
  },
  failed: { tone: "error", title: "The payment did not go through", body: "Nothing was charged. Try again, or use another way to pay." },
  cancelled: { tone: "info", title: "The payment was cancelled", body: "Nothing was charged." },
};

function PaymentReturn({ workspaceId, paymentId, onDone }: { workspaceId: string; paymentId: string; onDone: () => void }) {
  const payment = usePayment(workspaceId, paymentId);
  const qc = useQueryClient();
  const status = payment.data?.status;
  const [settled, setSettled] = useState<string | null>(null);
  if (status && status !== "pending" && settled !== status) {
    setSettled(status);
    void qc.invalidateQueries({ queryKey: keys.billing(workspaceId) });
    void qc.invalidateQueries({ queryKey: keys.me });
  }
  if (payment.isError) return null;
  if (!status) return <Spinner label="Checking the payment" />;
  const t = RETURN_TEXT[status];
  return (
    <Notice tone={t.tone} title={t.title} className="mb-6">
      {t.body}{" "}
      <button type="button" className={textLink} onClick={onDone}>
        Dismiss
      </button>
    </Notice>
  );
}

function PlansPanel({ workspace, page, sub }: { workspace: Workspace; page: Page; sub: Subscription }) {
  const qc = useQueryClient();
  const [interval, setCycle] = useState<Interval>(sub.interval);
  const [done, setDone] = useState<string | null>(null);
  const current = page.plans.find((p) => p.name === sub.plan);
  const change = useMutation({
    mutationFn: (plan: string) => api.changePlan(workspace.id, plan, interval),
    onSuccess: async (r, plan) => {
      setDone(
        r.change === "upgrade"
          ? `Pay the difference above to move to the ${plan} plan now.`
          : r.change === "at_period_end"
            ? `The ${plan} plan starts with the next period.`
            : r.change === "now"
              ? `You are on the ${plan} plan now.`
              : "Nothing changed.",
      );
      await qc.invalidateQueries({ queryKey: keys.billing(workspace.id) });
      await qc.invalidateQueries({ queryKey: keys.me });
    },
  });
  const years = page.plans.some((p) => p.prices.some((x) => x.interval === "year" && x.currency === sub.currency));
  return (
    <Panel
      title="Change plan"
      description="A dearer plan starts as soon as the difference for the rest of the period is paid; any other change starts with the next period. During a trial or while a payment is due, a change is immediate."
      actions={
        years && (
          <div className="flex rounded-field border border-line p-0.5" role="group" aria-label="Billing interval">
            {(["month", "year"] as const).map((i) => (
              <button
                key={i}
                type="button"
                aria-pressed={interval === i}
                onClick={() => setCycle(i)}
                className={cx("min-h-9 rounded-[4px] px-3 text-sm font-semibold", interval === i ? "bg-bottle text-leaf" : "text-bottle")}
              >
                {i === "month" ? "Monthly" : "Yearly"}
              </button>
            ))}
          </div>
        )
      }
    >
      {done && (
        <Notice tone="success" className="mb-4">
          {done}
        </Notice>
      )}
      {change.error && (
        <Notice tone="error" className="mb-4">
          {errorMessage(change.error)}
        </Notice>
      )}
      <Table caption="Plans">
        <thead>
          <tr>
            <th className={th}>Plan</th>
            <th className={cx(th, "text-right")}>Price</th>
            <th className={cx(th, "text-right")}>Messages a month</th>
            <th className={cx(th, "text-right")}>Numbers</th>
            <th className={th}>
              <span className="sr-only">Choose</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {page.plans.map((p) => {
            const price = priceOf(p, sub.currency, interval);
            const move = planMove(sub, current, p, interval);
            const pending = sub.next_plan === p.name;
            return (
              <tr key={p.name} className={cx(p.name === sub.plan && "bg-jute-soft/40")}>
                <td className={cx(td, "font-semibold")}>
                  {p.name}
                  {p.name === sub.plan && <span className="block text-sm font-normal text-moss">Your plan</span>}
                  {pending && <span className="block text-sm font-normal text-moss">From the next period</span>}
                </td>
                <td className={cx(td, "text-right whitespace-nowrap tabular-nums")}>
                  {price === null ? <span className="text-moss">Not offered</span> : formatMoney(price, sub.currency)}
                </td>
                <td className={cx(td, "text-right tabular-nums")}>{limit(p.messages_per_month)}</td>
                <td className={cx(td, "text-right tabular-nums")}>{limit(p.max_sessions)}</td>
                <td className={cx(td, "text-right")}>
                  {move !== "same" && price !== null && !pending && (
                    <Button
                      size="sm"
                      variant={move === "upgrade" ? "primary" : "secondary"}
                      busy={change.isPending && change.variables === p.name}
                      disabled={change.isPending}
                      onClick={() => change.mutate(p.name)}
                    >
                      {move === "upgrade" ? "Upgrade now" : move === "at_period_end" ? "Switch at period end" : "Switch now"}
                    </Button>
                  )}
                </td>
              </tr>
            );
          })}
        </tbody>
      </Table>
      <p className="mt-3 text-sm text-moss">
        Prices are {intervalWord(interval)}, before VAT{page.vat_rate ? ` of ${page.vat_rate}%` : ""}.
      </p>
    </Panel>
  );
}

function limit(n: number | null) {
  return n === null ? "No limit" : formatCount(n);
}

function InvoicesPanel({ workspaceId, invoices, payments }: { workspaceId: string; invoices: Invoice[]; payments: Payment[] }) {
  const shown = invoices.filter((i) => i.status !== "void");
  const failed = payments.filter((p) => p.status === "failed").slice(0, 3);
  return (
    <Panel title="Invoices and receipts" description="Open one to print it or save it as a PDF from your browser.">
      {failed.length > 0 && (
        <ul className="mb-4 flex flex-col gap-1 text-[0.95rem]">
          {failed.map((p) => (
            <li key={p.id} className="text-brick">
              {providerName(p.provider)} payment of {formatMoney(p.amount, p.currency)} on {formatDate(p.created_at)} did not go
              through{p.detail ? `: ${p.detail}` : "."}
            </li>
          ))}
        </ul>
      )}
      {shown.length === 0 ? (
        <Empty title="No invoices yet">The first one is issued when you pay.</Empty>
      ) : (
        <Table caption="Invoices">
          <thead>
            <tr>
              <th className={th}>Number</th>
              <th className={th}>Period</th>
              <th className={cx(th, "text-right")}>Total</th>
              <th className={th}>Status</th>
              <th className={th}>
                <span className="sr-only">Print</span>
              </th>
            </tr>
          </thead>
          <tbody>
            {shown.map((i) => (
              <tr key={i.id}>
                <td className={cx(td, "font-semibold whitespace-nowrap")}>{i.number}</td>
                <td className={td}>
                  {formatDate(i.period_start)} to {formatDate(i.period_end)}
                  <span className="block text-sm text-moss">
                    The {i.plan} plan{i.kind === "upgrade" ? ", upgrade" : ""}
                  </span>
                </td>
                <td className={cx(td, "text-right whitespace-nowrap tabular-nums")}>{formatMoney(i.total, i.currency)}</td>
                <td className={td}>{i.status === "paid" ? `Paid ${formatDate(i.paid_at ?? i.issued_at)}` : "Open"}</td>
                <td className={cx(td, "text-right")}>
                  <a className={textLink} href={api.invoicePrintUrl(workspaceId, i.id)} target="_blank" rel="noopener">
                    {i.status === "paid" ? "Receipt" : "Invoice"}
                    <span className="sr-only"> {i.number} (opens in a new tab)</span>
                  </a>
                </td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
    </Panel>
  );
}

function DetailsForm({ workspaceId, page, sub }: { workspaceId: string; page: Page; sub: Subscription }) {
  const qc = useQueryClient();
  const d = page.details;
  const [name, setName] = useState(d?.name ?? "");
  const [address, setAddress] = useState(d?.address ?? "");
  const [taxId, setTaxId] = useState(d?.tax_id ?? "");
  const [email, setEmail] = useState(d?.email ?? "");
  const [currency, setCurrency] = useState<Currency>(sub.currency);
  const save = useMutation({
    mutationFn: () => api.setBillingDetails(workspaceId, { name, address, tax_id: taxId, email, currency }),
    onSuccess: () => qc.invalidateQueries({ queryKey: keys.billing(workspaceId) }),
  });
  const submit = (e: FormEvent) => {
    e.preventDefault();
    save.mutate();
  };
  return (
    <Panel title="Billing details" description="Printed on your invoices. Receipts and reminders go to the owner and to the billing e-mail address.">
      <form className="grid gap-5 sm:grid-cols-2" onSubmit={submit}>
        {save.error && <Notice tone="error" className="sm:col-span-2">{errorMessage(save.error)}</Notice>}
        {save.isSuccess && !save.isPending && <Notice tone="success" className="sm:col-span-2">Billing details saved.</Notice>}
        <Field label="Company or name">
          {(p) => <Input {...p} maxLength={200} value={name} onChange={(e) => setName(e.target.value)} />}
        </Field>
        <Field label="BIN or VAT number" hint="Leave empty if you have none.">
          {(p) => <Input {...p} maxLength={200} value={taxId} onChange={(e) => setTaxId(e.target.value)} />}
        </Field>
        <div className="sm:col-span-2">
          <Field label="Address">
            {(p) => (
              <textarea
                {...p}
                rows={3}
                maxLength={500}
                value={address}
                onChange={(e) => setAddress(e.target.value)}
                className="w-full rounded-field border border-line bg-white px-3 py-2 text-ink"
              />
            )}
          </Field>
        </div>
        <Field label="Billing e-mail" hint="Optional: an accounts address that also gets receipts.">
          {(p) => <Input {...p} type="email" maxLength={254} value={email} onChange={(e) => setEmail(e.target.value)} />}
        </Field>
        <Field
          label="Currency"
          hint={currency !== sub.currency ? "Open invoices in the old currency are cancelled." : "BDT pays through SSLCommerz, USD through Stripe."}
        >
          {(p) => (
            <Select {...p} value={currency} onChange={(e) => setCurrency(e.target.value as Currency)}>
              <option value="BDT">BDT (taka)</option>
              <option value="USD">USD (US dollars)</option>
            </Select>
          )}
        </Field>
        <div className="sm:col-span-2">
          <Button type="submit" busy={save.isPending}>
            Save billing details
          </Button>
        </div>
      </form>
    </Panel>
  );
}

function CancelPanel({ workspaceId, sub }: { workspaceId: string; sub: Subscription }) {
  const qc = useQueryClient();
  const [asking, setAsking] = useState(false);
  const set = useMutation({
    mutationFn: (cancel: boolean) => api.setCancel(workspaceId, cancel),
    onSuccess: async () => {
      setAsking(false);
      await qc.invalidateQueries({ queryKey: keys.billing(workspaceId) });
    },
  });
  if (sub.status === "cancelled" || sub.status === "suspended") return null;
  const ends = sub.status === "trialing" ? sub.trial_ends_at : sub.current_period_end;
  return (
    <Panel tone="danger" title={sub.cancel_at_period_end ? "Cancelled" : "Cancel the subscription"}>
      {sub.cancel_at_period_end ? (
        <div className="flex flex-wrap items-center justify-between gap-4">
          <p className="max-w-[56ch]">Sending stops on {ends ? formatDate(ends) : "the end of the period"}. Changed your mind?</p>
          <Button variant="secondary" busy={set.isPending} onClick={() => set.mutate(false)}>
            Keep the subscription
          </Button>
        </div>
      ) : (
        <div className="flex flex-wrap items-center justify-between gap-4">
          <p className="max-w-[56ch]">
            It ends {ends ? `on ${formatDate(ends)}` : "with this period"}; no reminders are sent. Your messages and
            invoices stay readable.
          </p>
          <Button variant="danger" onClick={() => setAsking(true)}>
            Cancel subscription
          </Button>
        </div>
      )}
      {set.error && !asking && <Notice tone="error" className="mt-3">{errorMessage(set.error)}</Notice>}
      <ConfirmDialog
        open={asking}
        title="Cancel the subscription?"
        confirmLabel="Cancel subscription"
        busy={set.isPending}
        error={set.error ? errorMessage(set.error) : null}
        onConfirm={() => set.mutate(true)}
        onClose={() => setAsking(false)}
      >
        Sending stops {ends ? `on ${formatDate(ends)}` : "at the end of the period"}. You can keep it until then.
      </ConfirmDialog>
    </Panel>
  );
}

// ---- the banner on every page of a workspace ------------------------------------------------------

/** Shown above a workspace's pages while its trial is ending or a payment is late. */
export function BillingBanner({ workspace }: { workspace: Workspace }) {
  const b = workspace.billing;
  if (!b) return null;
  const s = standing(b);
  if (!s.tone) return null;
  const owner = workspace.role === "owner";
  return (
    <div
      className={cx(
        "mb-8 max-w-[56rem] rounded-panel border px-5 py-4",
        s.tone === "error" ? "border-brick/40 bg-brick-soft" : "border-jute/60 bg-jute-soft",
      )}
    >
      <p className="font-semibold text-ink">{s.text}</p>
      <p className="mt-1 text-[0.95rem] text-ink/80">
        {owner ? (
          <Link className={textLink} to={`/w/${workspace.id}/billing`}>
            Go to billing
          </Link>
        ) : (
          "The workspace's owner can pay on its Billing page."
        )}
      </p>
    </div>
  );
}

// ---- pricing (public) -------------------------------------------------------------------------

export function PricingPage() {
  const pricing = usePricing();
  const [currency, setCurrency] = useState<Currency>("BDT");
  const [interval, setCycle] = useState<Interval>("month");
  const p = pricing.data;
  const plans = p?.plans ?? [];
  const intervals = (["month", "year"] as const).filter((i) => plans.some((x) => x.prices.some((y) => y.interval === i)));
  return (
    <div className="min-h-dvh">
      <header className="bg-bottle px-5 py-5 text-leaf sm:px-10">
        <div className="mx-auto flex max-w-[64rem] items-center justify-between gap-4">
          <Link to="/" className="rounded">
            <Wordmark />
          </Link>
          <nav className="flex gap-4 text-[0.95rem]">
            <Link to="/login" className="rounded px-1 font-semibold">
              Log in
            </Link>
          </nav>
        </div>
      </header>
      <main className="mx-auto max-w-[64rem] px-5 py-10 sm:px-10">
        <h1 className="text-[2.4rem] font-bold sm:text-[3rem]">Pricing</h1>
        <p className="mt-2 max-w-[60ch] text-moss">
          {p?.trial_days
            ? `Every new workspace starts with ${p.trial_days} days free on the ${p.trial_plan} plan. `
            : ""}
          You pay each period yourself, in taka through SSLCommerz or in US dollars through Stripe; nothing renews
          without you, and no card is stored.
        </p>
        {pricing.isPending && <Spinner label="Loading prices" />}
        {pricing.isError && <Notice tone="error">{errorMessage(pricing.error)}</Notice>}
        {p && (
          <>
            <div className="mt-8 flex flex-wrap gap-3">
              <Toggle label="Currency" value={currency} options={p.currencies.map((c) => [c, c])} onChange={(v) => setCurrency(v as Currency)} />
              {intervals.length > 1 && (
                <Toggle
                  label="Interval"
                  value={interval}
                  options={intervals.map((i) => [i, i === "month" ? "Monthly" : "Yearly"])}
                  onChange={(v) => setCycle(v as Interval)}
                />
              )}
            </div>
            {plans.length === 0 ? (
              <div className="mt-6">
                <Empty title="No plans are published yet">Contact the operator for a price.</Empty>
              </div>
            ) : (
              <ul className="mt-6 grid gap-5 sm:grid-cols-2 lg:grid-cols-3">
                {plans.map((plan) => (
                  <PlanCard key={plan.name} plan={plan} currency={currency} interval={interval} vat={p.vat_rate} trial={plan.name === p.trial_plan ? p.trial_days : null} />
                ))}
              </ul>
            )}
          </>
        )}
      </main>
    </div>
  );
}

function Toggle({
  label,
  value,
  options,
  onChange,
}: {
  label: string;
  value: string;
  options: [string, string][];
  onChange: (v: string) => void;
}) {
  return (
    <div className="flex rounded-field border border-line bg-leaf p-0.5" role="group" aria-label={label}>
      {options.map(([v, text]) => (
        <button
          key={v}
          type="button"
          aria-pressed={value === v}
          onClick={() => onChange(v)}
          className={cx("min-h-10 rounded-[4px] px-4 font-semibold", value === v ? "bg-bottle text-leaf" : "text-bottle")}
        >
          {text}
        </button>
      ))}
    </div>
  );
}

function PlanCard({
  plan,
  currency,
  interval,
  vat,
  trial,
}: {
  plan: PlanOffer;
  currency: Currency;
  interval: Interval;
  vat: number;
  trial: number | null;
}) {
  const price = priceOf(plan, currency, interval);
  const rows: [string, ReactNode][] = [
    ["Messages a month", limit(plan.messages_per_month)],
    ["Messages a day", limit(plan.messages_per_day)],
    ["Numbers", limit(plan.max_sessions)],
    ["API requests a minute", limit(plan.requests_per_minute)],
  ];
  return (
    <li className="flex flex-col rounded-panel border border-line bg-leaf p-6">
      <h2 className="text-[1.5rem] font-bold capitalize">{plan.name}</h2>
      <p className="mt-3 font-display text-[2rem] leading-none font-bold text-bottle tabular-nums">
        {price === null ? <span className="text-xl text-moss">Not offered</span> : formatMoney(price, currency)}
      </p>
      <p className="mt-1 text-sm text-moss">
        {price === null
          ? `in ${currency}, ${interval === "year" ? "yearly" : "monthly"}`
          : `${intervalWord(interval)}${vat ? `, plus ${vat}% VAT` : ""}`}
      </p>
      <dl className="mt-5 grid grid-cols-[1fr_auto] gap-x-4 gap-y-1.5 border-t border-line pt-4 text-[0.95rem]">
        {rows.map(([k, v]) => (
          <div key={k} className="contents">
            <dt className="text-moss">{k}</dt>
            <dd className="text-right font-semibold tabular-nums">{v}</dd>
          </div>
        ))}
      </dl>
      <div className="mt-auto pt-6">
        <Link
          to="/signup"
          className="inline-flex min-h-11 w-full items-center justify-center rounded-field bg-bottle px-4 font-semibold text-leaf hover:bg-bottle-2"
        >
          {trial ? `Start ${trial} days free` : "Sign up"}
        </Link>
      </div>
    </li>
  );
}
