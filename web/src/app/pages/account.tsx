// The person's own settings: name, password, logins, two-factor login, deleting the account.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Link, useNavigate } from "react-router";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { keys, useMe, useMeMutation } from "../../api/queries";
import type { Me, TwoFactorSetup } from "../../api/types";
import { Button, ConfirmDialog, Field, Input, Notice, PageHeader, Panel } from "../../ui";
import { PASSWORD_HINT } from "./auth";

export function AccountPage() {
  const me = useMe();
  if (!me.data) return null;
  return (
    <>
      <PageHeader title="Your account">{me.data.user.email}</PageHeader>
      <div className="flex flex-col gap-6">
        <NamePanel me={me.data} />
        <PasswordPanel />
        <TwoFactorPanel me={me.data} />
        <LoginsPanel />
        <DeleteAccountPanel me={me.data} />
      </div>
    </>
  );
}

function NamePanel({ me }: { me: Me }) {
  const [name, setName] = useState<string | null>(null);
  const save = useMeMutation((n: string) => api.updateMe(n));
  const value = name ?? me.user.name;
  return (
    <Panel title="Name" description="How your teammates see you in member lists.">
      <form
        className="flex flex-col gap-4 sm:flex-row sm:items-end"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          save.mutate(value.trim(), { onSuccess: () => setName(null) });
        }}
      >
        <div className="flex-1">
          <Field label="Your name" error={save.error ? errorMessage(save.error) : null}>
            {(p) => <Input {...p} autoComplete="name" maxLength={100} value={value} onChange={(e) => setName(e.target.value)} />}
          </Field>
        </div>
        <Button type="submit" busy={save.isPending} disabled={value.trim() === me.user.name}>
          Save name
        </Button>
      </form>
      {save.isSuccess && name === null && (
        <p role="status" className="mt-3 text-sm text-bottle">
          Name saved.
        </p>
      )}
    </Panel>
  );
}

function PasswordPanel() {
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const change = useMutation({
    mutationFn: () => api.changePassword(current, next),
    onSuccess: () => {
      setCurrent("");
      setNext("");
    },
  });
  const code = isApiError(change.error) ? change.error.code : null;
  return (
    <Panel title="Password" description="Changing it ends your other logins; this one stays.">
      <form
        className="flex max-w-[28rem] flex-col gap-4"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          change.mutate();
        }}
      >
        {change.error && code !== "wrong_password" && code !== "weak_password" && (
          <Notice tone="error">{errorMessage(change.error)}</Notice>
        )}
        {change.isSuccess && <Notice tone="success">Password changed. Your other logins have ended.</Notice>}
        <Field label="Current password" error={code === "wrong_password" ? errorMessage(change.error) : null}>
          {(p) => <Input {...p} type="password" autoComplete="current-password" value={current} onChange={(e) => setCurrent(e.target.value)} />}
        </Field>
        <Field label="New password" hint={PASSWORD_HINT} error={code === "weak_password" ? errorMessage(change.error) : null}>
          {(p) => <Input {...p} type="password" autoComplete="new-password" value={next} onChange={(e) => setNext(e.target.value)} />}
        </Field>
        <div>
          <Button type="submit" busy={change.isPending} disabled={!current || !next}>
            Change password
          </Button>
        </div>
      </form>
    </Panel>
  );
}

function LoginsPanel() {
  const [confirming, setConfirming] = useState(false);
  const qc = useQueryClient();
  const navigate = useNavigate();
  const everywhere = useMutation({
    mutationFn: () => api.logoutEverywhere(),
    onSuccess: () => {
      qc.clear();
      qc.setQueryData(keys.me, null);
      navigate("/login", { replace: true });
    },
  });
  return (
    <Panel
      title="Logins"
      description="Logged in on a computer you no longer use, or think someone else has your password? End every login of your account, this one included."
    >
      <Button variant="secondary" onClick={() => setConfirming(true)}>
        Log out everywhere
      </Button>
      <ConfirmDialog
        open={confirming}
        title="Log out everywhere?"
        confirmLabel="Log out everywhere"
        busy={everywhere.isPending}
        error={everywhere.error ? errorMessage(everywhere.error) : null}
        onConfirm={() => everywhere.mutate()}
        onClose={() => {
          setConfirming(false);
          everywhere.reset();
        }}
      >
        Every browser logged in to your account is logged out, this one too. Change your password
        as well if you think someone else knows it.
      </ConfirmDialog>
    </Panel>
  );
}

// ---- two-factor login ---------------------------------------------------------------------------

type TwoFactorStep =
  | { step: "idle" }
  | { step: "password" }
  | { step: "scan"; setup: TwoFactorSetup }
  | { step: "codes"; codes: string[]; renewed: boolean }
  | { step: "renew" }
  | { step: "disable" };

