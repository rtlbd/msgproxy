// The Data page (retention, exports, deleting a workspace), the banner of a workspace being
// deleted, and deleting one's account, against a fake /app/v1.

import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { DataExport, DataPage } from "../api/types";
import { acme, ana, apiError, fakeApi, meBody } from "../test/http";
import { renderApp } from "../test/render";
import { downloadable, formatBytes, retentionText } from "./pages/data";

beforeEach(() => localStorage.clear());
afterEach(() => vi.unstubAllGlobals());

const HOUR = 3_600_000;

function exported(overrides: Partial<DataExport> = {}): DataExport {
  return {
    id: "x-1",
    status: "ready",
    requested_by: "ana@example.com",
    created_at: "2026-12-11T09:00:00Z",
    started_at: "2026-12-11T09:00:01Z",
    finished_at: "2026-12-11T09:00:05Z",
    expires_at: new Date(Date.now() + 20 * HOUR).toISOString(),
    size_bytes: 2048,
    counts: { messages: 1200, events: 3400, audit: 12, truncated: false },
    attempts: 1,
    error: null,
    downloads: 0,
    ...overrides,
  };
}

function data(overrides: Partial<DataPage> = {}): DataPage {
  return {
    workspace: { id: acme.id, name: acme.name, status: "active" },
    retention_days: 90,
    exports: [],
    export_link_hours: 24,
    deletion: null,
    deletion_grace_days: 7,
    role: "owner",
    ...overrides,
  };
}

const deletion = {
  tenant_id: acme.id,
  requested_at: "2026-12-11T09:00:00Z",
  requested_by: { type: "user", id: "u-ana", name: "ana@example.com" },
  purge_at: "2026-12-18T09:00:00Z",
  purging: false,
  status_before: "active" as const,
};

describe("the data page's pure logic", () => {
  it("writes sizes, retention and whether an export can be downloaded", () => {
    expect(formatBytes(null)).toBe("—");
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(1536)).toBe("1.5 KB");
    expect(formatBytes(50 * 1024 * 1024)).toBe("50 MB");
    expect(retentionText(null)).toMatch(/as long as the workspace exists/);
    expect(retentionText(1)).toMatch(/cleared 1 day after/);
    expect(retentionText(90)).toMatch(/cleared 90 days after/);
    const now = Date.UTC(2026, 11, 11, 12);
    expect(downloadable(exported({ expires_at: new Date(now + HOUR).toISOString() }), now)).toBe(true);
    expect(downloadable(exported({ expires_at: new Date(now - HOUR).toISOString() }), now)).toBe(false);
    expect(downloadable(exported({ status: "running", expires_at: null }), now)).toBe(false);
  });
});

