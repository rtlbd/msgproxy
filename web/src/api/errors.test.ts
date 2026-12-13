import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";
import { ApiError } from "./client";
import { KNOWN_ERROR_CODES, errorMessage, formatWait } from "./errors";

describe("errorMessage", () => {
  it("has a message for every error code docs/app-api.md documents", () => {
    const doc = readFileSync(resolve(__dirname, "../../../docs/app-api.md"), "utf8");
    const documented = new Set([...doc.matchAll(/`\d{3} ([a-z_]+)`/g)].map((m) => m[1]!));
    expect(documented.size).toBeGreaterThan(20);
    const missing = [...documented].filter((c) => !KNOWN_ERROR_CODES.includes(c));
    expect(missing).toEqual([]);
  });

  it("says how long to wait after too many attempts", () => {
    expect(errorMessage(new ApiError(429, "too_many_attempts", "x", 42))).toBe(
      "Too many attempts. Try again in 42 seconds.",
    );
    expect(errorMessage(new ApiError(429, "too_many_attempts", "x", 600))).toBe(
      "Too many attempts. Try again in 10 minutes.",
    );
    expect(errorMessage(new ApiError(429, "too_many_attempts", "x"))).toMatch(/Wait a little/);
  });

  it("prefers the API's own words where they are more precise", () => {
    expect(errorMessage(new ApiError(422, "weak_password", "the password must not be the e-mail address"))).toBe(
      "The password must not be the e-mail address.",
    );
    expect(errorMessage(new ApiError(422, "invalid_code", "the code is wrong"))).toMatch(/newest code/);
  });

  it("falls back to the API's message for codes it does not know", () => {
    expect(errorMessage(new ApiError(418, "teapot", "short and stout"))).toBe("Short and stout");
    expect(errorMessage(new Error("boom"))).toBe("boom");
  });

  it("formats waits", () => {
    expect(formatWait(1)).toBe("1 second");
    expect(formatWait(61)).toBe("2 minutes");
    expect(formatWait(60)).toBe("1 minute");
  });
});
