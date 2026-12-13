// Billing for operators: revenue per month, payments (failed and waiting for review among
// them), bank transfers to mark paid and refunds to record. And a tenant's billing on its page.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { Link } from "react-router";
import { errorMessage } from "../../api/errors";
import type { Invoice, Payment } from "../../api/types";
import { STATUS_WORDS, formatMoney, providerName, standing } from "../../app/pages/billing";
import {
  Button,
  ConfirmDialog,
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
  formatDate,
  formatDateTime,
  td,
  th,
} from "../../ui";
import { consoleApi, parseAmount, type ConsolePayment, type RevenueMonth, type TenantPage } from "../api";

const link = "font-semibold text-bottle underline underline-offset-4";

const PAYMENT_STATUS: Record<Payment["status"], string> = {
  pending: "Pending",
  paid: "Paid",
  failed: "Failed",
  cancelled: "Cancelled",
  review: "Needs review",
};

const PAYMENT_STYLE: Record<Payment["status"], string> = {
  pending: "bg-paddy text-moss border border-line",
  paid: "bg-bottle/12 text-bottle",
  failed: "bg-brick-soft text-brick",
  cancelled: "bg-paddy text-moss border border-line",
  review: "bg-jute-soft text-ink",
};

export function PaymentStatus({ status }: { status: Payment["status"] }) {
  return (
    <span className={cx("inline-flex rounded-full px-2.5 py-0.5 text-[0.8rem] font-semibold whitespace-nowrap", PAYMENT_STYLE[status])}>
      {PAYMENT_STATUS[status]}
    </span>
  );
}

/** Revenue rows grouped by month, newest first, each with its currencies. */
export function revenueByMonth(rows: RevenueMonth[]): [string, RevenueMonth[]][] {
  const months = new Map<string, RevenueMonth[]>();
  for (const r of rows) months.set(r.month, [...(months.get(r.month) ?? []), r]);
  return [...months.entries()].sort((a, b) => b[0].localeCompare(a[0]));
}

function monthName(month: string) {
  const d = new Date(`${month.slice(0, 7)}-01T00:00:00Z`);
  return Number.isNaN(d.getTime())
    ? month
    : d.toLocaleDateString(undefined, { year: "numeric", month: "long", timeZone: "UTC" });
}

export function BillingOverviewPage() {
  return (
    <>
      <PageHeader title="Billing">
        What tenants paid, what failed and what waits for you: bank transfers to mark paid and
        payments to review. Refunds are made in the provider&apos;s own dashboard and recorded here.
      </PageHeader>
      <div className="flex flex-col gap-6">
        <RevenuePanel />
        <OpenInvoicesPanel />
        <PaymentsPanel />
      </div>
    </>
  );
}

function RevenuePanel() {
  const revenue = useQuery({ queryKey: ["console", "billing", "revenue"], queryFn: () => consoleApi.revenue(12) });
  const months = revenueByMonth(revenue.data?.months ?? []);
  return (
    <Panel title="Revenue" description="Paid payments by the month they were paid in (UTC), less refunds recorded.">
      {revenue.isPending && <Spinner label="Loading revenue" />}
      {revenue.isError && <Notice tone="error">{errorMessage(revenue.error)}</Notice>}
      {revenue.data && months.length === 0 && <Empty title="Nothing paid yet" />}
      {months.length > 0 && (
        <Table caption="Revenue per month">
          <thead>
            <tr>
              <th className={th}>Month</th>
              <th className={cx(th, "text-right")}>Payments</th>
              <th className={cx(th, "text-right")}>Paid</th>
              <th className={cx(th, "text-right")}>Refunded</th>
              <th className={cx(th, "text-right")}>Net</th>
            </tr>
          </thead>
          <tbody>
            {months.flatMap(([month, rows]) =>
              rows.map((r, i) => (
                <tr key={`${month}-${r.currency}`}>
                  <td className={cx(td, i > 0 && "text-transparent")}>{monthName(month)}</td>
                  <td className={cx(td, "text-right tabular-nums")}>{r.payments}</td>
                  <td className={cx(td, "text-right tabular-nums whitespace-nowrap")}>{formatMoney(r.gross, r.currency)}</td>
                  <td className={cx(td, "text-right tabular-nums whitespace-nowrap text-moss")}>
                    {r.refunds ? formatMoney(r.refunds, r.currency) : "—"}
                  </td>
                  <td className={cx(td, "text-right font-semibold tabular-nums whitespace-nowrap")}>{formatMoney(r.net, r.currency)}</td>
                </tr>
              )),
            )}
          </tbody>
        </Table>
      )}
    </Panel>
  );
}

