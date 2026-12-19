// Sign up, verify the address, log in (with the second factor), forgot and reset password.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useRef, useState, type FormEvent } from "react";
import { Link, Navigate, useNavigate, useSearchParams } from "react-router";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { forgetLogin, keys, useMe } from "../../api/queries";
import { pendingInvitation, readFragmentToken, safeNext } from "../../lib/fragment";
import { Button, Field, Input, Notice, Spinner } from "../../ui";
import { AuthLayout } from "../AuthLayout";

export const PASSWORD_HINT = "At least 10 characters, and not your e-mail address.";

/** Where to go after logging in: the page asked for, an invitation waiting, or home. */
function afterLogin(next: string | null): string {
  return safeNext(next) ?? (pendingInvitation() ? "/invitation" : "/");
}

export function SignupPage() {
  const [email, setEmail] = useState("");
  const [name, setName] = useState("");
  const [password, setPassword] = useState("");
  const signup = useMutation({
    mutationFn: () => api.signup(email.trim(), password, name.trim() || undefined),
  });

  if (signup.isSuccess) {
    return (
      <AuthLayout title="Check your inbox">
        <Notice tone="success" title={`We sent a link to ${email.trim()}`}>
          Open it to verify your address. It works for 48 hours. If this address already has an
          account, the e-mail says so instead: log in, or reset the password.
        </Notice>
        <p className="mt-6">
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/login">
            Log in
          </Link>
        </p>
      </AuthLayout>
    );
  }

  const code = isApiError(signup.error) ? signup.error.code : null;
  const submit = (e: FormEvent) => {
    e.preventDefault();
    signup.mutate();
  };
  return (
    <AuthLayout
      title="Create your account"
      intro="One account for every workspace you send from."
      footer={
        <>
          Already have an account?{" "}
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/login">
            Log in
          </Link>
        </>
      }
    >
      <form className="flex flex-col gap-5" onSubmit={submit} noValidate>
        {signup.error && code !== "invalid_email" && code !== "weak_password" && (
          <Notice tone="error">{errorMessage(signup.error)}</Notice>
        )}
        <Field label="E-mail address" error={code === "invalid_email" ? errorMessage(signup.error) : null}>
          {(p) => (
            <Input {...p} type="email" autoComplete="email" required value={email} onChange={(e) => setEmail(e.target.value)} />
          )}
        </Field>
        <Field label="Your name" hint="Optional. Your teammates see it.">
          {(p) => (
            <Input {...p} autoComplete="name" maxLength={100} value={name} onChange={(e) => setName(e.target.value)} />
          )}
        </Field>
        <Field
          label="Password"
          hint={PASSWORD_HINT}
          error={code === "weak_password" ? errorMessage(signup.error) : null}
        >
          {(p) => (
            <Input {...p} type="password" autoComplete="new-password" required minLength={10} maxLength={128} value={password} onChange={(e) => setPassword(e.target.value)} />
          )}
        </Field>
        <p className="text-sm text-moss">
          By creating an account you accept the{" "}
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/terms">
            Terms of service
          </Link>{" "}
          and the{" "}
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/privacy">
            Privacy policy
          </Link>
          .
        </p>
        <Button type="submit" busy={signup.isPending}>
          Create account
        </Button>
      </form>
    </AuthLayout>
  );
}

export function VerifyEmailPage() {
  const [token] = useState(readFragmentToken);
  const me = useMe();
  const qc = useQueryClient();
  const verify = useMutation({
    mutationFn: (t: string) => api.verifyEmail(t),
    onSuccess: () => qc.invalidateQueries({ queryKey: keys.me }),
  });
  const resend = useMutation({ mutationFn: () => api.resendVerification() });
  const sent = useRef(false);
  useEffect(() => {
    if (token && !sent.current) {
      sent.current = true;
      verify.mutate(token);
    }
  }, [token, verify]);

  const loggedIn = !!me.data;
  const resendBlock = loggedIn && !me.data?.user.email_verified && (
    <div className="mt-5 flex flex-col gap-3">
      {resend.isSuccess && (
        <Notice tone="success">A new link is on its way to {me.data?.user.email}.</Notice>
      )}
      {resend.error && <Notice tone="error">{errorMessage(resend.error)}</Notice>}
      <Button variant="secondary" busy={resend.isPending} onClick={() => resend.mutate()}>
        Send a new link
      </Button>
    </div>
  );

  if (!token) {
    return (
      <AuthLayout title="Verify your address">
        <p>Open the link in the e-mail we sent you. It works once, for 48 hours.</p>
        {resendBlock}
        {!loggedIn && (
          <p className="mt-6">
            <Link className="font-semibold text-bottle underline underline-offset-4" to="/login">
              Log in
            </Link>{" "}
            to have a new link sent.
          </p>
        )}
      </AuthLayout>
    );
  }
  if (verify.isSuccess) {
    return (
      <AuthLayout title="Address verified">
        <Notice tone="success">{verify.data.email} is verified.</Notice>
        <Link
          to={loggedIn ? afterLogin(null) : "/login"}
          className="mt-6 inline-flex min-h-11 w-full items-center justify-center rounded-field bg-bottle px-4 font-semibold text-leaf hover:bg-bottle-2"
        >
          {loggedIn ? "Continue" : "Log in"}
        </Link>
      </AuthLayout>
    );
  }
  if (verify.isError) {
    return (
      <AuthLayout title="This link did not work">
        <Notice tone="error">{errorMessage(verify.error)}</Notice>
        {resendBlock}
        {!loggedIn && (
          <p className="mt-6">
            <Link className="font-semibold text-bottle underline underline-offset-4" to="/login">
              Log in
            </Link>{" "}
            to have a new link sent.
          </p>
        )}
      </AuthLayout>
    );
  }
  return (
    <AuthLayout title="Verifying your address">
      <p className="flex items-center gap-3 text-moss">
        <Spinner label="Verifying" /> One moment.
      </p>
    </AuthLayout>
  );
}

