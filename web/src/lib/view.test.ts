import { describe, expect, it } from "vitest";

import { chartDomain, coverageNote, endAfter, everyMinute, gapAreas, gapSpans, lastMinuteOf, missingAt, outcome, pageCount, rowsCursor, sameView, sessionSpan, shownIndex, tickIndices, windowEnd } from "./view";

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
  it("offers enough pages for the total, and at least one", () => {
    expect(pageCount(250, 100)).toBe(3);
    expect(pageCount(0, 100)).toBe(1);
  });
});

describe("rowsCursor", () => {
  it("opens the first page for no cursor and for a page number from an older address", () => {
    expect(rowsCursor(null)).toBeNull();
    expect(rowsCursor("3")).toBeNull();
    expect(rowsCursor("eyJiIjpmYWxzZX0")).toBe("eyJiIjpmYWxzZX0");
  });
});

describe("sameView", () => {
  const scope = { feed: "lse-post", day: "2026-01-05", start: "", end: "" };
  it("lets a previous page stand in for the next of the same view", () => {
    expect(sameView(["instruments", scope, { page: 0 }], ["instruments", scope, { page: 1 }], 2)).toBe(true);
  });
  it("never lets a result stand in under a new search", () => {
    const key = (q: string, page: number) => ["instruments", scope, q, { sort: "notional", desc: true, page }];
    expect(sameView(key("", 0), key("exm", 0), 3)).toBe(false);
    expect(sameView(key("exm", 0), key("exm", 1), 3)).toBe(true);
  });
  it("never lets a result stand in under a new feed, day or window", () => {
    for (const change of [{ feed: "lse-pre" }, { day: "2026-01-06" }, { start: "10:00" }]) {
      expect(sameView(["instruments", scope, { page: 0 }], ["instruments", { ...scope, ...change }, { page: 0 }], 2)).toBe(false);
    }
    expect(sameView(undefined, ["instruments", scope], 2)).toBe(false);
  });
});

describe("the end-time input", () => {
  it("has no inclusive minute at the start of the day and preserves the exclusive end", () => {
    expect(lastMinuteOf("00:00")).toBe("");
    expect(endAfter(lastMinuteOf("00:00"))).toBe("00:00");
    expect(endAfter("00:00")).toBe("00:01");
  });
  it("shows the end of the day as 23:59, a time the input can hold, and sends 24:00", () => {
    expect(lastMinuteOf("24:00")).toBe("23:59");
    expect(endAfter("23:59")).toBe("24:00");
  });
  it("shows the last minute inside the window and sends the minute after it", () => {
    expect(lastMinuteOf("10:15")).toBe("10:14");
    expect(endAfter(lastMinuteOf("10:15"))).toBe("10:15");
  });
});

describe("outcome", () => {
  it("shows a request's error even over an earlier result", () => {
    expect(outcome({ isError: true, error: new Error("422 offset too deep"), data: { rows: [] }, isPlaceholderData: false })).toEqual({
      state: "error",
      message: "422 offset too deep",
    });
  });
  it("shows loading until there is data, then the data", () => {
    expect(outcome({ isError: false, error: null, data: undefined, isPlaceholderData: false })).toEqual({ state: "loading" });
    expect(outcome({ isError: false, error: null, data: 1, isPlaceholderData: false })).toEqual({ state: "ready", data: 1, refreshing: false });
  });
  it("marks an earlier answer standing in for the next as refreshing", () => {
    expect(outcome({ isError: false, error: null, data: 1, isPlaceholderData: true })).toEqual({ state: "ready", data: 1, refreshing: true });
  });
});

describe("tickIndices", () => {
  it("labels each point of a short series once", () => {
    expect(tickIndices(1)).toEqual([0]);
    expect(tickIndices(2)).toEqual([0, 1]);
    expect(tickIndices(3)).toEqual([0, 1, 2]);
  });
  it("labels the ends and two points between of a longer one", () => {
    expect(tickIndices(10)).toEqual([0, 3, 6, 9]);
    expect(tickIndices(0)).toEqual([]);
  });
});