function OpenInvoicesPanel() {
  const invoices = useQuery({
    queryKey: ["console", "billing", "invoices", "open"],
    queryFn: () => consoleApi.invoices({ status: "open" }),
  });
  const [marking, setMarking] = useState<Invoice | null>(null);
  return (
    <Panel
      title="Open invoices"
      description="Invoices issued and not yet paid. When a bank transfer arrives, find its reference (the invoice number) and mark it paid."
    >
      {invoices.isPending && <Spinner label="Loading invoices" />}
      {invoices.isError && <Notice tone="error">{errorMessage(invoices.error)}</Notice>}
      {invoices.data && invoices.data.length === 0 && <Empty title="No open invoices" />}
      {invoices.data && invoices.data.length > 0 && (
        <InvoiceTable invoices={invoices.data} onMark={setMarking} showTenant />
      )}
      <BankPaymentDialog invoice={marking} onClose={() => setMarking(null)} />
    </Panel>
  );
}

function InvoiceTable({
  invoices,
  onMark,
  showTenant,
}: {
  invoices: (Invoice & { tenant?: { id: string; name?: string | null } })[];
  onMark?: (i: Invoice) => void;
  showTenant?: boolean;
}) {
  return (
    <Table caption="Invoices">
      <thead>
        <tr>
          <th className={th}>Number</th>
          {showTenant && <th className={th}>Tenant</th>}
          <th className={th}>Period</th>
          <th className={cx(th, "text-right")}>Total</th>
          <th className={th}>Status</th>
          <th className={th}>
            <span className="sr-only">Actions</span>
          </th>
        </tr>
      </thead>
      <tbody>
        {invoices.map((i) => (
          <tr key={i.id}>
            <td className={cx(td, "font-semibold whitespace-nowrap")}>{i.number}</td>
            {showTenant && (
              <td className={td}>
                {i.tenant ? (
                  <Link className={link} to={`/tenants/${i.tenant.id}`}>
                    {i.tenant.name ?? i.buyer.name ?? "Tenant"}
                  </Link>
                ) : (
                  i.buyer.name
                )}
              </td>
            )}
            <td className={td}>
              {formatDate(i.period_start)} to {formatDate(i.period_end)}
              <span className="block text-sm text-moss">
                {i.plan}
                {i.kind === "upgrade" ? ", upgrade" : ""}
              </span>
            </td>
            <td className={cx(td, "text-right tabular-nums whitespace-nowrap")}>{formatMoney(i.total, i.currency)}</td>
            <td className={td}>{i.status === "paid" ? `Paid ${formatDate(i.paid_at ?? i.issued_at)}` : i.status === "open" ? "Open" : "Void"}</td>
            <td className={cx(td, "whitespace-nowrap text-right")}>
              <a className={link} href={consoleApi.invoicePrintUrl(i.id)} target="_blank" rel="noopener">
                Print<span className="sr-only"> {i.number} (opens in a new tab)</span>
              </a>
              {onMark && i.status === "open" && (
                <Button size="sm" variant="secondary" className="ml-3" onClick={() => onMark(i)}>
                  Mark paid<span className="sr-only"> {i.number}</span>
                </Button>
              )}
            </td>
          </tr>
        ))}
      </tbody>
    </Table>
  );
}