export function LoginPage() {
  const [params] = useSearchParams();
  const next = params.get("next");
  const navigate = useNavigate();
  const qc = useQueryClient();
  const me = useMe();
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [challenge, setChallenge] = useState<string | null>(null);
  const [code, setCode] = useState("");
  const [useRecovery, setUseRecovery] = useState(false);
  const [expired, setExpired] = useState<string | null>(null);

  const done = async () => {
    // A new login: nothing the previous one loaded on this browser may show.
    forgetLogin(qc);
    await qc.invalidateQueries({ queryKey: keys.me });
    navigate(afterLogin(next), { replace: true });
  };
  const login = useMutation({
    mutationFn: () => api.login(email.trim(), password),
    onSuccess: async (result) => {
      if (result.kind === "two_factor") {
        setExpired(null);
        setChallenge(result.challenge);
        setCode("");
        return;
      }
      await done();
    },
  });
  const second = useMutation({
    mutationFn: () => api.loginTwoFactor(challenge ?? "", code),
    onSuccess: done,
    onError: (e) => {
      if (isApiError(e, "invalid_challenge")) {
        setChallenge(null);
        setPassword("");
        setExpired(errorMessage(e));
      }
    },
  });

  if (me.data && !login.isPending && !second.isPending && !login.isSuccess && !second.isSuccess) {
    return <Navigate to={afterLogin(next)} replace />;
  }

  if (challenge) {
    return (
      <AuthLayout
        title="Two-factor login"
        intro={
          useRecovery
            ? "Enter one of your recovery codes. Each works once."
            : "Enter the 6-digit code from your authenticator app."
        }
        footer={
          <button
            type="button"
            className="font-semibold text-bottle underline underline-offset-4"
            onClick={() => {
              setChallenge(null);
              setPassword("");
              second.reset();
            }}
          >
            Start again
          </button>
        }
      >
        <form
          className="flex flex-col gap-5"
          noValidate
          onSubmit={(e) => {
            e.preventDefault();
            second.mutate();
          }}
        >
          {second.error && !isApiError(second.error, "invalid_code") && (
            <Notice tone="error">{errorMessage(second.error)}</Notice>
          )}
          <Field
            label={useRecovery ? "Recovery code" : "Code"}
            error={isApiError(second.error, "invalid_code") ? errorMessage(second.error) : null}
          >
            {(p) =>
              useRecovery ? (
                <Input {...p} key="recovery" autoFocus autoComplete="off" spellCheck={false} placeholder="abcde-fghij" className="font-mono" value={code} onChange={(e) => setCode(e.target.value)} />
              ) : (
                <Input {...p} key="totp" autoFocus inputMode="numeric" autoComplete="one-time-code" pattern="[0-9]*" maxLength={6} placeholder="123456" className="font-mono text-lg tracking-[0.3em]" value={code} onChange={(e) => setCode(e.target.value.replace(/\D/g, ""))} />
              )
            }
          </Field>
          <Button type="submit" busy={second.isPending} disabled={!code.trim()}>
            Log in
          </Button>
          <button
            type="button"
            className="self-start text-[0.95rem] text-bottle underline underline-offset-4"
            onClick={() => {
              setUseRecovery(!useRecovery);
              setCode("");
              second.reset();
            }}
          >
            {useRecovery ? "Use a code from the app instead" : "Lost your phone? Use a recovery code"}
          </button>
        </form>
      </AuthLayout>
    );
  }

  return (
    <AuthLayout
      title="Log in"
      footer={
        <>
          New to msgproxy?{" "}
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/signup">
            Create an account
          </Link>
        </>
      }
    >
      <form
        className="flex flex-col gap-5"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          login.mutate();
        }}
      >
        {expired && !login.error && <Notice tone="error">{expired}</Notice>}
        {login.error && <Notice tone="error">{errorMessage(login.error)}</Notice>}
        <Field label="E-mail address">
          {(p) => (
            <Input {...p} type="email" autoComplete="username" required value={email} onChange={(e) => setEmail(e.target.value)} />
          )}
        </Field>
        <Field label="Password">
          {(p) => (
            <Input {...p} type="password" autoComplete="current-password" required value={password} onChange={(e) => setPassword(e.target.value)} />
          )}
        </Field>
        <div className="flex flex-wrap items-center justify-between gap-3">
          <Link className="text-[0.95rem] text-bottle underline underline-offset-4" to="/forgot-password">
            Forgot your password?
          </Link>
        </div>
        <Button type="submit" busy={login.isPending}>
          Log in
        </Button>
      </form>
    </AuthLayout>
  );
}

