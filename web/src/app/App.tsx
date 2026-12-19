import { useState } from "react";
import { QueryClientProvider, type QueryClient } from "@tanstack/react-query";
import { Link, Outlet, RouterProvider, createBrowserRouter, type RouteObject } from "react-router";
import { AuthLayout } from "./AuthLayout";
import { RequireLogin } from "./Shell";
import { AccountPage } from "./pages/account";
import { ApiDocsPage } from "./pages/apidocs";
import {
  ForgotPasswordPage,
  LoginPage,
  ResetPasswordPage,
  SignupPage,
  VerifyEmailPage,
} from "./pages/auth";
import { BillingPage, PricingPage } from "./pages/billing";
import { PrivacyPage, TermsPage } from "./pages/legal";
import { DataPage } from "./pages/data";
import { ApiKeysPage, AuditPage, UsagePage, WebhookPage } from "./pages/developer";
import { InvitationPage } from "./pages/invitation";
import { InboundPage, MessagePage, MessagesPage, SendPage } from "./pages/messages";
import { NumbersPage } from "./pages/numbers";
import { OverviewPage } from "./pages/overview";
import {
  HomePage,
  InvitationsPage,
  MembersPage,
  NewWorkspacePage,
  WorkspacePage,
} from "./pages/workspaces";

function NotFound() {
  return (
    <AuthLayout title="Page not found">
      <p>
        There is nothing at this address.{" "}
        <Link className="font-semibold text-bottle underline underline-offset-4" to="/">
          Go to the dashboard
        </Link>
      </p>
    </AuthLayout>
  );
}

// The paths of the e-mailed links are fixed by msgproxy: /verify-email, /reset-password and
// /invitation, each with #token=… (docs/app-api.md).
export const routes: RouteObject[] = [
  {
    element: <Outlet />,
    children: [
      { path: "/signup", element: <SignupPage /> },
      { path: "/login", element: <LoginPage /> },
      { path: "/verify-email", element: <VerifyEmailPage /> },
      { path: "/forgot-password", element: <ForgotPasswordPage /> },
      { path: "/reset-password", element: <ResetPasswordPage /> },
      { path: "/invitation", element: <InvitationPage /> },
      { path: "/pricing", element: <PricingPage /> },
      { path: "/privacy", element: <PrivacyPage /> },
      { path: "/terms", element: <TermsPage /> },
      {
        element: <RequireLogin />,
        children: [
          { path: "/", element: <HomePage /> },
          { path: "/account", element: <AccountPage /> },
          { path: "/workspaces/new", element: <NewWorkspacePage /> },
          { path: "/w/:workspaceId", element: <OverviewPage /> },
          { path: "/w/:workspaceId/numbers", element: <NumbersPage /> },
          { path: "/w/:workspaceId/messages", element: <MessagesPage /> },
          { path: "/w/:workspaceId/messages/:messageId", element: <MessagePage /> },
          { path: "/w/:workspaceId/inbound", element: <InboundPage /> },
          { path: "/w/:workspaceId/send", element: <SendPage /> },
          { path: "/w/:workspaceId/keys", element: <ApiKeysPage /> },
          { path: "/w/:workspaceId/api", element: <ApiDocsPage /> },
          { path: "/w/:workspaceId/webhook", element: <WebhookPage /> },
          { path: "/w/:workspaceId/usage", element: <UsagePage /> },
          { path: "/w/:workspaceId/audit", element: <AuditPage /> },
          { path: "/w/:workspaceId/settings", element: <WorkspacePage /> },
          { path: "/w/:workspaceId/members", element: <MembersPage /> },
          { path: "/w/:workspaceId/invitations", element: <InvitationsPage /> },
          { path: "/w/:workspaceId/billing", element: <BillingPage /> },
          { path: "/w/:workspaceId/data", element: <DataPage /> },
        ],
      },
      { path: "*", element: <NotFound /> },
    ],
  },
];

export function App({ queryClient }: { queryClient: QueryClient }) {
  const [router] = useState(() => createBrowserRouter(routes));
  return (
    <QueryClientProvider client={queryClient}>
      <RouterProvider router={router} />
    </QueryClientProvider>
  );
}
