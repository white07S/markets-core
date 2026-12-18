import { QueryClient, QueryObserver } from "@tanstack/react-query";
import { describe, expect, it } from "vitest";

import { coverageQuery, edition, instrumentsQuery, summaryQuery, type Day, type Scope, type Summary } from "./api";
import { outcome } from "./view";

const DAY: Day = { day: "2026-01-05", files: 480, aggregated: 480, rows: 1000, first: "08:00:00", last: "16:00:00" };
const BACKFILLED: Day = { ...DAY, files: 481, aggregated: 481, first: "07:59:00" };
const summary = (rows: number): Summary => ({ rows, instruments: 1, first: null, last: null, activity: [], columns: [] });
const scope = (day: Day, start = ""): Scope => ({ feed: "lse-post", day: day.day, edition: edition(day), start, end: "" });

/** A client whose queries never reach the network: each answer is what the test puts in. */
const client = () => new QueryClient({ defaultOptions: { queries: { retry: false, enabled: false } } });

describe("the keys of a day's queries", () => {
  it("change when /feeds reports another file count or session for the day", () => {
    const before = summaryQuery(scope(DAY)).queryKey;
    expect(summaryQuery(scope({ ...DAY, files: 481 })).queryKey).not.toEqual(before);
    expect(summaryQuery(scope({ ...DAY, first: "07:59:00" })).queryKey).not.toEqual(before);
    expect(summaryQuery(scope({ ...DAY, last: "16:01:00" })).queryKey).not.toEqual(before);
    expect(summaryQuery(scope({ ...DAY })).queryKey).toEqual(before);

    const page = { q: "", sort: "notional", desc: true, page: 0 };
    expect(instrumentsQuery(scope(BACKFILLED), page).queryKey).not.toEqual(instrumentsQuery(scope(DAY), page).queryKey);
    expect(coverageQuery("lse-post", BACKFILLED).queryKey).not.toEqual(coverageQuery("lse-post", DAY).queryKey);
  });

  it("change again once the aggregates cover a file /feeds already counted", () => {
    // /feeds can list a backfilled file before the collector has refreshed the aggregates over
    // it: the totals read then are the old ones, and must not stay under the final key.
    const counted = { ...DAY, files: 481 };
    const covered = { ...counted, aggregated: 481 };
    expect(summaryQuery(scope(covered)).queryKey).not.toEqual(summaryQuery(scope(counted)).queryKey);
    const page = { q: "", sort: "notional", desc: true, page: 0 };
    expect(instrumentsQuery(scope(covered), page).queryKey).not.toEqual(instrumentsQuery(scope(counted), page).queryKey);
  });
});

describe("after a backfill", () => {
  it("shows the earlier summary while the new one loads, marked as a placeholder", () => {
    const c = client();
    c.setQueryData(summaryQuery(scope(DAY)).queryKey, summary(10));
    const observer = new QueryObserver(c, summaryQuery(scope(DAY)));
    const unsubscribe = observer.subscribe(() => {});
    observer.setOptions(summaryQuery(scope(BACKFILLED)));
    const shown = observer.getCurrentResult();
    expect(shown.data).toEqual(summary(10));
    expect(shown.isPlaceholderData).toBe(true);

    c.setQueryData(summaryQuery(scope(BACKFILLED)).queryKey, summary(12));
    expect(observer.getCurrentResult().data).toEqual(summary(12));
    expect(observer.getCurrentResult().isPlaceholderData).toBe(false);
    unsubscribe();
  });

  it("never lets another window's summary stand in", () => {
    const c = client();
    c.setQueryData(summaryQuery(scope(DAY)).queryKey, summary(10));
    const observer = new QueryObserver(c, summaryQuery(scope(DAY)));
    const unsubscribe = observer.subscribe(() => {});
    observer.setOptions(summaryQuery(scope(BACKFILLED, "10:00")));
    expect(observer.getCurrentResult().data).toBeUndefined();
    unsubscribe();
  });

  it("keeps the day's coverage visible as refreshing, not as checking", () => {
    const c = client();
    const coverage = { first: "08:00:00", last: "16:00:00", expected: 481, seen: 470, empty: 0, missing: 11, gaps: [] };
    c.setQueryData(coverageQuery("lse-post", DAY).queryKey, coverage);
    const observer = new QueryObserver(c, coverageQuery("lse-post", DAY));
    const unsubscribe = observer.subscribe(() => {});
    expect(outcome(observer.getCurrentResult())).toEqual({ state: "ready", data: coverage, refreshing: false });

    observer.setOptions(coverageQuery("lse-post", BACKFILLED));
    expect(outcome(observer.getCurrentResult())).toEqual({ state: "ready", data: coverage, refreshing: true });

    observer.setOptions(coverageQuery("lse-post", { ...DAY, day: "2026-01-06" }));
    expect(outcome(observer.getCurrentResult())).toEqual({ state: "loading" });
    unsubscribe();
  });
});