export function ForgotPasswordPage() {
  const [email, setEmail] = useState("");
  const forgot = useMutation({ mutationFn: () => api.forgotPassword(email.trim()) });
  if (forgot.isSuccess) {
    return (
      <AuthLayout title="Check your inbox">
        <Notice tone="success">
          If {email.trim()} has an account, a link to choose a new password is on its way. It works
          once, for one hour.
        </Notice>
        <p className="mt-6">
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/login">
            Back to log in
          </Link>
        </p>
      </AuthLayout>
    );
  }
  return (
    <AuthLayout
      title="Reset your password"
      intro="We will e-mail you a link to choose a new one."
      footer={
        <Link className="font-semibold text-bottle underline underline-offset-4" to="/login">
          Back to log in
        </Link>
      }
    >
      <form
        className="flex flex-col gap-5"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          forgot.mutate();
        }}
      >
        {forgot.error && <Notice tone="error">{errorMessage(forgot.error)}</Notice>}
        <Field label="E-mail address">
          {(p) => (
            <Input {...p} type="email" autoComplete="email" required value={email} onChange={(e) => setEmail(e.target.value)} />
          )}
        </Field>
        <Button type="submit" busy={forgot.isPending}>
          Send the link
        </Button>
      </form>
    </AuthLayout>
  );
}

export function ResetPasswordPage() {
  const [token] = useState(readFragmentToken);
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [mismatch, setMismatch] = useState(false);
  const qc = useQueryClient();
  const reset = useMutation({
    mutationFn: () => api.resetPassword(token ?? "", password),
    onSuccess: () => {
      api.setCsrf(null);
      qc.setQueryData(keys.me, null);
    },
  });
  if (!token) {
    return (
      <AuthLayout title="Reset your password">
        <p>Open the link from the e-mail we sent you, or ask for a new one.</p>
        <p className="mt-6">
          <Link className="font-semibold text-bottle underline underline-offset-4" to="/forgot-password">
            Send me a link
          </Link>
        </p>
      </AuthLayout>
    );
  }
  if (reset.isSuccess) {
    return (
      <AuthLayout title="Password changed">
        <Notice tone="success">
          Your new password is set, and every login of your account has ended.
        </Notice>
        <Link
          to="/login"
          className="mt-6 inline-flex min-h-11 w-full items-center justify-center rounded-field bg-bottle px-4 font-semibold text-leaf hover:bg-bottle-2"
        >
          Log in
        </Link>
      </AuthLayout>
    );
  }
  const code = isApiError(reset.error) ? reset.error.code : null;
  return (
    <AuthLayout title="Choose a new password">
      <form
        className="flex flex-col gap-5"
        noValidate
        onSubmit={(e) => {
          e.preventDefault();
          if (password !== confirm) {
            setMismatch(true);
            return;
          }
          setMismatch(false);
          reset.mutate();
        }}
      >
        {reset.error && code !== "weak_password" && (
          <Notice tone="error">
            {errorMessage(reset.error)}{" "}
            {code === "invalid_token" && (
              <Link className="font-semibold underline underline-offset-4" to="/forgot-password">
                Send a new link
              </Link>
            )}
          </Notice>
        )}
        <Field label="New password" hint={PASSWORD_HINT} error={code === "weak_password" ? errorMessage(reset.error) : null}>
          {(p) => (
            <Input {...p} type="password" autoComplete="new-password" value={password} onChange={(e) => setPassword(e.target.value)} />
          )}
        </Field>
        <Field label="The same password again" error={mismatch ? "The two passwords are not the same." : null}>
          {(p) => (
            <Input {...p} type="password" autoComplete="new-password" value={confirm} onChange={(e) => setConfirm(e.target.value)} />
          )}
        </Field>
        <Button type="submit" busy={reset.isPending}>
          Set the new password
        </Button>
      </form>
    </AuthLayout>
  );
}
