// Tenants: the list, and a tenant's page with what the operator does to it (plan, suspend,
// reinstate, delete) and the way into its App, read-only.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useMemo, useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import { STATUS_WORDS } from "../../app/pages/billing";
import { isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import {
  Button,
  ConfirmDialog,
  Empty,
  Field,
  Input,
  Notice,
  PageHeader,
  Panel,
  RoleBadge,
  Select,
  Spinner,
  StatusPill,
  Table,
  cx,
  formatCount,
  formatDate,
  formatDateTime,
  relativeTime,
  td,
  th,
} from "../../ui";
import { consoleApi, type Tenant, type TenantStatus } from "../api";
import { TenantBilling } from "./billing";
import { AuditTable } from "./audit";

export const link = "font-semibold text-bottle underline underline-offset-4 hover:text-bottle-2";

/** A reason as typed, ended as a sentence. */
export function sentence(text: string) {
  const t = text.trim();
  return /[.!?]$/.test(t) ? t : `${t}.`;
}

export function TenantStatusBadge({ status }: { status: TenantStatus }) {
  return (
    <span
      className={cx(
        "inline-flex items-center rounded-full px-2.5 py-0.5 text-[0.8rem] font-semibold",
        status === "active"
          ? "bg-bottle/12 text-bottle"
          : status === "deleted"
            ? "bg-paddy text-moss border border-line"
            : "bg-brick-soft text-brick",
      )}
    >
      {status}
    </span>
  );
}

export function useTenants() {
  return useQuery({ queryKey: ["console", "tenants"], queryFn: consoleApi.tenants });
}

export function TenantsPage() {
  const tenants = useTenants();
  const [search, setSearch] = useState("");
  const [status, setStatus] = useState<"" | TenantStatus>("");
  const rows = useMemo(() => {
    const q = search.trim().toLowerCase();
    return (tenants.data ?? []).filter(
      (t) =>
        (!status || t.status === status) &&
        (!q || t.name.includes(q) || t.display_name.toLowerCase().includes(q) || t.plan.includes(q)),
    );
  }, [tenants.data, search, status]);
  return (
    <>
      <PageHeader title="Tenants">Every workspace: its plan, standing and use this month.</PageHeader>
      <div className="mb-4 flex flex-wrap items-end gap-3">
        <div className="w-full sm:w-72">
          <Field label="Find">
            {(p) => <Input {...p} type="search" placeholder="Name or plan" value={search} onChange={(e) => setSearch(e.target.value)} />}
          </Field>
        </div>
        <div className="w-48">
          <Field label="Status">
            {(p) => (
              <Select {...p} value={status} onChange={(e) => setStatus(e.target.value as "" | TenantStatus)}>
                <option value="">Any</option>
                <option value="active">Active</option>
                <option value="suspended">Suspended</option>
                <option value="deleting">Being deleted</option>
                <option value="deleted">Deleted (invoices kept)</option>
              </Select>
            )}
          </Field>
        </div>
      </div>
      {tenants.isPending && <Spinner label="Loading tenants" />}
      {tenants.isError && <Notice tone="error">{errorMessage(tenants.error)}</Notice>}
      {tenants.data && rows.length === 0 && <Empty title="No tenant matches" />}
      {rows.length > 0 && (
        <Table caption="Tenants">
          <thead>
            <tr>
              <th className={th}>Tenant</th>
              <th className={th}>Plan</th>
              <th className={th}>Status</th>
              <th className={th}>Billing</th>
              <th className={cx(th, "text-right")}>Today</th>
              <th className={cx(th, "text-right")}>This month</th>
              <th className={cx(th, "text-right")}>Numbers</th>
              <th className={cx(th, "text-right")}>Members</th>
              <th className={th}>Last message</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((t) => (
              <tr key={t.id}>
                <td className={td}>
                  <Link className={link} to={`/tenants/${t.id}`}>
                    {t.display_name}
                  </Link>
                  <span className="block font-mono text-sm text-moss">{t.name}</span>
                </td>
                <td className={td}>{t.plan}</td>
                <td className={td}>
                  <TenantStatusBadge status={t.status} />
                </td>
                <td className={cx(td, !t.billing_status && "text-moss")}>
                  {t.billing_status ? STATUS_WORDS[t.billing_status] : "—"}
                </td>
                <td className={cx(td, "text-right tabular-nums")}>{formatCount(t.messages_today)}</td>
                <td className={cx(td, "text-right tabular-nums")}>{formatCount(t.messages_month)}</td>
                <td className={cx(td, "text-right tabular-nums")}>{t.numbers}</td>
                <td className={cx(td, "text-right tabular-nums")}>{t.members}</td>
                <td className={cx(td, "whitespace-nowrap text-moss")}>{relativeTime(t.last_message_at)}</td>
              </tr>
            ))}
          </tbody>
        </Table>
      )}
    </>
  );
}

