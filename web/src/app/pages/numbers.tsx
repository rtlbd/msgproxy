// The workspace's WhatsApp numbers: their health in words, and for admins adding, linking,
// restarting and deleting the ones the workspace created. Pools are the operator's.

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { useState, type FormEvent } from "react";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { LIVE_MS, keys, useNumbers } from "../../api/queries";
import type { NumberView, Workspace } from "../../api/types";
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
  cx,
  relativeTime,
} from "../../ui";
import { Scoped } from "./scope";

export function NumbersPage() {
  return <Scoped title="Numbers" page={NumbersView} />;
}

export function numberTitle(n: Pick<NumberView, "phone" | "name">) {
  return n.phone ? `+${n.phone}` : n.name || "Not linked yet";
}

function NumbersView({ workspace }: { workspace: Workspace }) {
  const numbers = useNumbers(workspace.id);
  const [linking, setLinking] = useState<string | null>(null);
  return (
    <>
      <PageHeader title="Numbers">
        The WhatsApp numbers your messages go out through, and why any of them cannot send right now.
      </PageHeader>
      {numbers.isPending && <Spinner label="Loading numbers" />}
      {numbers.isError && <Notice tone="error">{errorMessage(numbers.error)}</Notice>}
      {numbers.data && (
        <div className="flex flex-col gap-6">
          {numbers.data.can_manage && (
            <AddNumber
              workspaceId={workspace.id}
              pools={numbers.data.pools}
              used={numbers.data.limit.used}
              limit={numbers.data.limit.limit}
              onAdded={setLinking}
            />
          )}
          {linking && (
            <LinkNumber workspaceId={workspace.id} sessionId={linking} onDone={() => setLinking(null)} />
          )}
          {numbers.data.sessions.length === 0 ? (
            <Empty title="No numbers yet">
              {numbers.data.can_manage
                ? "Add a number above and link it from WhatsApp on your phone."
                : "An admin of this workspace can add one."}
            </Empty>
          ) : (
            <ul className="flex flex-col gap-4" aria-label="Numbers">
              {numbers.data.sessions.map((n) => (
                <NumberCard
                  key={n.id}
                  workspaceId={workspace.id}
                  n={n}
                  canManage={numbers.data.can_manage}
                  onLink={() => setLinking(n.id)}
                />
              ))}
            </ul>
          )}
        </div>
      )}
    </>
  );
}

function AddNumber({
  workspaceId,
  pools,
  used,
  limit,
  onAdded,
}: {
  workspaceId: string;
  pools: string[];
  used: number;
  limit: number | null;
  onAdded: (id: string) => void;
}) {
  const qc = useQueryClient();
  const choices = pools.includes("default") ? pools : ["default", ...pools];
  const [pool, setPool] = useState("default");
  const add = useMutation({
    mutationFn: () => api.addNumber(workspaceId, pool === "default" ? undefined : pool),
    onSuccess: async (n) => {
      onAdded(n.id);
      await qc.invalidateQueries({ queryKey: ["workspace", workspaceId] });
    },
  });
  const full = limit !== null && used >= limit;
  return (
    <Panel
      title="Add a number"
      description={
        limit === null
          ? "Your plan has no limit on numbers."
          : limit === 0
            ? "Your plan does not include numbers of your own. Ask the operator for a plan that does."
            : `Your plan allows ${limit} number${limit === 1 ? "" : "s"}; ${used} in use.`
      }
    >
      <form
        className="flex flex-col gap-4 sm:flex-row sm:items-end"
        onSubmit={(e: FormEvent) => {
          e.preventDefault();
          add.mutate();
        }}
      >
        {choices.length > 1 && (
          <div className="sm:w-64">
            <Field label="Pool" hint="Messages for a pool go out through its numbers.">
              {(p) => (
                <Select {...p} value={pool} onChange={(e) => setPool(e.target.value)}>
                  {choices.map((c) => (
                    <option key={c}>{c}</option>
                  ))}
                </Select>
              )}
            </Field>
          </div>
        )}
        <Button type="submit" busy={add.isPending} disabled={full}>
          Add a number
        </Button>
      </form>
      {add.error && <Notice tone="error" className="mt-4">{errorMessage(add.error)}</Notice>}
    </Panel>
  );
}

