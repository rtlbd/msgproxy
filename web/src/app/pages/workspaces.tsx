// Home, creating a workspace, a workspace's settings, its members and its invitations.

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useEffect, useState, type FormEvent, type ReactNode } from "react";
import { Link, Navigate, useNavigate, useParams } from "react-router";
import { api, isApiError } from "../../api/client";
import { errorMessage } from "../../api/errors";
import {
  ASSIGNABLE_ROLES,
  ROLE_TEXT,
  atLeast,
  keys,
  useInvitations,
  useMe,
  useMembers,
  useWorkspace,
  useWorkspaceMutation,
} from "../../api/queries";
import type { Invitation, Member, Role, Workspace } from "../../api/types";
import { pendingInvitation } from "../../lib/fragment";
import {
  Button,
  ConfirmDialog,
  Field,
  Input,
  Notice,
  PageHeader,
  Panel,
  RoleBadge,
  Select,
  Spinner,
  formatDate,
} from "../../ui";
import { lastWorkspace, rememberWorkspace } from "../Shell";

export function HomePage() {
  const me = useMe();
  if (!me.data) return null;
  if (pendingInvitation()) return <Navigate to="/invitation" replace />;
  const w = lastWorkspace(me.data.workspaces);
  return <Navigate to={w ? `/w/${w.id}` : "/workspaces/new"} replace />;
}

