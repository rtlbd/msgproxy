import { describe, expect, it } from "vitest";
import { query } from "../../api/client";
import { MESSAGE_STATUSES, type ByStatus } from "../../api/types";
import { compact, grouped, ticks } from "../../ui/chart";
import { relativeTime } from "../../ui";
import { detailText } from "./developer";
import { curlFor, filtersFrom, localToRfc3339 } from "./messages";
import { numberTitle } from "./numbers";

const zero = Object.fromEntries(MESSAGE_STATUSES.map((s) => [s, 0])) as ByStatus;

describe("the chart", () => {
  it("groups the seven statuses into three answers", () => {
    expect(grouped({ ...zero, delivered: 2, read: 3, queued: 1, sending: 1, sent: 4, failed: 1, unknown: 2 })).toEqual({
      delivered: 5,
      on_the_way: 6,
      failed: 3,
    });
  });

  it("picks round ticks that reach the highest day", () => {
    expect(ticks(0)).toEqual([0, 1]);
    expect(ticks(7)).toEqual([0, 2, 4, 6, 8]);
    expect(ticks(130)).toEqual([0, 50, 100, 150]);
    expect(ticks(9500).at(-1)).toBeGreaterThanOrEqual(9500);
    expect(compact(25_000)).toBe("25K");
  });
});

describe("the message log", () => {
  it("reads its filters from the address", () => {
    expect(filtersFrom(new URLSearchParams("status=failed&recipient=%2B880&colour=red"))).toEqual({
      status: "failed",
      recipient: "+880",
    });
    expect(localToRfc3339("")).toBeUndefined();
    expect(localToRfc3339("2026-12-11T10:00")).toMatch(/^2026-12-1\dT\d\d:00:00\.000Z$/);
  });

  it("builds query strings of what is set", () => {
    expect(query({ a: "1", b: undefined, c: "" })).toBe("?a=1");
    expect(query({})).toBe("");
    expect(query({ to: "+880 17" })).toBe("?to=%2B880+17");
  });
});

describe("words", () => {
  it("writes the curl of a test message, quoting what the shell would break on", () => {
    const curl = curlFor("https://api.example.com/", "+8801712345678", "it's here");
    expect(curl).toContain("https://api.example.com/v1/messages");
    expect(curl).toContain(`'{"to":"+8801712345678","text":"it'\\''s here"}'`);
  });

  it("names numbers and audit details plainly", () => {
    expect(numberTitle({ phone: "880170", name: "x" })).toBe("+880170");
    expect(numberTitle({ phone: null, name: null })).toBe("Not linked yet");
    expect(detailText({ name: "Shop", prefix: null, n: 2 })).toBe("name: Shop, n: 2");
    expect(detailText(null)).toBe("");
  });

  it("says times near now in words", () => {
    const now = Date.parse("2026-12-11T10:00:00Z");
    expect(relativeTime("2026-12-11T09:57:00Z", now)).toBe("3 min ago");
    expect(relativeTime("2026-12-11T12:00:00Z", now)).toBe("in 2 h");
    expect(relativeTime(null, now)).toBe("never");
    expect(relativeTime("2026-12-11T09:59:58Z", now)).toBe("just now");
    // 1.6 days rounds to 2: the unit follows the number shown.
    expect(relativeTime("2026-12-09T19:36:00Z", now)).toBe("2 days ago");
    expect(relativeTime("2026-12-10T08:00:00Z", now)).toBe("1 day ago");
  });
});
