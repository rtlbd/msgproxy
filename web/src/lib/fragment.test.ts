import { beforeEach, describe, expect, it } from "vitest";
import {
  clearPendingInvitation,
  pendingInvitation,
  readFragmentToken,
  safeNext,
  savePendingInvitation,
} from "./fragment";

describe("readFragmentToken", () => {
  beforeEach(() => window.history.replaceState(null, "", "/"));

  it("reads the token after # and removes it from the address bar", () => {
    window.history.replaceState(null, "", "/verify-email?x=1#token=mpt_abc");
    expect(readFragmentToken()).toBe("mpt_abc");
    expect(window.location.hash).toBe("");
    expect(window.location.search).toBe("?x=1");
    // A second render of the same page still has it.
    expect(readFragmentToken()).toBe("mpt_abc");
  });

  it("finds nothing without a token", () => {
    window.history.replaceState(null, "", "/reset-password#other=1");
    expect(readFragmentToken()).toBeNull();
  });
});

describe("safeNext", () => {
  it("accepts paths of the App only", () => {
    expect(safeNext("/w/1/members")).toBe("/w/1/members");
    expect(safeNext("//evil.example")).toBeNull();
    expect(safeNext("/\\evil.example")).toBeNull();
    expect(safeNext("https://evil.example")).toBeNull();
    expect(safeNext(null)).toBeNull();
  });
});

describe("pending invitation", () => {
  beforeEach(() => clearPendingInvitation());

  it("is kept for 7 days", () => {
    savePendingInvitation("mpi_1", 1_000);
    expect(pendingInvitation(1_000 + 6 * 86_400_000)).toBe("mpi_1");
    expect(pendingInvitation(1_000 + 8 * 86_400_000)).toBeNull();
    expect(pendingInvitation(1_000)).toBeNull();
  });
});
