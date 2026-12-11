// The shapes of /app/v1 (docs/app-api.md).

export type Role = "owner" | "admin" | "developer" | "viewer";

export interface User {
  id: string;
  email: string;
  name: string;
  email_verified: boolean;
  two_factor_enabled: boolean;
}

export interface Workspace {
  id: string;
  /** The slug: the tenant's name in the CLI. */
  name: string;
  display_name: string;
  plan: string;
  /** The caller's role in it. */
  role: Role;
  created_at: string;
}

export interface Me {
  user: User;
  csrf_token: string;
  /** Present while two-factor login is on. */
  recovery_codes_left: number | null;
  workspaces: Workspace[];
}

export interface Member {
  user_id: string;
  email: string;
  name: string;
  role: Role;
  joined_at: string;
}

export interface Invitation {
  id: string;
  email: string;
  role: Exclude<Role, "owner">;
  invited_by: string | null;
  created_at: string;
  expires_at: string;
}

export type LoginResult =
  | { kind: "logged_in"; user: User; csrf_token: string }
  | { kind: "two_factor"; challenge: string; expires_in: number };

export interface TwoFactorSetup {
  secret: string;
  otpauth_uri: string;
  digits: number;
  period: number;
}
