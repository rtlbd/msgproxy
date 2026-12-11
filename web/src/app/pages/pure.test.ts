import { describe, expect, it } from "vitest";
import { atLeast } from "../../api/queries";
import { groupSecret } from "./account";
import { isSlug, slugify } from "./workspaces";

describe("slugify", () => {
  it("suggests a short name the API accepts", () => {
    expect(slugify("Acme Ltd.")).toBe("acme-ltd");
    expect(slugify("  Café Ñandú  ")).toBe("cafe-nandu");
    expect(slugify("--Dhaka / Chattogram--")).toBe("dhaka-chattogram");
    expect(slugify("x".repeat(80))).toHaveLength(63);
    expect(isSlug(slugify("Acme Ltd."))).toBe(true);
  });

  it("checks the API's rule", () => {
    expect(isSlug("acme-ltd")).toBe(true);
    expect(isSlug("1acme")).toBe(true);
    expect(isSlug("-acme")).toBe(false);
    expect(isSlug("Acme")).toBe(false);
    expect(isSlug("")).toBe(false);
    expect(isSlug("a".repeat(64))).toBe(false);
  });
});

describe("roles", () => {
  it("ranks owner > admin > developer > viewer", () => {
    expect(atLeast("owner", "admin")).toBe(true);
    expect(atLeast("admin", "admin")).toBe(true);
    expect(atLeast("developer", "admin")).toBe(false);
    expect(atLeast("viewer", "developer")).toBe(false);
  });
});

describe("groupSecret", () => {
  it("groups the key in fours for typing", () => {
    expect(groupSecret("JBSWY3DPEHPK3PXP")).toBe("JBSW Y3DP EHPK 3PXP");
    expect(groupSecret("ABCDE")).toBe("ABCD E");
  });
});
