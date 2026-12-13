// Accepting an invitation: /invitation#token=mpi_…, logged in or not yet.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState } from "react";
import { Link, useNavigate } from "react-router";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import { keys, useMe } from "../../api/queries";
import {
  clearPendingInvitation,
  pendingInvitation,
  readFragmentToken,
  savePendingInvitation,
} from "../../lib/fragment";
import { Button, Notice, Spinner } from "../../ui";
import { AuthLayout } from "../AuthLayout";
import { rememberWorkspace } from "../Shell";

const linkClass = "font-semibold text-bottle underline underline-offset-4";

export function InvitationPage() {
  const [token] = useState(() => readFragmentToken() ?? pendingInvitation());
  const me = useMe();
  const qc = useQueryClient();
  const navigate = useNavigate();
  useEffect(() => {
    // Kept until it is used, so logging in or signing up first does not lose it.
    if (token) savePendingInvitation(token);
  }, [token]);
  const accept = useMutation({
    mutationFn: () => api.acceptInvitation(token ?? ""),
    onSuccess: async (w) => {
      clearPendingInvitation();
      rememberWorkspace(w.id);
      await qc.invalidateQueries({ queryKey: keys.me });
      navigate(`/w/${w.id}`, { replace: true });
    },
    onError: (e) => {
      if (isApiError(e, "invalid_token")) clearPendingInvitation();
    },
  });
  const logout = useMutation({
    mutationFn: () => api.logout(),
    onSettled: () => qc.setQueryData(keys.me, null),
  });

  if (!token) {
    return (
      <AuthLayout title="Invitation">
        <p>Open the link from your invitation e-mail. If it has expired, ask for a new invitation.</p>
        <p className="mt-6">
          <Link className={linkClass} to="/">
            Go to the dashboard
          </Link>
        </p>
      </AuthLayout>
    );
  }
  if (me.isPending) {
    return (
      <AuthLayout title="You are invited">
        <Spinner label="Loading" />
      </AuthLayout>
    );
  }
  if (!me.data) {
    return (
      <AuthLayout
        title="You are invited"
        intro="Someone invited you to their msgproxy workspace. Log in with the address the invitation was sent to, or create an account with it."
      >
        <div className="flex flex-col gap-3">
          <Link
            to="/login?next=/invitation"
            className="inline-flex min-h-11 items-center justify-center rounded-field bg-bottle px-4 font-semibold text-leaf hover:bg-bottle-2"
          >
            Log in
          </Link>
          <Link
            to="/signup"
            className="inline-flex min-h-11 items-center justify-center rounded-field border border-bottle/40 px-4 font-semibold text-bottle hover:bg-bottle/5"
          >
            Create an account
          </Link>
        </div>
        <p className="mt-5 text-sm text-moss">
          This browser keeps the invitation for you while you sign up and verify your address.
        </p>
      </AuthLayout>
    );
  }
  const user = me.data.user;
  if (!user.email_verified) {
    return (
      <AuthLayout title="Verify your address first">
        <p>
          Open the link we sent to {user.email}, then come back here. The invitation waits in this
          browser.
        </p>
        <p className="mt-6">
          <Link className={linkClass} to="/verify-email">
            Send me a new link
          </Link>
        </p>
      </AuthLayout>
    );
  }
  const other = isApiError(accept.error, "invitation_for_another_address");
  return (
    <AuthLayout
      title="Join the workspace"
      intro={
        <>
          You are logged in as <strong className="text-ink">{user.email}</strong>.
        </>
      }
    >
      {accept.error && (
        <Notice tone="error" className="mb-5">
          {errorMessage(accept.error)}
        </Notice>
      )}
      {isApiError(accept.error, "invalid_token") ? (
        <Link className={linkClass} to="/">
          Go to the dashboard
        </Link>
      ) : other ? (
        <Button variant="secondary" className="w-full" busy={logout.isPending} onClick={() => logout.mutate()}>
          Log out and use another account
        </Button>
      ) : (
        <Button className="w-full" busy={accept.isPending} onClick={() => accept.mutate()}>
          Accept the invitation
        </Button>
      )}
      <p className="mt-6">
        <button
          type="button"
          className="text-[0.95rem] text-moss underline underline-offset-4"
          onClick={() => {
            clearPendingInvitation();
            navigate("/");
          }}
        >
          Not now
        </button>
      </p>
    </AuthLayout>
  );
}