function TwoFactorPanel({ me }: { me: Me }) {
  const [state, setState] = useState<TwoFactorStep>({ step: "idle" });
  const on = me.user.two_factor_enabled;
  const left = me.recovery_codes_left;
  return (
    <Panel
      title="Two-factor login"
      description="Ask for a code from an authenticator app (Google Authenticator, 1Password, Authy and the like) after your password, so a stolen password alone cannot log in."
    >
      {state.step === "codes" ? (
        <RecoveryCodes codes={state.codes} renewed={state.renewed} onDone={() => setState({ step: "idle" })} />
      ) : on ? (
        <>
          <p className="mb-4 flex flex-wrap items-center gap-2">
            <span className="inline-flex items-center gap-1.5 rounded-full bg-bottle px-2.5 py-0.5 text-sm font-semibold text-leaf">
              On
            </span>
            <span className={left !== null && left <= 2 ? "font-semibold text-brick" : "text-moss"}>
              {left === null ? "" : left === 1 ? "1 recovery code left." : `${left} recovery codes left.`}
              {left !== null && left <= 2 && " Make new ones now."}
            </span>
          </p>
          {state.step === "renew" && (
            <PasswordAndCode
              intro="New codes replace the old ones, which stop working."
              submitLabel="Make new recovery codes"
              action={(password, code) => api.renewRecoveryCodes(password, code)}
              onDone={(r) => setState({ step: "codes", codes: r.recovery_codes, renewed: true })}
              onCancel={() => setState({ step: "idle" })}
            />
          )}
          {state.step === "disable" && (
            <PasswordAndCode
              intro="Logging in will need only your password again."
              submitLabel="Turn off two-factor login"
              danger
              action={async (password, code) => {
                await api.twoFactorDisable(password, code);
                return null;
              }}
              onDone={() => setState({ step: "idle" })}
              onCancel={() => setState({ step: "idle" })}
            />
          )}
          {state.step !== "renew" && state.step !== "disable" && (
            <div className="flex flex-wrap gap-2">
              <Button variant="secondary" onClick={() => setState({ step: "renew" })}>
                Make new recovery codes
              </Button>
              <Button variant="secondary" onClick={() => setState({ step: "disable" })}>
                Turn off
              </Button>
            </div>
          )}
        </>
      ) : state.step === "password" ? (
        <SetupPassword onSetup={(setup) => setState({ step: "scan", setup })} onCancel={() => setState({ step: "idle" })} />
      ) : state.step === "scan" ? (
        <Scan
          setup={state.setup}
          onEnabled={(codes) => setState({ step: "codes", codes, renewed: false })}
          onCancel={() => setState({ step: "idle" })}
        />
      ) : (
        <>
          <p className="mb-4 text-moss">Off. Logging in needs only your password.</p>
          <Button onClick={() => setState({ step: "password" })}>Turn on two-factor login</Button>
        </>
      )}
    </Panel>
  );
}

function SetupPassword({ onSetup, onCancel }: { onSetup: (s: TwoFactorSetup) => void; onCancel: () => void }) {
  const [password, setPassword] = useState("");
  const setup = useMutation({ mutationFn: () => api.twoFactorSetup(password), onSuccess: onSetup });
  const wrong = isApiError(setup.error, "wrong_password");
  return (
    <form
      className="flex max-w-[28rem] flex-col gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        setup.mutate();
      }}
    >
      {setup.error && !wrong && <Notice tone="error">{errorMessage(setup.error)}</Notice>}
      <Field label="Your password" hint="To be sure it is you." error={wrong ? errorMessage(setup.error) : null}>
        {(p) => <Input {...p} type="password" autoComplete="current-password" autoFocus value={password} onChange={(e) => setPassword(e.target.value)} />}
      </Field>
      <div className="flex flex-wrap gap-2">
        <Button type="submit" busy={setup.isPending} disabled={!password}>
          Continue
        </Button>
        <Button variant="secondary" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

/** The secret in groups of four, easier to type into an app by hand. */
export function groupSecret(secret: string) {
  return secret.replace(/\s+/g, "").match(/.{1,4}/g)?.join(" ") ?? secret;
}

