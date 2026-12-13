import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { clearPendingInvitation, pendingInvitation, savePendingInvitation } from "../lib/fragment";
import { acme, ana, apiError, fakeApi, meBody } from "../test/http";
import { renderApp } from "../test/render";

beforeEach(() => {
  localStorage.clear();
  clearPendingInvitation();
  // jsdom has no <dialog> methods.
  HTMLDialogElement.prototype.showModal ??= function (this: HTMLDialogElement) {
    this.setAttribute("open", "");
  };
  HTMLDialogElement.prototype.close ??= function (this: HTMLDialogElement) {
    this.removeAttribute("open");
  };
});
afterEach(() => vi.unstubAllGlobals());

const loggedOut = { "GET /me": apiError(401, "not_logged_in") };

describe("logging in", () => {
  it("asks for the second factor, then opens the workspace", async () => {
    let loggedIn = false;
    const { calls } = fakeApi({
      "GET /me": () => (loggedIn ? { body: meBody() } : apiError(401, "not_logged_in")),
      "POST /login": { body: { two_factor_required: true, challenge: "mpc_1", expires_in: 300 } },
      "POST /login/two-factor": (req) => {
        if ((req.body as { code: string }).code !== "123456") return apiError(422, "invalid_code");
        loggedIn = true;
        return { body: { user: ana, csrf_token: "csrf-1" } };
      },
      "GET /workspaces/w-acme": { body: acme },
    });
    const user = userEvent.setup();
    const { router } = renderApp("/login");
    await user.type(await screen.findByLabelText("E-mail address"), "ana@example.com");
    await user.type(screen.getByLabelText("Password"), "correct horse battery");
    await user.click(screen.getByRole("button", { name: "Log in" }));

    await user.type(await screen.findByLabelText("Code"), "000000");
    await user.click(screen.getByRole("button", { name: "Log in" }));
    expect(await screen.findByText(/code is wrong/)).toBeInTheDocument();

    await user.clear(screen.getByLabelText("Code"));
    await user.type(screen.getByLabelText("Code"), "123456");
    await user.click(screen.getByRole("button", { name: "Log in" }));
    expect(await screen.findByRole("heading", { name: "Acme Ltd", level: 1 })).toBeInTheDocument();
    expect(router.state.location.pathname).toBe("/w/w-acme");
    expect(calls.find((c) => c.path === "/login/two-factor")!.body).toEqual({ challenge: "mpc_1", code: "000000" });
  });

  it("goes back to the password when the challenge has expired", async () => {
    fakeApi({
      ...loggedOut,
      "POST /login": { body: { two_factor_required: true, challenge: "mpc_1", expires_in: 300 } },
      "POST /login/two-factor": apiError(422, "invalid_challenge"),
    });
    const user = userEvent.setup();
    renderApp("/login");
    await user.type(await screen.findByLabelText("E-mail address"), "ana@example.com");
    await user.type(screen.getByLabelText("Password"), "correct horse battery");
    await user.click(screen.getByRole("button", { name: "Log in" }));
    await user.click(await screen.findByRole("button", { name: /recovery code/ }));
    await user.type(screen.getByLabelText("Recovery code"), "abcde-fghij");
    await user.click(screen.getByRole("button", { name: "Log in" }));
    expect(await screen.findByText(/expired or had too many tries/)).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Log in" })).toBeInTheDocument();
  });

  it("says how long a locked account waits", async () => {
    fakeApi({
      ...loggedOut,
      "POST /login": apiError(429, "too_many_attempts", "x", { "Retry-After": "900" }),
    });
    const user = userEvent.setup();
    renderApp("/login");
    await user.type(await screen.findByLabelText("E-mail address"), "ana@example.com");
    await user.type(screen.getByLabelText("Password"), "x");
    await user.click(screen.getByRole("button", { name: "Log in" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Try again in 15 minutes.");
  });

  it("sends a logged-out visitor of a page to the login, and back after", async () => {
    fakeApi(loggedOut);
    const { router } = renderApp("/w/w-acme/members");
    await screen.findByRole("heading", { name: "Log in" });
    expect(router.state.location.pathname).toBe("/login");
    expect(router.state.location.search).toBe("?next=%2Fw%2Fw-acme%2Fmembers");
  });
});

describe("signing up", () => {
  it("shows a weak password at its field, then the inbox step", async () => {
    let attempt = 0;
    fakeApi({
      ...loggedOut,
      "POST /signup": () =>
        ++attempt === 1
          ? apiError(422, "weak_password", "the password must be 10 to 128 characters")
          : { status: 202, body: { status: "verification_sent" } },
    });
    const user = userEvent.setup();
    renderApp("/signup");
    await user.type(await screen.findByLabelText("E-mail address"), "ana@example.com");
    await user.type(screen.getByLabelText("Password"), "short");
    await user.click(screen.getByRole("button", { name: "Create account" }));
    const field = screen.getByLabelText("Password");
    await waitFor(() => expect(field).toHaveAttribute("aria-invalid", "true"));
    expect(screen.getByText("The password must be 10 to 128 characters.")).toBeInTheDocument();
    await user.type(field, " and longer");
    await user.click(screen.getByRole("button", { name: "Create account" }));
    expect(await screen.findByText("We sent a link to ana@example.com")).toBeInTheDocument();
  });

  it("verifies the address from the link's fragment", async () => {
    const { calls } = fakeApi({
      ...loggedOut,
      "POST /email/verify": { body: { email: "ana@example.com", email_verified: true } },
    });
    window.history.replaceState(null, "", "/verify-email#token=mpt_xyz");
    renderApp("/verify-email");
    expect(await screen.findByText("ana@example.com is verified.")).toBeInTheDocument();
    expect(calls.filter((c) => c.path === "/email/verify")).toHaveLength(1);
    expect(calls.find((c) => c.path === "/email/verify")!.body).toEqual({ token: "mpt_xyz" });
  });
});

describe("members", () => {
  const members = [
    { user_id: "u-owner", email: "olga@example.com", name: "Olga", role: "owner", joined_at: "2026-12-01T00:00:00Z" },
    { user_id: "u-ana", email: "ana@example.com", name: "Ana", role: "viewer", joined_at: "2026-12-02T00:00:00Z" },
    { user_id: "u-ben", email: "ben@example.com", name: "", role: "developer", joined_at: "2026-12-03T00:00:00Z" },
  ];

  it("lets a viewer read and leave, and nothing else", async () => {
    const viewerWs = { ...acme, role: "viewer" };
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ workspaces: [viewerWs] }) },
      "GET /workspaces/w-acme": { body: viewerWs },
      "GET /workspaces/w-acme/members": { body: { members } },
      "DELETE /workspaces/w-acme/members/u-ana": { status: 204 },
    });
    const user = userEvent.setup();
    const { router } = renderApp("/w/w-acme/members");
    await screen.findByText("ben@example.com");
    expect(screen.queryByRole("button", { name: "Remove" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Make owner" })).toBeNull();
    expect(screen.queryByRole("combobox")).toBeNull();
    await user.click(screen.getByRole("button", { name: "Leave workspace" }));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Leave workspace" }));
    await waitFor(() => expect(router.state.location.pathname).not.toBe("/w/w-acme/members"));
    const del = calls.find((c) => c.method === "DELETE")!;
    expect(del.headers["x-csrf-token"]).toBe("csrf-1");
  });

  it("lets an admin change roles and remove members, but not the owner", async () => {
    const adminWs = { ...acme, role: "admin" };
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ workspaces: [adminWs] }) },
      "GET /workspaces/w-acme": { body: adminWs },
      "GET /workspaces/w-acme/members": { body: { members } },
      "PATCH /workspaces/w-acme/members/u-ben": { status: 204 },
      "DELETE /workspaces/w-acme/members/u-ben": apiError(403, "role"),
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/members");
    await screen.findByText("ben@example.com");
    // Olga (owner) and Ana herself have no controls; Ben does.
    expect(screen.getAllByRole("combobox")).toHaveLength(1);
    expect(screen.queryByRole("button", { name: "Make owner" })).toBeNull();
    await user.selectOptions(screen.getByRole("combobox", { name: "Role of ben@example.com" }), "admin");
    await waitFor(() => expect(calls.some((c) => c.method === "PATCH")).toBe(true));
    expect(calls.find((c) => c.method === "PATCH")!.body).toEqual({ role: "admin" });

    await user.click(screen.getByRole("button", { name: "Remove" }));
    const dialog = await screen.findByRole("dialog");
    await user.click(within(dialog).getByRole("button", { name: "Remove member" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("does not allow that");
  });

  it("lets the owner transfer ownership", async () => {
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ user: { ...ana, id: "u-owner" } }) },
      "GET /workspaces/w-acme": { body: acme },
      "GET /workspaces/w-acme/members": { body: { members } },
      "POST /workspaces/w-acme/owner": { status: 204 },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/members");
    await screen.findByText("ben@example.com");
    expect(screen.queryByRole("button", { name: "Leave workspace" })).toBeNull();
    await user.click(screen.getAllByRole("button", { name: "Make owner" })[1]!);
    const dialog = await screen.findByRole("dialog");
    expect(dialog).toHaveTextContent("Make ben@example.com the owner?");
    await user.click(within(dialog).getByRole("button", { name: "Transfer ownership" }));
    await waitFor(() => expect(calls.some((c) => c.path === "/workspaces/w-acme/owner")).toBe(true));
    expect(calls.find((c) => c.path === "/workspaces/w-acme/owner")!.body).toEqual({ user_id: "u-ben" });
  });

  it("says a workspace one is not a member of is not there", async () => {
    fakeApi({
      "GET /me": { body: meBody() },
      "GET /workspaces/w-other/members": apiError(404, "not_found"),
    });
    renderApp("/w/w-other/members");
    expect(await screen.findByRole("heading", { name: "Workspace not found" })).toBeInTheDocument();
  });
});