function BankPaymentDialog({ invoice, onClose }: { invoice: Invoice | null; onClose: () => void }) {
  const qc = useQueryClient();
  const [reference, setReference] = useState("");
  const mark = useMutation({
    mutationFn: () => consoleApi.bankPayment(invoice!.id, reference),
    onSuccess: async () => {
      setReference("");
      onClose();
      await qc.invalidateQueries({ queryKey: ["console"] });
    },
  });
  const close = () => {
    mark.reset();
    onClose();
  };
  return (
    <ConfirmDialog
      open={invoice !== null}
      title={`Mark ${invoice?.number ?? "the invoice"} paid?`}
      confirmLabel="Mark paid"
      busy={mark.isPending}
      error={mark.error ? errorMessage(mark.error) : null}
      onConfirm={() => mark.mutate()}
      onClose={close}
    >
      <p>
        Only when {invoice ? formatMoney(invoice.total, invoice.currency) : "the total"} has arrived in the account. The
        workspace is paid for at once and gets its receipt.
      </p>
      <div className="mt-4">
        <Field label="The bank's reference">
          {(p) => <Input {...p} maxLength={200} value={reference} onChange={(e) => setReference(e.target.value)} />}
        </Field>
      </div>
    </ConfirmDialog>
  );
}

function PaymentsPanel() {
  const [status, setStatus] = useState("");
  const [before, setBefore] = useState<string[]>([]);
  const cursor = before[before.length - 1];
  const payments = useQuery({
    queryKey: ["console", "billing", "payments", status, cursor ?? ""],
    queryFn: () => consoleApi.payments({ status: status || undefined, before: cursor }),
  });
  return (
    <Panel
      title="Payments"
      description="One per checkout started. Failed ones the provider declined; those needing review arrived with the wrong amount, currency or a risk flag and count only once accepted."
      actions={
        <div className="w-52">
          <Field label="Status">
            {(p) => (
              <Select
                {...p}
                value={status}
                onChange={(e) => {
                  setStatus(e.target.value);
                  setBefore([]);
                }}
              >
                <option value="">Any</option>
                <option value="review">Needs review</option>
                <option value="failed">Failed</option>
                <option value="paid">Paid</option>
                <option value="pending">Pending</option>
                <option value="cancelled">Cancelled</option>
              </Select>
            )}
          </Field>
        </div>
      }
    >
      {payments.isPending && <Spinner label="Loading payments" />}
      {payments.isError && <Notice tone="error">{errorMessage(payments.error)}</Notice>}
      {payments.data && payments.data.payments.length === 0 && <Empty title="No payments" />}
      {payments.data && payments.data.payments.length > 0 && <PaymentTable payments={payments.data.payments} />}
      <div className="mt-4 flex gap-3">
        {before.length > 0 && (
          <Button size="sm" variant="secondary" onClick={() => setBefore(before.slice(0, -1))}>
            Newer
          </Button>
        )}
        {payments.data?.next_before && (
          <Button size="sm" variant="secondary" onClick={() => setBefore([...before, payments.data.next_before!])}>
            Older
          </Button>
        )}
      </div>
    </Panel>
  );
}

