// A workspace's page, shown only to members with the role it needs.

import type { ComponentType } from "react";
import { Link } from "react-router";
import { atLeast } from "../../api/queries";
import type { Role, Workspace } from "../../api/types";
import { PageHeader } from "../../ui";
import { useCurrentWorkspace } from "./workspaces";

const NEEDS: Record<Role, string> = {
  owner: "the owner",
  admin: "admins and the owner",
  developer: "developers, admins and the owner",
  viewer: "every member",
};

export function Scoped({
  need = "viewer",
  title,
  page: Page,
}: {
  need?: Role;
  /** The page's title, for the refusal. */
  title: string;
  page: ComponentType<{ workspace: Workspace }>;
}) {
  const { workspace, view } = useCurrentWorkspace();
  if (!workspace) return <>{view}</>;
  if (!atLeast(workspace.role, need)) {
    return (
      <>
        <PageHeader title={title} />
        <p className="max-w-[60ch]">
          This page is for {NEEDS[need]} of {workspace.display_name}. Ask an admin if you need it.{" "}
          <Link className="font-semibold text-bottle underline underline-offset-4" to={`/w/${workspace.id}`}>
            Go to the overview
          </Link>
        </p>
      </>
    );
  }
  return <Page workspace={workspace} />;
}

/** A link inside the App, styled as text. */
export const textLink = "font-semibold text-bottle underline underline-offset-4 hover:text-bottle-2";