function Scan({
  setup,
  onEnabled,
  onCancel,
}: {
  setup: TwoFactorSetup;
  onEnabled: (codes: string[]) => void;
  onCancel: () => void;
}) {
  const [qr, setQr] = useState<string | null>(null);
  const [code, setCode] = useState("");
  const qc = useQueryClient();
  useEffect(() => {
    let live = true;
    import("qrcode")
      .then((m) => m.default.toDataURL(setup.otpauth_uri, { margin: 1, width: 360, color: { dark: "#0f3b2c", light: "#ffffff" } }))
      .then((url) => live && setQr(url))
      .catch(() => live && setQr(null));
    return () => {
      live = false;
    };
  }, [setup.otpauth_uri]);
  const enable = useMutation({
    mutationFn: () => api.twoFactorEnable(code),
    onSuccess: async (r) => {
      await qc.invalidateQueries({ queryKey: keys.me });
      onEnabled(r.recovery_codes);
    },
  });
  const invalid = isApiError(enable.error, "invalid_code");
  return (
    <div className="grid gap-6 md:grid-cols-[auto_1fr]">
      <div className="flex flex-col items-center gap-2">
        <div className="grid size-48 place-items-center rounded-panel border border-line bg-white p-2">
          {qr ? (
            <img src={qr} alt="QR code to add msgproxy to your authenticator app" className="size-full" />
          ) : (
            <span className="text-sm text-moss">QR code loading</span>
          )}
        </div>
      </div>
      <div className="flex min-w-0 flex-col gap-4">
        <ol className="flex list-decimal flex-col gap-2 pl-5">
          <li>Scan the QR code with your authenticator app.</li>
          <li>
            Or type this key in by hand:{" "}
            <code className="rounded bg-paddy px-1.5 py-0.5 font-mono text-[0.95rem] break-all">{groupSecret(setup.secret)}</code>
          </li>
          <li>Enter the {setup.digits}-digit code the app shows.</li>
        </ol>
        <form
          className="flex flex-col gap-4 sm:flex-row sm:items-end"
          noValidate
          onSubmit={(e) => {
            e.preventDefault();
            enable.mutate();
          }}
        >
          <div className="sm:w-48">
            <Field label="Code from the app" error={invalid ? errorMessage(enable.error) : null}>
              {(p) => (
                <Input {...p} inputMode="numeric" autoComplete="one-time-code" maxLength={setup.digits} className="font-mono text-lg tracking-[0.3em]" value={code} onChange={(e) => setCode(e.target.value.replace(/\D/g, ""))} />
              )}
            </Field>
          </div>
          <div className="flex flex-wrap gap-2">
            <Button type="submit" busy={enable.isPending} disabled={code.length !== setup.digits}>
              Turn on
            </Button>
            <Button variant="secondary" onClick={onCancel}>
              Cancel
            </Button>
          </div>
        </form>
        {enable.error && !invalid && <Notice tone="error">{errorMessage(enable.error)}</Notice>}
      </div>
    </div>
  );
}

function RecoveryCodes({ codes, renewed, onDone }: { codes: string[]; renewed: boolean; onDone: () => void }) {
  const [saved, setSaved] = useState(false);
  const [copied, setCopied] = useState(false);
  const text = codes.join("\n") + "\n";
  const download = () => {
    const url = URL.createObjectURL(new Blob([text], { type: "text/plain" }));
    const a = document.createElement("a");
    a.href = url;
    a.download = "msgproxy-recovery-codes.txt";
    a.click();
    URL.revokeObjectURL(url);
  };
  return (
    <div className="flex flex-col gap-4">
      <Notice tone="success" title={renewed ? "New recovery codes" : "Two-factor login is on"}>
        {renewed ? "The old codes no longer work. " : "Your other logins have ended. "}
        Save these codes somewhere safe, away from your phone. Each one logs you in once if you
        lose the authenticator app. They are shown only now.
      </Notice>
      <ul aria-label="Recovery codes" className="grid grid-cols-2 gap-x-6 gap-y-1.5 rounded-panel border border-line bg-white p-4 font-mono text-[1.02rem] sm:grid-cols-5 sm:gap-x-4 md:grid-cols-2 lg:grid-cols-5">
        {codes.map((c) => (
          <li key={c}>{c}</li>
        ))}
      </ul>
      <div className="flex flex-wrap gap-2">
        <Button
          variant="secondary"
          onClick={async () => {
            try {
              await navigator.clipboard.writeText(text);
              setCopied(true);
            } catch {
              setCopied(false);
            }
          }}
        >
          {copied ? "Copied" : "Copy codes"}
        </Button>
        <Button variant="secondary" onClick={download}>
          Download as text
        </Button>
      </div>
      <label className="flex items-start gap-2">
        <input type="checkbox" className="mt-1.5 size-4 accent-bottle" checked={saved} onChange={(e) => setSaved(e.target.checked)} />
        <span>I have saved my recovery codes.</span>
      </label>
      <div>
        <Button disabled={!saved} onClick={onDone}>
          Done
        </Button>
      </div>
    </div>
  );
}