function PaymentTable({ payments }: { payments: (Payment & Partial<Pick<ConsolePayment, "tenant" | "invoice_number">>)[] }) {
  const [refunding, setRefunding] = useState<Payment | null>(null);
  const [accepting, setAccepting] = useState<Payment | null>(null);
  return (
    <>
      <Table caption="Payments">
        <thead>
          <tr>
            <th className={th}>Started</th>
            {payments.some((p) => p.tenant) && <th className={th}>Tenant</th>}
            <th className={th}>Provider</th>
            <th className={cx(th, "text-right")}>Amount</th>
            <th className={th}>Status</th>
            <th className={th}>
              <span className="sr-only">Actions</span>
            </th>
          </tr>
        </thead>
        <tbody>
          {payments.map((p) => (
            <tr key={p.id}>
              <td className={cx(td, "whitespace-nowrap")}>
                {formatDateTime(p.created_at)}
                {p.invoice_number && <span className="block text-sm text-moss">{p.invoice_number}</span>}
              </td>
              {p.tenant && (
                <td className={td}>
                  <Link className={link} to={`/tenants/${p.tenant.id}`}>
                    {p.tenant.name}
                  </Link>
                </td>
              )}
              <td className={td}>{providerName(p.provider)}</td>
              <td className={cx(td, "text-right tabular-nums whitespace-nowrap")}>
                {formatMoney(p.amount, p.currency)}
                {p.refunded > 0 && <span className="block text-sm text-moss">{formatMoney(p.refunded, p.currency)} refunded</span>}
              </td>
              <td className={td}>
                <PaymentStatus status={p.status} />
                {p.detail && <span className="mt-1 block max-w-[32ch] text-sm text-moss">{p.detail}</span>}
              </td>
              <td className={cx(td, "whitespace-nowrap text-right")}>
                {p.status === "review" && (
                  <Button size="sm" onClick={() => setAccepting(p)}>
                    Accept
                  </Button>
                )}
                {p.status === "paid" && p.refunded < p.amount && (
                  <Button size="sm" variant="secondary" onClick={() => setRefunding(p)}>
                    Record refund
                  </Button>
                )}
              </td>
            </tr>
          ))}
        </tbody>
      </Table>
      <AcceptDialog payment={accepting} onClose={() => setAccepting(null)} />
      <RefundDialog payment={refunding} onClose={() => setRefunding(null)} />
    </>
  );
}

function AcceptDialog({ payment, onClose }: { payment: Payment | null; onClose: () => void }) {
  const qc = useQueryClient();
  const accept = useMutation({
    mutationFn: () => consoleApi.acceptPayment(payment!.id),
    onSuccess: async () => {
      onClose();
      await qc.invalidateQueries({ queryKey: ["console"] });
    },
  });
  return (
    <ConfirmDialog
      open={payment !== null}
      title="Accept this payment?"
      confirmLabel="Accept payment"
      busy={accept.isPending}
      error={accept.error ? errorMessage(accept.error) : null}
      onConfirm={() => accept.mutate()}
      onClose={() => {
        accept.reset();
        onClose();
      }}
    >
      {payment?.detail ? `${payment.detail}. ` : ""}Accepted, it pays its invoice as if it had matched: the workspace is
      paid for and gets its receipt. If the money is wrong, refund it in the provider&apos;s dashboard instead.
    </ConfirmDialog>
  );
}

function RefundDialog({ payment, onClose }: { payment: Payment | null; onClose: () => void }) {
  const qc = useQueryClient();
  const [amount, setAmount] = useState("");
  const [reason, setReason] = useState("");
  const [problem, setProblem] = useState<string | null>(null);
  const refund = useMutation({
    mutationFn: (minor: number) => consoleApi.refund(payment!.id, minor, reason),
    onSuccess: async () => {
      setAmount("");
      setReason("");
      onClose();
      await qc.invalidateQueries({ queryKey: ["console"] });
    },
  });
  const left = payment ? payment.amount - payment.refunded : 0;
  const submit = (e?: FormEvent) => {
    e?.preventDefault();
    const minor = parseAmount(amount);
    if (minor == null || minor <= 0 || minor > left) {
      setProblem(`Enter an amount above zero and at most ${payment ? formatMoney(left, payment.currency) : ""}.`);
      return;
    }
    setProblem(null);
    refund.mutate(minor);
  };
  return (
    <ConfirmDialog
      open={payment !== null}
      title="Record a refund"
      confirmLabel="Record refund"
      busy={refund.isPending}
      error={problem ?? (refund.error ? errorMessage(refund.error) : null)}
      onConfirm={() => submit()}
      onClose={() => {
        refund.reset();
        setProblem(null);
        onClose();
      }}
    >
      <p>Make the refund in {payment ? providerName(payment.provider) : "the provider"}&apos;s dashboard first; this records it for revenue and the audit log.</p>
      <form className="mt-4 flex flex-col gap-4" onSubmit={submit}>
        <Field label={`Amount in ${payment?.currency ?? ""}`} hint={payment ? `Up to ${formatMoney(left, payment.currency)}.` : undefined}>
          {(p) => <Input {...p} inputMode="decimal" value={amount} onChange={(e) => setAmount(e.target.value)} />}
        </Field>
        <Field label="Reason" hint="Optional.">
          {(p) => <Input {...p} maxLength={500} value={reason} onChange={(e) => setReason(e.target.value)} />}
        </Field>
      </form>
    </ConfirmDialog>
  );
}