describe("invitations", () => {
  it("sends one and shows a refusal at the address", async () => {
    let sent = 0;
    const { calls } = fakeApi({
      "GET /me": { body: meBody() },
      "GET /workspaces/w-acme": { body: acme },
      "GET /workspaces/w-acme/invitations": { body: { invitations: [] } },
      "POST /workspaces/w-acme/invitations": () =>
        ++sent === 1
          ? apiError(409, "already_member")
          : { status: 201, body: { id: "i1", email: "ben@example.com", role: "viewer", invited_by: "u-ana", created_at: "2026-12-10T00:00:00Z", expires_at: "2026-12-17T00:00:00Z" } },
    });
    const user = userEvent.setup();
    renderApp("/w/w-acme/invitations");
    expect(await screen.findByText(/Nobody is invited/)).toBeInTheDocument();
    await user.type(screen.getByLabelText("E-mail address"), "ben@example.com");
    await user.selectOptions(screen.getByLabelText("Role"), "viewer");
    await user.click(screen.getByRole("button", { name: "Send invitation" }));
    expect(await screen.findByText(/already a member/)).toBeInTheDocument();
    await user.click(screen.getByRole("button", { name: "Send invitation" }));
    expect(await screen.findByText(/Invitation sent to ben@example.com/)).toBeInTheDocument();
    expect(calls.filter((c) => c.method === "POST")[1]!.body).toEqual({ email: "ben@example.com", role: "viewer" });
  });

  it("is hidden from developers and viewers", async () => {
    const devWs = { ...acme, role: "developer" };
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ workspaces: [devWs] }) },
      "GET /workspaces/w-acme": { body: devWs },
    });
    renderApp("/w/w-acme/invitations");
    expect(await screen.findByText(/Admins and the owner invite people/)).toBeInTheDocument();
    expect(calls.some((c) => c.path.endsWith("/invitations"))).toBe(false);
  });

  it("keeps an invitation opened while logged out, for after the login", async () => {
    fakeApi(loggedOut);
    window.history.replaceState(null, "", "/invitation#token=mpi_abc");
    renderApp("/invitation");
    expect(await screen.findByRole("heading", { name: "You are invited" })).toBeInTheDocument();
    await waitFor(() => expect(pendingInvitation()).toBe("mpi_abc"));
    expect(screen.getByRole("link", { name: "Log in" })).toHaveAttribute("href", "/login?next=/invitation");
  });

  it("accepts it once logged in, and explains an invitation for another address", async () => {
    savePendingInvitation("mpi_abc");
    let attempt = 0;
    fakeApi({
      "GET /me": { body: meBody() },
      "POST /invitations/accept": () =>
        ++attempt === 1 ? apiError(403, "invitation_for_another_address") : { body: acme },
      "GET /workspaces/w-acme": { body: acme },
    });
    const user = userEvent.setup();
    const { router } = renderApp("/");
    await user.click(await screen.findByRole("button", { name: "Accept the invitation" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("different e-mail address");
    expect(screen.getByRole("button", { name: "Log out and use another account" })).toBeInTheDocument();
    expect(pendingInvitation()).toBe("mpi_abc");
    expect(router.state.location.pathname).toBe("/invitation");
  });
});

describe("two-factor setup", () => {
  it("shows the QR code, enables, and shows the recovery codes once", async () => {
    let enabled = false;
    fakeApi({
      "GET /me": () => ({
        body: meBody({
          user: { ...ana, two_factor_enabled: enabled },
          recovery_codes_left: enabled ? 10 : null,
        }),
      }),
      "POST /two-factor/setup": {
        body: { secret: "JBSWY3DPEHPK3PXP", otpauth_uri: "otpauth://totp/msgproxy:ana?secret=JBSWY3DPEHPK3PXP", digits: 6, period: 30 },
      },
      "POST /two-factor/enable": () => {
        enabled = true;
        return { body: { recovery_codes: ["aaaaa-bbbbb", "ccccc-ddddd"] } };
      },
    });
    const user = userEvent.setup();
    renderApp("/account");
    await user.click(await screen.findByRole("button", { name: "Turn on two-factor login" }));
    await user.type(screen.getByLabelText(/Your password/), "correct horse battery");
    await user.click(screen.getByRole("button", { name: "Continue" }));
    expect(await screen.findByText("JBSW Y3DP EHPK 3PXP")).toBeInTheDocument();
    expect(await screen.findByAltText(/QR code/)).toHaveAttribute("src", expect.stringMatching(/^data:image\/png/));
    await user.type(screen.getByLabelText("Code from the app"), "123456");
    await user.click(screen.getByRole("button", { name: "Turn on" }));
    const codes = await screen.findByRole("list", { name: "Recovery codes" });
    expect(within(codes).getAllByRole("listitem").map((li) => li.textContent)).toEqual(["aaaaa-bbbbb", "ccccc-ddddd"]);
    const done = screen.getByRole("button", { name: "Done" });
    expect(done).toBeDisabled();
    await user.click(screen.getByLabelText("I have saved my recovery codes."));
    await user.click(done);
    expect(await screen.findByText(/10 recovery codes left/)).toBeInTheDocument();
    expect(screen.queryByText("aaaaa-bbbbb")).toBeNull();
  });

  it("explains a server without a secret key", async () => {
    fakeApi({
      "GET /me": { body: meBody() },
      "POST /two-factor/setup": apiError(503, "two_factor_unavailable"),
    });
    const user = userEvent.setup();
    renderApp("/account");
    await user.click(await screen.findByRole("button", { name: "Turn on two-factor login" }));
    await user.type(screen.getByLabelText(/Your password/), "pw");
    await user.click(screen.getByRole("button", { name: "Continue" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("not available on this server");
  });
});

describe("a login that ended elsewhere", () => {
  it("sends the person to the login from any page", async () => {
    let live = true;
    fakeApi({
      "GET /me": () => (live ? { body: meBody() } : apiError(401, "not_logged_in")),
      "GET /workspaces/w-acme": () => (live ? { body: acme } : apiError(401, "not_logged_in")),
      "GET /workspaces/w-acme/members": () => {
        live = false;
        return apiError(401, "not_logged_in");
      },
    });
    const { router } = renderApp("/w/w-acme/members");
    await screen.findByRole("heading", { name: "Log in" });
    expect(router.state.location.pathname).toBe("/login");
  });
});

describe("another person logging in on the same browser", () => {
  it("never sees what the previous login loaded", async () => {
    const bob = { ...ana, id: "u-bob", email: "bob@example.com", name: "Bob" };
    let who: "ana" | "bob" | null = "ana";
    fakeApi({
      "GET /me": () =>
        who === "ana"
          ? { body: meBody() }
          : who === "bob"
            ? { body: meBody({ user: bob, csrf_token: "csrf-bob", workspaces: [] }) }
            : apiError(401, "not_logged_in"),
      "GET /workspaces/w-acme": () => (who === "ana" ? { body: acme } : apiError(404, "not_found")),
      "GET /workspaces/w-acme/members": () =>
        who === "ana"
          ? {
              body: {
                members: [
                  { user_id: "u-ana", email: "ana@example.com", name: "Ana", role: "owner", joined_at: acme.created_at },
                  { user_id: "u-zed", email: "secret-zed@example.com", name: "", role: "viewer", joined_at: acme.created_at },
                ],
              },
            }
          : apiError(404, "not_found"),
      "POST /login": () => {
        who = "bob";
        return { body: { user: bob, csrf_token: "csrf-bob" } };
      },
    });
    const user = userEvent.setup();
    const { queryClient, router } = renderApp("/w/w-acme/members");
    expect(await screen.findByText("secret-zed@example.com")).toBeInTheDocument();

    // Ana's login ends (logged out elsewhere); the App notices on its next look at /me.
    who = null;
    await queryClient.invalidateQueries({ queryKey: ["me"] });
    await screen.findByRole("heading", { name: "Log in" });

    // Bob logs in on the same page, and is sent back to where Ana was.
    await user.type(screen.getByLabelText("E-mail address"), "bob@example.com");
    await user.type(screen.getByLabelText("Password"), "correct horse battery");
    await user.click(screen.getByRole("button", { name: "Log in" }));
    await waitFor(() => expect(router.state.location.pathname).toBe("/w/w-acme/members"));
    expect(await screen.findByRole("heading", { name: "Workspace not found" })).toBeInTheDocument();
    expect(screen.queryByText("secret-zed@example.com")).not.toBeInTheDocument();
  });
});