describe("the data page", () => {
  it("shows the retention and asks for an export, which the owner downloads", async () => {
    let page = data({ exports: [exported({ id: "x-old", status: "expired", expires_at: "2026-12-01T00:00:00Z" })] });
    const { calls } = fakeApi({
      "GET /me": { body: meBody() },
      [`GET /workspaces/${acme.id}`]: { body: acme },
      [`GET /workspaces/${acme.id}/data`]: () => ({ body: page }),
      [`POST /workspaces/${acme.id}/exports`]: () => {
        page = data({ exports: [exported({ id: "x-new" }), ...page.exports] });
        return { status: 202, body: exported({ id: "x-new", status: "queued", expires_at: null }) };
      },
    });
    renderApp(`/w/${acme.id}/data`);
    expect(await screen.findByText(/cleared 90 days after/)).toBeInTheDocument();
    expect(screen.queryByRole("link", { name: "Download" })).not.toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: "Export the data" }));
    const link = await screen.findByRole("link", { name: "Download" });
    expect(link).toHaveAttribute("href", `/app/v1/workspaces/${acme.id}/exports/x-new/download`);
    expect(within(link.closest("tr")!).getByText(/1,200 messages/)).toBeInTheDocument();
    const post = calls.find((c) => c.method === "POST")!;
    expect(post.headers["x-csrf-token"]).toBe("csrf-1");
  });

  it("is for admins: they download but neither export nor delete", async () => {
    const admin = { ...acme, role: "admin" as const };
    fakeApi({
      "GET /me": { body: meBody({ workspaces: [admin] }) },
      [`GET /workspaces/${acme.id}`]: { body: admin },
      [`GET /workspaces/${acme.id}/data`]: { body: data({ role: "admin", exports: [exported()] }) },
    });
    renderApp(`/w/${acme.id}/data`);
    expect(await screen.findByRole("link", { name: "Download" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Export the data" })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Delete this workspace" })).not.toBeInTheDocument();
    expect(screen.getByText(/Only the owner can ask for an export/)).toBeInTheDocument();
  });

  it("is not for developers", async () => {
    const developer = { ...acme, role: "developer" as const };
    fakeApi({
      "GET /me": { body: meBody({ workspaces: [developer] }) },
      [`GET /workspaces/${acme.id}`]: { body: developer },
    });
    renderApp(`/w/${acme.id}/data`);
    expect(await screen.findByText(/This page is for admins and the owner/)).toBeInTheDocument();
  });

  it("deletes the workspace only once its short name is typed, and keeps it on request", async () => {
    let page = data();
    let me = meBody();
    const { calls } = fakeApi({
      "GET /me": () => ({ body: me }),
      [`GET /workspaces/${acme.id}`]: () => ({ body: me.workspaces[0] }),
      [`GET /workspaces/${acme.id}/data`]: () => ({ body: page }),
      [`POST /workspaces/${acme.id}/deletion`]: (req) => {
        if ((req.body as { confirm: string }).confirm !== "acme") return apiError(422, "confirmation");
        page = data({ deletion, workspace: { ...page.workspace, status: "deleting" } });
        me = meBody({ workspaces: [{ ...acme, status: "deleting", purge_at: deletion.purge_at }] });
        return { status: 202, body: { deletion, numbers_deleted: 1, numbers_unassigned: 1 } };
      },
      [`DELETE /workspaces/${acme.id}/deletion`]: () => {
        page = data();
        me = meBody();
        return { body: { status: "active" } };
      },
    });
    renderApp(`/w/${acme.id}/data`);
    const button = await screen.findByRole("button", { name: "Delete Acme Ltd" });
    expect(button).toBeDisabled();
    await userEvent.type(screen.getByLabelText("Type acme to confirm"), "acme-ltd");
    expect(button).toBeDisabled();
    await userEvent.clear(screen.getByLabelText("Type acme to confirm"));
    await userEvent.type(screen.getByLabelText("Type acme to confirm"), "acme");
    await userEvent.click(button);

    expect(await screen.findByRole("heading", { name: /Its data goes on/ })).toBeInTheDocument();
    expect(calls.find((c) => c.method === "POST")!.body).toEqual({ confirm: "acme" });
    // Every page of the workspace says so.
    expect(await screen.findByText(/Acme Ltd is being deleted on/)).toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Delete this workspace" })).not.toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: "Keep the workspace" }));
    expect(await screen.findByRole("heading", { name: "Delete this workspace" })).toBeInTheDocument();
    await waitFor(() => expect(screen.queryByText(/Acme Ltd is being deleted on/)).not.toBeInTheDocument());
    expect(calls.some((c) => c.method === "DELETE")).toBe(true);
  });

  it("says a deletion can no longer be cancelled once its data is going", async () => {
    const deleting = { ...acme, status: "deleting" as const, purge_at: deletion.purge_at };
    fakeApi({
      "GET /me": { body: meBody({ workspaces: [deleting] }) },
      [`GET /workspaces/${acme.id}`]: { body: deleting },
      [`GET /workspaces/${acme.id}/data`]: { body: data({ deletion: { ...deletion, purging: true } }) },
    });
    renderApp(`/w/${acme.id}/data`);
    expect(await screen.findByRole("heading", { name: "Its data is being deleted now" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Keep the workspace" })).not.toBeInTheDocument();
  });
});

describe("deleting one's account", () => {
  it("is offered only once the person owns no workspace", async () => {
    fakeApi({ "GET /me": { body: meBody() } });
    renderApp("/account");
    const panel = (await screen.findByRole("heading", { name: "Delete your account" })).closest("section")!;
    expect(within(panel).getByRole("link", { name: "Acme Ltd" })).toHaveAttribute("href", `/w/${acme.id}/members`);
    expect(within(panel).queryByRole("button", { name: "Delete my account" })).not.toBeInTheDocument();
  });

  it("needs the e-mail address and the password, then logs out", async () => {
    const member = { ...acme, role: "developer" as const };
    const { calls } = fakeApi({
      "GET /me": { body: meBody({ workspaces: [member] }) },
      "POST /me/delete": (req) =>
        (req.body as { password: string }).password === "right-password"
          ? { status: 204 }
          : apiError(403, "wrong_password"),
    });
    const { router } = renderApp("/account");
    const panel = (await screen.findByRole("heading", { name: "Delete your account" })).closest("section")!;
    const button = within(panel).getByRole("button", { name: "Delete my account" });
    await userEvent.type(within(panel).getByLabelText(`Type ${ana.email} to confirm`), ana.email);
    await userEvent.type(within(panel).getByLabelText("Your password"), "wrong");
    await userEvent.click(button);
    expect(await within(panel).findByText(/current password is not right/)).toBeInTheDocument();
    await userEvent.clear(within(panel).getByLabelText("Your password"));
    await userEvent.type(within(panel).getByLabelText("Your password"), "right-password");
    await userEvent.click(button);
    await waitFor(() => expect(router.state.location.pathname).toBe("/login"));
    expect(calls.filter((c) => c.path === "/me/delete").at(-1)!.body).toEqual({
      confirm: ana.email,
      password: "right-password",
    });
  });
});