function PasswordAndCode<R>({
  intro,
  submitLabel,
  danger,
  action,
  onDone,
  onCancel,
}: {
  intro: string;
  submitLabel: string;
  danger?: boolean;
  action: (password: string, code: string) => Promise<R>;
  onDone: (r: R) => void;
  onCancel: () => void;
}) {
  const [password, setPassword] = useState("");
  const [code, setCode] = useState("");
  const qc = useQueryClient();
  const run = useMutation({
    mutationFn: () => action(password, code),
    onSuccess: async (r) => {
      await qc.invalidateQueries({ queryKey: keys.me });
      onDone(r);
    },
  });
  const ec = isApiError(run.error) ? run.error.code : null;
  return (
    <form
      className="mb-2 flex max-w-[28rem] flex-col gap-4"
      noValidate
      onSubmit={(e) => {
        e.preventDefault();
        run.mutate();
      }}
    >
      <p className="text-moss">{intro}</p>
      {run.error && ec !== "wrong_password" && ec !== "invalid_code" && <Notice tone="error">{errorMessage(run.error)}</Notice>}
      <Field label="Your password" error={ec === "wrong_password" ? errorMessage(run.error) : null}>
        {(p) => <Input {...p} type="password" autoComplete="current-password" autoFocus value={password} onChange={(e) => setPassword(e.target.value)} />}
      </Field>
      <Field label="Code from the app, or a recovery code" error={ec === "invalid_code" ? errorMessage(run.error) : null}>
        {(p) => <Input {...p} autoComplete="one-time-code" spellCheck={false} className="font-mono" value={code} onChange={(e) => setCode(e.target.value)} />}
      </Field>
      <div className="flex flex-wrap gap-2">
        <Button type="submit" variant={danger ? "danger" : "primary"} busy={run.isPending} disabled={!password || !code.trim()}>
          {submitLabel}
        </Button>
        <Button variant="secondary" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </form>
  );
}

/** Deleting the account: only once the person owns no workspace. It happens at once. */
function DeleteAccountPanel({ me }: { me: Me }) {
  const owned = me.workspaces.filter((w) => w.role === "owner");
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [code, setCode] = useState("");
  const qc = useQueryClient();
  const navigate = useNavigate();
  const remove = useMutation({
    mutationFn: () => api.deleteAccount(email.trim(), password, me.user.two_factor_enabled ? code : undefined),
    onSuccess: () => {
      qc.clear();
      qc.setQueryData(keys.me, null);
      navigate("/login", { replace: true });
    },
  });
  const ec = isApiError(remove.error) ? remove.error.code : null;
  const matches = email.trim().toLowerCase() === me.user.email.toLowerCase();
  return (
    <Panel
      tone="danger"
      title="Delete your account"
      description="Your logins end and you leave every workspace you are in. The workspaces' audit logs keep a record that you left. This cannot be undone."
    >
      {owned.length > 0 ? (
        <p className="max-w-[62ch]">
          You own {owned.length === 1 ? "a workspace" : `${owned.length} workspaces`}:{" "}
          {owned.map((w, i) => (
            <span key={w.id}>
              {i > 0 && ", "}
              <Link className="font-semibold text-bottle underline underline-offset-4" to={`/w/${w.id}/members`}>
                {w.display_name}
              </Link>
            </span>
          ))}
          . Transfer {owned.length === 1 ? "it" : "each"} to another member, or delete{" "}
          {owned.length === 1 ? "it" : "them"} on the Data page, before deleting your account.
        </p>
      ) : (
        <form
          className="flex max-w-[28rem] flex-col gap-4"
          noValidate
          onSubmit={(e) => {
            e.preventDefault();
            if (matches && password) remove.mutate();
          }}
        >
          {remove.error && ec !== "wrong_password" && ec !== "invalid_code" && ec !== "confirmation" && (
            <Notice tone="error">{errorMessage(remove.error)}</Notice>
          )}
          <Field
            label={`Type ${me.user.email} to confirm`}
            error={ec === "confirmation" ? "Type your e-mail address exactly." : null}
          >
            {(p) => (
              <Input {...p} type="email" autoComplete="off" spellCheck={false} value={email} onChange={(e) => setEmail(e.target.value)} />
            )}
          </Field>
          <Field label="Your password" error={ec === "wrong_password" ? errorMessage(remove.error) : null}>
            {(p) => (
              <Input {...p} type="password" autoComplete="current-password" value={password} onChange={(e) => setPassword(e.target.value)} />
            )}
          </Field>
          {me.user.two_factor_enabled && (
            <Field label="Code from the app, or a recovery code" error={ec === "invalid_code" ? errorMessage(remove.error) : null}>
              {(p) => (
                <Input {...p} autoComplete="one-time-code" spellCheck={false} className="font-mono" value={code} onChange={(e) => setCode(e.target.value)} />
              )}
            </Field>
          )}
          <div>
            <Button
              type="submit"
              variant="danger"
              busy={remove.isPending}
              disabled={!matches || !password || (me.user.two_factor_enabled && !code.trim())}
            >
              Delete my account
            </Button>
          </div>
        </form>
      )}
    </Panel>
  );
}
