import { describe, expect, it } from "vitest";

import { pageCount, sameView, shownIndex, windowEnd } from "./view";

const at = (iso: string) => Date.parse(iso) / 1000;

describe("windowEnd", () => {
  it("ends a window through the last minute of the day at 24:00", () => {
    expect(windowEnd(at("2026-01-05T23:59:00Z"))).toBe("24:00");
  });
  it("ends any other window a minute after its last minute", () => {
    expect(windowEnd(at("2026-01-05T10:14:00Z"))).toBe("10:15");
  });
});

describe("shownIndex", () => {
  it("falls back to the last point when the data shrank under the pointer", () => {
    expect(shownIndex(110, 11)).toBe(10);
  });
  it("keeps the point under the pointer while it exists", () => {
    expect(shownIndex(3, 11)).toBe(3);
    expect(shownIndex(null, 11)).toBe(10);
  });
});

describe("pageCount", () => {
  it("offers no page past the offset the API accepts", () => {
    // 50,000 rows by 200: the API takes offsets up to 20,000, so pages 0 to 100.
    expect(pageCount(50_000, 200, 20_000)).toBe(101);
  });
  it("offers every page when there is no limit, and one page when there is nothing", () => {
    expect(pageCount(250, 100)).toBe(3);
    expect(pageCount(0, 100)).toBe(1);
  });
});

describe("sameView", () => {
  const scope = { feed: "lse-post", day: "2026-01-05", start: "", end: "" };
  it("lets a previous page stand in for the next of the same view", () => {
    expect(sameView(["instruments", scope, { page: 0 }], ["instruments", scope, { page: 1 }], 2)).toBe(true);
  });
  it("never lets a result stand in under a new feed, day or window", () => {
    for (const change of [{ feed: "lse-pre" }, { day: "2026-01-06" }, { start: "10:00" }]) {
      expect(sameView(["instruments", scope, { page: 0 }], ["instruments", { ...scope, ...change }, { page: 0 }], 2)).toBe(false);
    }
    expect(sameView(undefined, ["instruments", scope], 2)).toBe(false);
  });
});