/** `Acme Ltd.` → `acme-ltd`: a suggestion for the short name, which the person can change. */
export function slugify(text: string): string {
  return text
    .normalize("NFKD")
    .replace(/[̀-ͯ]/g, "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 63)
    .replace(/-+$/g, "");
}

export function isSlug(s: string) {
  return /^[a-z0-9][a-z0-9-]{0,62}$/.test(s);
}

export function NewWorkspacePage() {
  const me = useMe();
  const qc = useQueryClient();
  const navigate = useNavigate();
  const [displayName, setDisplayName] = useState("");
  const [name, setName] = useState("");
  const [nameTouched, setNameTouched] = useState(false);
  const slug = nameTouched ? name : slugify(displayName);
  const create = useMutation({
    mutationFn: () => api.createWorkspace(slug, displayName.trim() || undefined),
    onSuccess: async (w) => {
      rememberWorkspace(w.id);
      await qc.invalidateQueries({ queryKey: keys.me });
      navigate(`/w/${w.id}`);
    },
  });
  const first = (me.data?.workspaces.length ?? 0) === 0;
  const verified = me.data?.user.email_verified;
  const code = isApiError(create.error) ? create.error.code : null;
  const nameError =
    code === "invalid_name" || code === "name_taken"
      ? errorMessage(create.error)
      : slug && !isSlug(slug)
        ? "Use lower-case letters, digits and hyphens, starting with a letter or digit."
        : null;
  const submit = (e: FormEvent) => {
    e.preventDefault();
    if (!slug || !isSlug(slug)) {
      setNameTouched(true);
      return;
    }
    create.mutate();
  };
  return (
    <>
      <PageHeader title={first ? "Create your first workspace" : "Create a workspace"}>
        A workspace holds your numbers, API keys and messages, and the people who manage them.
        Keep production and testing apart by giving each its own.
      </PageHeader>
      <Panel className="max-w-[36rem]">
        <form className="flex flex-col gap-5" onSubmit={submit} noValidate>
          {create.error && code !== "invalid_name" && code !== "name_taken" && (
            <Notice tone="error">{errorMessage(create.error)}</Notice>
          )}
          <Field label="Name" hint="What you and your team see, for example Acme Ltd.">
            {(p) => (
              <Input {...p} required maxLength={100} value={displayName} onChange={(e) => setDisplayName(e.target.value)} />
            )}
          </Field>
          <Field
            label="Short name"
            hint="Used in the API's audit log and by the operator. It cannot be changed later."
            error={nameError}
          >
            {(p) => (
              <Input
                {...p}
                required
                maxLength={63}
                spellCheck={false}
                autoCapitalize="none"
                className="font-mono"
                value={slug}
                onChange={(e) => {
                  setNameTouched(true);
                  setName(e.target.value.toLowerCase());
                }}
              />
            )}
          </Field>
          <div>
            <Button type="submit" busy={create.isPending} disabled={!verified}>
              Create workspace
            </Button>
            {!verified && (
              <p className="mt-2 text-sm text-moss">Verify your e-mail address first.</p>
            )}
          </div>
        </form>
      </Panel>
    </>
  );
}

/** Loads the workspace of the address, or says it is not there. */
export function useCurrentWorkspace(): { id: string; workspace?: Workspace; view?: ReactNode } {
  const { workspaceId = "" } = useParams();
  const workspace = useWorkspace(workspaceId);
  useEffect(() => {
    // A look from the Console is no workspace of the person's.
    if (workspace.data && !api.readOnly) rememberWorkspace(workspace.data.id);
  }, [workspace.data]);
  if (workspace.isPending) return { id: workspaceId, view: <Spinner label="Loading" /> };
  if (workspace.isError) {
    return {
      id: workspaceId,
      view: isApiError(workspace.error, "not_found") ? (
        <>
          <PageHeader title="Workspace not found" />
          <p>
            It does not exist, or you are not a member of it.{" "}
            <Link className="font-semibold text-bottle underline underline-offset-4" to="/">
              Go to your workspaces
            </Link>
          </p>
        </>
      ) : (
        <Notice tone="error">{errorMessage(workspace.error)}</Notice>
      ),
    };
  }
  return { id: workspaceId, workspace: workspace.data };
}

export function WorkspacePage() {
  const { id, workspace, view } = useCurrentWorkspace();
  const [displayName, setDisplayName] = useState<string | null>(null);
  const rename = useWorkspaceMutation(id, (name: string) => api.updateWorkspace(id, name));
  if (!workspace) return <>{view}</>;
  const canEdit = atLeast(workspace.role, "admin");
  const value = displayName ?? workspace.display_name;
  return (
    <>
      <PageHeader title={workspace.display_name}>
        You are {workspace.role === "admin" ? "an admin" : `the ${workspace.role}`} of this
        workspace. {ROLE_TEXT[workspace.role]}.
      </PageHeader>
      <div className="flex flex-col gap-6">
        <Panel title="Details">
          <dl className="grid gap-x-8 gap-y-3 sm:grid-cols-[10rem_1fr]">
            <dt className="text-moss">Short name</dt>
            <dd className="font-mono break-all">{workspace.name}</dd>
            <dt className="text-moss">Plan</dt>
            <dd>{workspace.plan}</dd>
            <dt className="text-moss">Your role</dt>
            <dd>
              <RoleBadge role={workspace.role} />
            </dd>
            <dt className="text-moss">Created</dt>
            <dd>{formatDate(workspace.created_at)}</dd>
          </dl>
        </Panel>
        <Panel
          title="Name"
          description={
            canEdit
              ? "The name you and your team see in the dashboard."
              : "Admins and the owner can change the name."
          }
        >
          <form
            className="flex flex-col gap-4 sm:flex-row sm:items-end"
            noValidate
            onSubmit={(e) => {
              e.preventDefault();
              rename.mutate(value.trim(), { onSuccess: () => setDisplayName(null) });
            }}
          >
            <div className="flex-1">
              <Field label="Workspace name" error={rename.error ? errorMessage(rename.error) : null}>
                {(p) => (
                  <Input {...p} maxLength={100} disabled={!canEdit} value={value} onChange={(e) => setDisplayName(e.target.value)} />
                )}
              </Field>
            </div>
            {canEdit && (
              <Button type="submit" busy={rename.isPending} disabled={value.trim() === workspace.display_name}>
                Save name
              </Button>
            )}
          </form>
          {rename.isSuccess && displayName === null && (
            <p role="status" className="mt-3 text-sm text-bottle">
              Name saved.
            </p>
          )}
        </Panel>
      </div>
    </>
  );
}

type Pending =
  | { kind: "remove"; member: Member }
  | { kind: "leave"; member: Member }
  | { kind: "transfer"; member: Member }
  | null;

export function MembersPage() {
  const { id, workspace, view } = useCurrentWorkspace();
  const me = useMe();
  const members = useMembers(id);
  const qc = useQueryClient();
  const navigate = useNavigate();
  const [pending, setPending] = useState<Pending>(null);
  const [roleError, setRoleError] = useState<string | null>(null);
  const setRole = useWorkspaceMutation(id, ({ userId, role }: { userId: string; role: (typeof ASSIGNABLE_ROLES)[number] }) =>
    api.setRole(id, userId, role),
  );
  const act = useMutation({
    mutationFn: async (p: NonNullable<Pending>) => {
      if (p.kind === "transfer") await api.transferOwnership(id, p.member.user_id);
      else await api.removeMember(id, p.member.user_id);
      return p;
    },
    onSuccess: async (p) => {
      setPending(null);
      if (p.kind === "leave") {
        qc.removeQueries({ queryKey: ["workspace", id] });
        await qc.invalidateQueries({ queryKey: keys.me });
        navigate("/", { replace: true });
        return;
      }
      await Promise.all([
        qc.invalidateQueries({ queryKey: ["workspace", id] }),
        qc.invalidateQueries({ queryKey: keys.me }),
      ]);
    },
  });
  if (!workspace) return <>{view}</>;
  const myId = me.data?.user.id;
  const role = workspace.role;
  const isAdmin = atLeast(role, "admin");
  const close = () => {
    setPending(null);
    act.reset();
  };
  return (
    <>
      <PageHeader title="Members">
        Everyone who can open {workspace.display_name}. Roles decide what each person can change.
      </PageHeader>
      {roleError && <Notice tone="error" className="mb-4">{roleError}</Notice>}
      {members.isPending && <Spinner label="Loading members" />}
      {members.isError && <Notice tone="error">{errorMessage(members.error)}</Notice>}
      {members.data && (
        <ul className="divide-y divide-line overflow-hidden rounded-panel border border-line bg-leaf">
          {members.data.map((m) => {
            const self = m.user_id === myId;
            return (
              <li key={m.user_id} className="flex flex-col gap-3 px-5 py-4 sm:flex-row sm:items-center sm:justify-between">
                <div className="min-w-0">
                  <p className="truncate font-semibold">
                    {m.name || m.email}
                    {self && <span className="ml-2 font-normal text-moss">(you)</span>}
                  </p>
                  {m.name && <p className="truncate text-[0.95rem] text-moss">{m.email}</p>}
                  <p className="text-sm text-moss">Joined {formatDate(m.joined_at)}</p>
                </div>
                <div className="flex flex-wrap items-center gap-2">
                  {isAdmin && m.role !== "owner" && !self ? (
                    <label className="flex items-center gap-2">
                      <span className="sr-only">Role of {m.name || m.email}</span>
                      <Select
                        className="min-h-9! w-auto py-1"
                        value={m.role}
                        disabled={setRole.isPending}
                        onChange={(e) => {
                          setRoleError(null);
                          setRole.mutate(
                            { userId: m.user_id, role: e.target.value as (typeof ASSIGNABLE_ROLES)[number] },
                            { onError: (err) => setRoleError(errorMessage(err)) },
                          );
                        }}
                      >
                        {ASSIGNABLE_ROLES.map((r) => (
                          <option key={r} value={r}>
                            {r[0]!.toUpperCase() + r.slice(1)}
                          </option>
                        ))}
                      </Select>
                    </label>
                  ) : (
                    <RoleBadge role={m.role} />
                  )}
                  {role === "owner" && !self && (
                    <Button size="sm" variant="secondary" onClick={() => setPending({ kind: "transfer", member: m })}>
                      Make owner
                    </Button>
                  )}
                  {isAdmin && !self && m.role !== "owner" && (
                    <Button size="sm" variant="secondary" onClick={() => setPending({ kind: "remove", member: m })}>
                      Remove
                    </Button>
                  )}
                  {self && m.role !== "owner" && !api.readOnly && (
                    <Button size="sm" variant="secondary" onClick={() => setPending({ kind: "leave", member: m })}>
                      Leave workspace
                    </Button>
                  )}
                </div>
              </li>
            );
          })}
        </ul>
      )}
      {role === "owner" && (
        <p className="mt-4 max-w-[62ch] text-sm text-moss">
          You own this workspace, so you cannot leave it. Make another member the owner first; you
          stay on as an admin.
        </p>
      )}
      <MemberDialog
        pending={pending}
        workspace={workspace}
        busy={act.isPending}
        error={act.error ? errorMessage(act.error) : null}
        onConfirm={() => pending && act.mutate(pending)}
        onClose={close}
      />
    </>
  );
}

function MemberDialog({
  pending,
  workspace,
  busy,
  error,
  onConfirm,
  onClose,
}: {
  pending: Pending;
  workspace: Workspace;
  busy: boolean;
  error: string | null;
  onConfirm: () => void;
  onClose: () => void;
}) {
  const who = pending ? pending.member.name || pending.member.email : "";
  const text = {
    remove: {
      title: `Remove ${who}?`,
      body: `They lose access to ${workspace.display_name} at once. You can invite them again later.`,
      confirm: "Remove member",
    },
    leave: {
      title: `Leave ${workspace.display_name}?`,
      body: "You lose access at once. An admin can invite you again.",
      confirm: "Leave workspace",
    },
    transfer: {
      title: `Make ${who} the owner?`,
      body: `${who} becomes the owner of ${workspace.display_name}, with billing and deletion. You become an admin, and only the new owner can give ownership back.`,
      confirm: "Transfer ownership",
    },
  };
  const t = pending ? text[pending.kind] : null;
  return (
    <ConfirmDialog
      open={!!pending}
      title={t?.title ?? ""}
      confirmLabel={t?.confirm ?? ""}
      busy={busy}
      error={error}
      onConfirm={onConfirm}
      onClose={onClose}
    >
      {t?.body}
    </ConfirmDialog>
  );
}

export function InvitationsPage() {
  const { id, workspace, view } = useCurrentWorkspace();
  const isAdmin = workspace ? atLeast(workspace.role, "admin") : false;
  const invitations = useInvitations(id, isAdmin);
  const [email, setEmail] = useState("");
  const [role, setRole] = useState<Exclude<Role, "owner">>("developer");
  const [sentTo, setSentTo] = useState<string | null>(null);
  const [revoking, setRevoking] = useState<Invitation | null>(null);
  const invite = useWorkspaceMutation(id, () => api.invite(id, email.trim(), role));
  const revoke = useWorkspaceMutation(id, (inv: Invitation) => api.revokeInvitation(id, inv.id));
  if (!workspace) return <>{view}</>;
  if (!isAdmin) {
    return (
      <>
        <PageHeader title="Invitations" />
        <Notice>Admins and the owner invite people. Ask one of them to invite who you need.</Notice>
      </>
    );
  }
  const code = isApiError(invite.error) ? invite.error.code : null;
  return (
    <>
      <PageHeader title="Invitations">
        Invite people by e-mail. They get a link that works for 7 days, sign up with that address
        if they have no account, and join with the role you chose.
      </PageHeader>
      <div className="flex flex-col gap-6">
        <Panel title="Invite someone">
          <form
            className="grid gap-4 sm:grid-cols-[1fr_12rem_auto] sm:items-end"
            noValidate
            onSubmit={(e) => {
              e.preventDefault();
              setSentTo(null);
              invite.mutate(undefined, {
                onSuccess: () => {
                  setSentTo(email.trim());
                  setEmail("");
                },
              });
            }}
          >
            <Field label="E-mail address" error={code === "invalid_email" || code === "already_member" ? errorMessage(invite.error) : null}>
              {(p) => (
                <Input {...p} type="email" autoComplete="off" required value={email} onChange={(e) => setEmail(e.target.value)} />
              )}
            </Field>
            <Field label="Role">
              {(p) => (
                <Select {...p} value={role} onChange={(e) => setRole(e.target.value as Exclude<Role, "owner">)}>
                  {ASSIGNABLE_ROLES.map((r) => (
                    <option key={r} value={r}>
                      {r[0]!.toUpperCase() + r.slice(1)}
                    </option>
                  ))}
                </Select>
              )}
            </Field>
            <Button type="submit" busy={invite.isPending}>
              Send invitation
            </Button>
          </form>
          <p className="mt-3 text-sm text-moss">
            {role[0]!.toUpperCase() + role.slice(1)}: {ROLE_TEXT[role]}.
          </p>
          {invite.error && code !== "invalid_email" && code !== "already_member" && (
            <Notice tone="error" className="mt-4">{errorMessage(invite.error)}</Notice>
          )}
          {sentTo && (
            <Notice tone="success" className="mt-4">
              Invitation sent to {sentTo}. An earlier invitation to that address no longer works.
            </Notice>
          )}
        </Panel>
        <Panel title="Waiting for an answer">
          {invitations.isPending && <Spinner label="Loading invitations" />}
          {invitations.isError && <Notice tone="error">{errorMessage(invitations.error)}</Notice>}
          {invitations.data?.length === 0 && (
            <p className="text-moss">Nobody is invited right now. Invitations appear here until they are accepted, revoked or expire.</p>
          )}
          {!!invitations.data?.length && (
            <ul className="-my-3 divide-y divide-line">
              {invitations.data.map((inv) => (
                <li key={inv.id} className="flex flex-col gap-2 py-3 sm:flex-row sm:items-center sm:justify-between">
                  <div className="min-w-0">
                    <p className="truncate font-semibold">{inv.email}</p>
                    <p className="text-sm text-moss">
                      Sent {formatDate(inv.created_at)}, works until {formatDate(inv.expires_at)}
                    </p>
                  </div>
                  <div className="flex items-center gap-2">
                    <RoleBadge role={inv.role} />
                    <Button size="sm" variant="secondary" onClick={() => setRevoking(inv)}>
                      Revoke
                    </Button>
                  </div>
                </li>
              ))}
            </ul>
          )}
        </Panel>
      </div>
      <ConfirmDialog
        open={!!revoking}
        title={`Revoke the invitation to ${revoking?.email ?? ""}?`}
        confirmLabel="Revoke invitation"
        busy={revoke.isPending}
        error={revoke.error ? errorMessage(revoke.error) : null}
        onConfirm={() => revoking && revoke.mutate(revoking, { onSuccess: () => setRevoking(null) })}
        onClose={() => {
          setRevoking(null);
          revoke.reset();
        }}
      >
        The link in their e-mail stops working. You can invite them again later.
      </ConfirmDialog>
    </>
  );
}