/** Links a new number: the QR code, refreshed while it is shown, or a pairing code. */
function LinkNumber({ workspaceId, sessionId, onDone }: { workspaceId: string; sessionId: string; onDone: () => void }) {
  const number = useQuery({
    queryKey: keys.number(workspaceId, sessionId),
    queryFn: () => api.number(workspaceId, sessionId),
    refetchInterval: (q) => (q.state.data?.status === "ready" ? false : LIVE_MS / 2),
  });
  const ready = number.data?.status === "ready";
  const qr = useQuery({
    queryKey: [...keys.number(workspaceId, sessionId), "qr"],
    queryFn: () => api.qrCode(workspaceId, sessionId),
    enabled: !ready,
    refetchInterval: LIVE_MS * 2,
    retry: false,
  });
  const [phone, setPhone] = useState("");
  const pairing = useMutation({ mutationFn: () => api.pairingCode(workspaceId, sessionId, phone) });
  const qc = useQueryClient();
  if (ready) {
    return (
      <Notice tone="success" title={`Linked: ${numberTitle(number.data!)}`}>
        It can send as soon as its health allows.{" "}
        <button
          type="button"
          className="font-semibold underline underline-offset-4"
          onClick={() => {
            void qc.invalidateQueries({ queryKey: keys.numbers(workspaceId) });
            onDone();
          }}
        >
          Done
        </button>
      </Notice>
    );
  }
  return (
    <Panel
      title="Link the number"
      description="On the phone: WhatsApp, Settings, Linked devices, Link a device. Scan the code, or link with a phone number instead."
      actions={
        <Button variant="quiet" size="sm" onClick={onDone}>
          Close
        </Button>
      }
    >
      <div className="grid gap-6 md:grid-cols-[auto_1fr]">
        <div className="grid size-64 place-items-center rounded-field border border-line bg-white">
          {qr.data ? (
            <img src={qr.data.qr_code} alt="QR code to link the number" className="size-60" />
          ) : qr.isError ? (
            <p className="px-4 text-center text-sm text-moss">
              {isApiError(qr.error, "qr_not_available")
                ? "No code right now: the number is starting. It appears here by itself."
                : errorMessage(qr.error)}
            </p>
          ) : (
            <Spinner label="Loading the QR code" />
          )}
        </div>
        <div className="flex flex-col gap-4">
          <p className="text-[0.95rem] text-moss">
            Status: <span className="font-semibold text-ink">{number.data?.explanations[0]?.text ?? number.data?.status ?? "…"}</span>
            . This page follows it until the number is linked.
          </p>
          <form
            className="flex flex-col gap-3"
            onSubmit={(e) => {
              e.preventDefault();
              pairing.mutate();
            }}
          >
            <Field label="Phone number" hint="The number being linked, in international format: +8801712345678.">
              {(p) => <Input {...p} inputMode="tel" autoComplete="tel" value={phone} onChange={(e) => setPhone(e.target.value)} />}
            </Field>
            <div>
              <Button type="submit" variant="secondary" busy={pairing.isPending} disabled={!phone.trim()}>
                Get a pairing code
              </Button>
            </div>
          </form>
          {pairing.data && (
            <div role="status">
              <p className="text-sm text-moss">Enter this code on the phone, under Link with phone number instead:</p>
              <p className="font-mono text-[2rem] font-bold tracking-[0.2em] text-bottle">{pairing.data.pairing_code}</p>
            </div>
          )}
          {pairing.error && <Notice tone="error">{errorMessage(pairing.error)}</Notice>}
        </div>
      </div>
    </Panel>
  );
}