// ---- a tenant's billing ------------------------------------------------------------------------

export function TenantBilling({ tenantId, page }: { tenantId: string; page: TenantPage }) {
  const b = page.billing;
  const [marking, setMarking] = useState<Invoice | null>(null);
  if (!b) {
    return (
      <Panel title="Billing">
        <p className="text-moss">Not billed: the operator sets its plan (made with the CLI, or before billing was on).</p>
      </Panel>
    );
  }
  const s = b.subscription;
  return (
    <Panel title="Billing" description={standing(s).text}>
      <dl className="grid grid-cols-[10rem_1fr] gap-y-2">
        <dt className="text-moss">Status</dt>
        <dd className="font-semibold">{STATUS_WORDS[s.status]}</dd>
        <dt className="text-moss">Pays</dt>
        <dd>
          {s.currency}, {s.interval === "year" ? "yearly" : "monthly"}
          {s.next_plan && `; moves to ${s.next_plan} next period`}
          {s.cancel_at_period_end && "; cancelled at the period's end"}
        </dd>
        {s.current_period_end && (
          <>
            <dt className="text-moss">Paid until</dt>
            <dd>{formatDate(s.current_period_end)}</dd>
          </>
        )}
        {s.suspends_at && (s.status === "past_due" || s.status === "trialing") && (
          <>
            <dt className="text-moss">Suspended on</dt>
            <dd>{formatDate(s.suspends_at)} unless paid</dd>
          </>
        )}
        <dt className="text-moss">Billed to</dt>
        <dd>
          {b.details.name ?? "—"}
          {b.details.tax_id && <span className="text-moss"> (BIN {b.details.tax_id})</span>}
        </dd>
      </dl>
      {page.trial && <ExtendTrial tenantId={tenantId} trial={page.trial} />}
      {b.invoices.length > 0 && (
        <div className="mt-6">
          <h3 className="mb-2 text-lg font-semibold">Invoices</h3>
          <InvoiceTable invoices={b.invoices.filter((i) => i.status !== "void")} onMark={setMarking} />
        </div>
      )}
      {b.payments.length > 0 && (
        <div className="mt-6">
          <h3 className="mb-2 text-lg font-semibold">Payments</h3>
          <PaymentTable payments={b.payments} />
        </div>
      )}
      <BankPaymentDialog invoice={marking} onClose={() => setMarking(null)} />
    </Panel>
  );
}

function ExtendTrial({ tenantId, trial }: { tenantId: string; trial: { ends_at: string; extendable: boolean } }) {
  const qc = useQueryClient();
  const [days, setDays] = useState("7");
  const extend = useMutation({
    mutationFn: () => consoleApi.extendTrial(tenantId, Number(days)),
    onSuccess: () => qc.invalidateQueries({ queryKey: ["console"] }),
  });
  return (
    <form
      className="mt-6 flex flex-wrap items-end gap-3 border-t border-line pt-5"
      onSubmit={(e) => {
        e.preventDefault();
        extend.mutate();
      }}
    >
      <p className="w-full">
        Trial end: {formatDate(trial.ends_at)}. Days are added to that date, or to today once it has passed; a
        suspension for non-payment is lifted.
      </p>
      {trial.extendable && (
        <>
          <div className="w-32">
            <Field label="Days">
              {(p) => <Input {...p} inputMode="numeric" value={days} onChange={(e) => setDays(e.target.value)} />}
            </Field>
          </div>
          <Button type="submit" variant="secondary" busy={extend.isPending} disabled={!/^\d+$/.test(days)}>
            Extend the trial
          </Button>
        </>
      )}
      {extend.error && <Notice tone="error" className="w-full">{errorMessage(extend.error)}</Notice>}
      {extend.isSuccess && <Notice tone="success" className="w-full">Trial extended.</Notice>}
    </form>
  );
}