describe("gaps", () => {
  const spans = gapSpans("2026-01-05", [
    { from: "10:02:00", to: "10:03:00" },
    { from: "10:06:00", to: "10:06:00" },
  ]);

  it("reads the API's gaps as minutes of the day, in UTC", () => {
    expect(spans).toEqual([
      { from: at("2026-01-05T10:02:00Z"), to: at("2026-01-05T10:03:00Z") },
      { from: at("2026-01-05T10:06:00Z"), to: at("2026-01-05T10:06:00Z") },
    ]);
  });

  it("shades each missing minute half a minute either side, so a single one shows", () => {
    expect(gapAreas(spans, at("2026-01-05T10:00:00Z"), at("2026-01-05T10:10:00Z"))).toEqual([
      { x1: at("2026-01-05T10:01:30Z"), x2: at("2026-01-05T10:03:30Z") },
      { x1: at("2026-01-05T10:05:30Z"), x2: at("2026-01-05T10:06:30Z") },
    ]);
  });

  it("cuts gaps to the chart's span and leaves out those outside it", () => {
    expect(gapAreas(spans, at("2026-01-05T10:03:00Z"), at("2026-01-05T10:05:00Z"))).toEqual([
      { x1: at("2026-01-05T10:03:00Z"), x2: at("2026-01-05T10:03:30Z") },
    ]);
    expect(gapAreas(spans, at("2026-01-05T11:00:00Z"), at("2026-01-05T12:00:00Z"))).toEqual([]);
  });

  it("gives a chart of one minute an area with width", () => {
    const t = at("2026-01-05T10:06:00Z");
    expect(gapAreas(spans, t, t)).toEqual([{ x1: t - 30, x2: t + 30 }]);
    expect(chartDomain(t, t)).toEqual([t - 30, t + 30]);
    expect(chartDomain(t, t + 60)).toEqual([t, t + 60]);
  });

  it("knows which minutes had no file", () => {
    expect(missingAt(spans, at("2026-01-05T10:03:00Z"))).toBe(true);
    expect(missingAt(spans, at("2026-01-05T10:04:00Z"))).toBe(false);
    expect(missingAt([], at("2026-01-05T10:03:00Z"))).toBe(false);
  });
});

describe("coverageNote", () => {
  it("says how many minutes are missing, and empty ones when there are any", () => {
    expect(coverageNote({ expected: 600, empty: 0, missing: 3 })).toBe("3 minutes missing");
    expect(coverageNote({ expected: 600, empty: 1, missing: 1 })).toBe("1 minute missing · 1 minute empty");
    expect(coverageNote({ expected: 1440, empty: 0, missing: 1200 })).toBe("1,200 minutes missing");
  });
  it("says so when nothing is missing, and nothing for a day without files", () => {
    expect(coverageNote({ expected: 600, empty: 2, missing: 0 })).toBe("no minutes missing · 2 minutes empty");
    expect(coverageNote({ expected: 0, empty: 0, missing: 0 })).toBe("");
  });
});

describe("sessionSpan", () => {
  const session = { first: "08:00:00", last: "16:30:00" };
  it("is the session for the whole day, and the window cut to it otherwise", () => {
    expect(sessionSpan("2026-01-05", "", "", session)).toEqual({ from: at("2026-01-05T08:00:00Z"), to: at("2026-01-05T16:30:00Z") });
    expect(sessionSpan("2026-01-05", "07:00", "09:00", session)).toEqual({ from: at("2026-01-05T08:00:00Z"), to: at("2026-01-05T08:59:00Z") });
    expect(sessionSpan("2026-01-05", "16:00", "24:00", session)).toEqual({ from: at("2026-01-05T16:00:00Z"), to: at("2026-01-05T16:30:00Z") });
  });
  it("is nothing outside the session or without one", () => {
    expect(sessionSpan("2026-01-05", "17:00", "18:00", session)).toBeNull();
    expect(sessionSpan("2026-01-05", "", "", { first: null, last: null })).toBeNull();
  });
});

describe("everyMinute", () => {
  const p = (hhmm: string, v: number) => ({ t: at(`2026-01-05T${hhmm}:00Z`), v });
  it("covers the span where no point falls, and keeps points outside it", () => {
    const span = { from: p("10:00", 0).t, to: p("10:02", 0).t };
    expect(everyMinute([p("10:01", 4), p("10:03", 2)], span)).toEqual([p("10:00", 0), p("10:01", 4), p("10:02", 0), p("10:03", 2)]);
    expect(everyMinute([], span)).toEqual([p("10:00", 0), p("10:01", 0), p("10:02", 0)]);
    expect(everyMinute([], null)).toEqual([]);
  });
});