type Pending = "suspend" | "reinstate" | "delete" | "keep" | null;

export function TenantPage() {
  const { tenantId = "" } = useParams();
  const page = useQuery({ queryKey: ["console", "tenant", tenantId], queryFn: () => consoleApi.tenant(tenantId) });
  const plans = useQuery({ queryKey: ["console", "plans"], queryFn: consoleApi.plans });
  const qc = useQueryClient();
  const navigate = useNavigate();
  const [pending, setPending] = useState<Pending>(null);
  const [reason, setReason] = useState("");
  const [confirm, setConfirm] = useState("");
  const [done, setDone] = useState<string | null>(null);
  const refresh = () => qc.invalidateQueries({ queryKey: ["console"] });
  const setPlan = useMutation({
    mutationFn: (plan: string) => consoleApi.setTenantPlan(tenantId, plan),
    onSuccess: (r) => {
      setDone(`${r.tenant.display_name} is on plan ${r.tenant.plan}.`);
      void refresh();
    },
  });
  const act = useMutation({
    mutationFn: async (kind: Exclude<Pending, null>) => {
      if (kind === "suspend") return consoleApi.suspend(tenantId, reason);
      if (kind === "reinstate") return consoleApi.reinstate(tenantId);
      if (kind === "keep") return consoleApi.cancelDeletion(tenantId);
      return consoleApi.deleteTenant(tenantId, confirm.trim());
    },
    onSuccess: (r, kind) => {
      setPending(null);
      if (kind === "delete") {
        void qc.invalidateQueries({ queryKey: ["console", "tenants"] });
        navigate("/tenants", { replace: true });
        return;
      }
      setDone(
        kind === "suspend"
          ? "Suspended: its new messages are refused."
          : kind === "keep"
            ? "The deletion is cancelled: it has its standing back, but not its numbers."
            : "Reinstated: it can send again.",
      );
      setReason("");
      void refresh();
      void r;
    },
  });
  if (page.isPending) return <Spinner label="Loading the tenant" />;
  if (page.isError) {
    return isApiError(page.error, "not_found") ? (
      <>
        <PageHeader title="Tenant not found" />
        <p>
          It does not exist, or it was deleted.{" "}
          <Link className={link} to="/tenants">
            See every tenant
          </Link>
        </p>
      </>
    ) : (
      <Notice tone="error">{errorMessage(page.error)}</Notice>
    );
  }
  const { tenant, usage, members, numbers, keys, messages, webhook, audit } = page.data;
  const suspended = tenant.status === "suspended";
  const deleting = tenant.status === "deleting";
  const deletion = page.data.deletion ?? null;
  const close = () => {
    setPending(null);
    act.reset();
  };
  return (
    <>
      <header className="mb-6 flex flex-wrap items-start justify-between gap-4">
        <div>
          <p className="text-moss">
            <Link className={link} to="/tenants">
              Tenants
            </Link>
          </p>
          <h1 className="mt-1 flex flex-wrap items-center gap-3 text-[1.6rem] font-bold sm:text-[2rem]">
            {tenant.display_name} <TenantStatusBadge status={tenant.status} />
          </h1>
          <p className="font-mono text-moss">{tenant.name}</p>
        </div>
        <Link
          to={`/w/${tenant.id}`}
          className="inline-flex min-h-11 items-center rounded-field border border-bottle/40 px-4 font-semibold text-bottle hover:bg-bottle/5"
        >
          View as tenant
        </Link>
      </header>
      {done && <Notice tone="success" className="mb-4">{done}</Notice>}
      {suspended && (
        <Notice tone="error" className="mb-4" title={`Suspended ${relativeTime(tenant.status_changed_at)}`}>
          {sentence(tenant.status_reason ?? "No reason was given.")} New messages are refused with 402; everything else works.
        </Notice>
      )}
      {deleting && deletion && (
        <Notice
          tone="error"
          className="mb-4"
          title={deletion.purging ? "Its data is being deleted now" : `Being deleted: its data goes ${relativeTime(deletion.purge_at)}`}
        >
          Asked {relativeTime(deletion.requested_at)} by {deletion.requested_by.name ?? deletion.requested_by.type}. It sends
          nothing; on {formatDateTime(deletion.purge_at)} its data is deleted, except invoices and payments.
        </Notice>
      )}
      {tenant.status === "deleted" && (
        <Notice tone="info" className="mb-4" title="Deleted">
          Only its invoices and payments are kept, as the law requires.
        </Notice>
      )}
      <div className="flex flex-col gap-6">
        <div className="grid gap-6 lg:grid-cols-2">
          <Panel title="Standing">
            <dl className="grid grid-cols-[9rem_1fr] gap-y-2">
              <dt className="text-moss">Created</dt>
              <dd>{formatDate(tenant.created_at)}</dd>
              <dt className="text-moss">Today</dt>
              <dd className="tabular-nums">
                {formatCount(usage.messages.day.used)}
                {usage.messages.day.limit !== null && <span className="text-moss"> of {formatCount(usage.messages.day.limit)}</span>}
              </dd>
              <dt className="text-moss">This month</dt>
              <dd className="tabular-nums">
                {formatCount(usage.messages.month.used)}
                {usage.messages.month.limit !== null && <span className="text-moss"> of {formatCount(usage.messages.month.limit)}</span>}
              </dd>
              <dt className="text-moss">Last message</dt>
              <dd>{relativeTime(tenant.last_message_at)}</dd>
              <dt className="text-moss">Billing</dt>
              <dd>{page.data.billing ? STATUS_WORDS[page.data.billing.subscription.status] : <span className="text-moss">Not billed</span>}</dd>
            </dl>
          </Panel>
          <Panel title="Plan" description="Its limits apply at once.">
            <PlanPicker
              current={tenant.plan}
              plans={plans.data?.map((p) => p.name) ?? [tenant.plan]}
              busy={setPlan.isPending}
              onChange={(plan) => {
                setDone(null);
                setPlan.mutate(plan);
              }}
            />
            {setPlan.error && <Notice tone="error" className="mt-3">{errorMessage(setPlan.error)}</Notice>}
          </Panel>
        </div>

        <TenantBilling tenantId={tenantId} page={page.data} />

        <Panel title={`Members (${members.length})`}>
          {members.length === 0 ? (
            <p className="text-moss">Nobody: this tenant is managed with the CLI and API keys only.</p>
          ) : (
            <ul className="divide-y divide-line">
              {members.map((m) => (
                <li key={m.user_id} className="flex flex-wrap items-center justify-between gap-2 py-2">
                  <span className="min-w-0">
                    <span className="block truncate font-semibold">{m.name || m.email}</span>
                    {m.name && <span className="block truncate text-sm text-moss">{m.email}</span>}
                  </span>
                  <RoleBadge role={m.role} />
                </li>
              ))}
            </ul>
          )}
        </Panel>

        <div className="grid gap-6 lg:grid-cols-2">
          <Panel title={`Numbers (${numbers.length})`}>
            {numbers.length === 0 ? (
              <p className="text-moss">No numbers.</p>
            ) : (
              <ul className="divide-y divide-line">
                {numbers.map((n) => (
                  <li key={n.id} className="flex flex-wrap items-center justify-between gap-2 py-2">
                    <span>
                      <span className="font-semibold">{n.phone ?? n.name ?? n.id}</span>
                      <span className="block text-sm text-moss">pool {n.pool}</span>
                    </span>
                    <span className={cx("text-sm font-semibold", n.eligible ? "text-bottle" : "text-brick")}>
                      {n.eligible ? "can send" : n.status}
                    </span>
                  </li>
                ))}
              </ul>
            )}
          </Panel>
          <Panel title={`API keys (${keys.length})`} description="Prefixes only: the keys themselves are never stored.">
            {keys.length === 0 ? (
              <p className="text-moss">No keys.</p>
            ) : (
              <ul className="divide-y divide-line">
                {keys.map((k) => (
                  <li key={k.id} className="flex flex-wrap items-center justify-between gap-2 py-2">
                    <span>
                      <span className="font-semibold">{k.name}</span>
                      <code className="ml-2 font-mono text-sm text-moss">{k.prefix}…</code>
                    </span>
                    <span className="text-sm text-moss">last used {relativeTime(k.last_used_at)}</span>
                  </li>
                ))}
              </ul>
            )}
          </Panel>
        </div>

        <Panel
          title="Latest messages"
          description="Texts are hidden; open a message to read its text, which is recorded in the tenant's audit log."
          actions={
            <Link className={link} to={`/messages?tenant=${tenant.id}`}>
              All of its messages
            </Link>
          }
        >
          {messages.length === 0 ? (
            <p className="text-moss">No messages yet.</p>
          ) : (
            <Table caption="Latest messages" phoneRows={6}>
              <thead>
                <tr>
                  <th className={th}>Accepted</th>
                  <th className={th}>To</th>
                  <th className={th}>Status</th>
                  <th className={cx(th, "text-right")}>Length</th>
                </tr>
              </thead>
              <tbody>
                {messages.map((m) => (
                  <tr key={m.id}>
                    <td className={cx(td, "whitespace-nowrap")}>
                      <Link className={link} to={`/messages/${m.id}`}>
                        {formatDateTime(m.created_at)}
                      </Link>
                    </td>
                    <td className={cx(td, "font-mono")}>{m.to}</td>
                    <td className={td}>
                      <StatusPill status={m.status} />
                    </td>
                    <td className={cx(td, "text-right tabular-nums")}>{m.text_length}</td>
                  </tr>
                ))}
              </tbody>
            </Table>
          )}
        </Panel>

        <Panel title="Webhook">
          {webhook ? (
            <dl className="grid grid-cols-[9rem_1fr] gap-y-2">
              <dt className="text-moss">Endpoint</dt>
              <dd className="break-all font-mono text-sm">{webhook.url}</dd>
              <dt className="text-moss">State</dt>
              <dd className={cx("font-semibold", webhook.state === "healthy" ? "text-bottle" : "text-brick")}>{webhook.state}</dd>
              {webhook.last_error && (
                <>
                  <dt className="text-moss">Last error</dt>
                  <dd>{webhook.last_error}</dd>
                </>
              )}
            </dl>
          ) : (
            <p className="text-moss">No endpoint.</p>
          )}
        </Panel>

        <Panel
          title="Audit log"
          description="The latest records of this tenant, the operators' included."
          actions={
            <Link className={link} to={`/audit?tenant=${tenant.id}`}>
              The whole log
            </Link>
          }
        >
          <AuditTable records={audit} phoneRows={6} />
        </Panel>

        {deleting ? (
          <Panel
            title="Cancel or delete now"
            tone="danger"
            description="Cancelled, it gets back the standing it had before; its numbers do not come back. Deleted now, it goes at once instead of at the end of the grace period."
          >
            <div className="flex flex-wrap gap-2">
              {!deletion?.purging && <Button onClick={() => setPending("keep")}>Cancel the deletion</Button>}
              <Button variant="danger" onClick={() => setPending("delete")}>
                Delete now
              </Button>
            </div>
          </Panel>
        ) : tenant.status === "deleted" ? null : (
        <Panel
          title={suspended ? "Reinstate or delete" : "Suspend"}
          tone="danger"
          description={
            suspended
              ? "Reinstated, it can send again at once. Deleted, it is gone with its keys, messages, events, members and audit records; the numbers it created are deleted on their nodes. Invoices and payments are kept."
              : "A suspended tenant's new messages are refused with 402 payment_required. Reading, keys and webhooks keep working, and queued messages are still sent."
          }
        >
          <div className="flex flex-wrap gap-2">
            {suspended ? (
              <>
                <Button onClick={() => setPending("reinstate")}>Reinstate</Button>
                <Button variant="danger" onClick={() => setPending("delete")}>
                  Delete tenant
                </Button>
              </>
            ) : (
              <Button variant="danger" onClick={() => setPending("suspend")}>
                Suspend
              </Button>
            )}
          </div>
        </Panel>
        )}
      </div>

      <ConfirmDialog
        open={pending === "suspend"}
        title={`Suspend ${tenant.display_name}?`}
        confirmLabel="Suspend"
        busy={act.isPending}
        error={act.error ? errorMessage(act.error) : null}
        onConfirm={() => act.mutate("suspend")}
        onClose={close}
      >
        <p className="mb-3">Its new messages are refused until it is reinstated. Its members see why only if you tell them.</p>
        <Field label="Reason" hint="Optional, for the audit log. At most 500 characters.">
          {(p) => <Input {...p} maxLength={500} value={reason} onChange={(e) => setReason(e.target.value)} />}
        </Field>
      </ConfirmDialog>
      <ConfirmDialog
        open={pending === "keep"}
        title={`Keep ${tenant.display_name}?`}
        confirmLabel="Cancel the deletion"
        tone="primary"
        busy={act.isPending}
        error={act.error ? errorMessage(act.error) : null}
        onConfirm={() => act.mutate("keep")}
        onClose={close}
      >
        It gets back the standing it had ({deletion?.status_before ?? "active"}). The owner is told by e-mail.
      </ConfirmDialog>
      <ConfirmDialog
        open={pending === "reinstate"}
        title={`Reinstate ${tenant.display_name}?`}
        confirmLabel="Reinstate"
        tone="primary"
        busy={act.isPending}
        error={act.error ? errorMessage(act.error) : null}
        onConfirm={() => act.mutate("reinstate")}
        onClose={close}
      >
        It can send messages again at once.
      </ConfirmDialog>
      <ConfirmDialog
        open={pending === "delete"}
        title={`Delete ${tenant.display_name} for good?`}
        confirmLabel="Delete tenant"
        busy={act.isPending}
        error={act.error ? errorMessage(act.error) : null}
        onConfirm={() => act.mutate("delete")}
        onClose={close}
      >
        <p className="mb-3">
          This cannot be undone. Type <code className="font-mono font-semibold">{tenant.name}</code> to confirm.
        </p>
        <Field label="Short name">
          {(p) => <Input {...p} autoComplete="off" value={confirm} onChange={(e) => setConfirm(e.target.value)} />}
        </Field>
      </ConfirmDialog>
    </>
  );
}

function PlanPicker({
  current,
  plans,
  busy,
  onChange,
}: {
  current: string;
  plans: string[];
  busy: boolean;
  onChange: (plan: string) => void;
}) {
  const [choice, setChoice] = useState(current);
  return (
    <form
      className="flex flex-wrap items-end gap-3"
      onSubmit={(e) => {
        e.preventDefault();
        onChange(choice);
      }}
    >
      <div className="w-56">
        <Field label="Plan">
          {(p) => (
            <Select {...p} value={choice} onChange={(e) => setChoice(e.target.value)}>
              {plans.map((name) => (
                <option key={name} value={name}>
                  {name}
                </option>
              ))}
            </Select>
          )}
        </Field>
      </div>
      <Button type="submit" variant="secondary" busy={busy} disabled={choice === current}>
        Change plan
      </Button>
    </form>
  );
}

export type { Tenant };