function NumberCard({
  workspaceId,
  n,
  canManage,
  onLink,
}: {
  workspaceId: string;
  n: NumberView;
  canManage: boolean;
  onLink: () => void;
}) {
  const qc = useQueryClient();
  const [confirm, setConfirm] = useState(false);
  const refresh = () => qc.invalidateQueries({ queryKey: ["workspace", workspaceId] });
  const start = useMutation({ mutationFn: () => api.startNumber(workspaceId, n.id), onSuccess: refresh });
  const remove = useMutation({
    mutationFn: () => api.deleteNumber(workspaceId, n.id),
    onSuccess: async () => {
      setConfirm(false);
      await refresh();
    },
  });
  const manage = canManage && n.self_service;
  return (
    <li id={n.id} className={cx("rounded-panel border bg-leaf p-5", n.needs_attention ? "border-jute" : "border-line")}>
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h2 className="text-xl font-semibold">{numberTitle(n)}</h2>
          <p className="text-sm text-moss">
            Pool {n.pool}
            {n.provider === "meta-cloud" ? ", official Cloud API" : ", linked device"}
            {n.name && n.phone ? `, ${n.name}` : ""}
          </p>
        </div>
        <p className={cx("inline-flex items-center gap-2 font-semibold", n.eligible ? "text-bottle" : "text-brick")}>
          <span aria-hidden="true" className={cx("inline-block size-2.5 rounded-full", n.eligible ? "bg-bottle" : "bg-brick")} />
          {n.eligible ? "Ready to send" : "Cannot send now"}
        </p>
      </div>
      {n.explanations.length > 0 && (
        <ul className="mt-3 flex flex-col gap-1 text-[0.95rem]">
          {n.explanations.map((e) => (
            <li key={e.code}>{e.text}</li>
          ))}
        </ul>
      )}
      <dl className="mt-4 grid grid-cols-2 gap-x-6 gap-y-2 text-[0.92rem] sm:grid-cols-4">
        <div>
          <dt className="text-moss">Health</dt>
          <dd className="font-semibold">{n.score} of 100</dd>
        </div>
        <div>
          <dt className="text-moss">Sent today</dt>
          <dd className="font-semibold">{n.sent_last_day}</dd>
        </div>
        <div>
          <dt className="text-moss">Last success</dt>
          <dd className="font-semibold">{relativeTime(n.last_success_at)}</dd>
        </div>
        <div>
          <dt className="text-moss">{n.quality ? "Quality at Meta" : "Status"}</dt>
          <dd className="font-semibold">{n.quality ?? n.status.replace(/_/g, " ")}</dd>
        </div>
      </dl>
      {manage ? (
        <div className="mt-4 flex flex-wrap gap-2 border-t border-line pt-4">
          {n.status !== "ready" && (
            <Button size="sm" onClick={onLink}>
              Link
            </Button>
          )}
          <Button size="sm" variant="secondary" busy={start.isPending} onClick={() => start.mutate()}>
            Restart
          </Button>
          <Button size="sm" variant="secondary" className="text-brick! border-brick/40!" onClick={() => setConfirm(true)}>
            Delete
          </Button>
        </div>
      ) : (
        !n.self_service && (
          <p className="mt-4 border-t border-line pt-3 text-sm text-moss">Managed by the operator of this service.</p>
        )
      )}
      {start.error && <Notice tone="error" className="mt-3">{errorMessage(start.error)}</Notice>}
      <ConfirmDialog
        open={confirm}
        title={`Delete ${numberTitle(n)}?`}
        confirmLabel="Delete number"
        busy={remove.isPending}
        error={remove.error ? errorMessage(remove.error) : null}
        onConfirm={() => remove.mutate()}
        onClose={() => setConfirm(false)}
      >
        The number is unlinked and removed from its gateway; new messages go through your other numbers. To use it again, add and link it anew.
      </ConfirmDialog>
    </li>
  );
}
