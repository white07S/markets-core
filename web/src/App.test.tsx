import { QueryClient, QueryClientProvider, QueryObserver } from "@tanstack/react-query";
import { renderToString } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { describe, expect, it } from "vitest";

import { App } from "./App";
import { coverageQuery, edition, summaryQuery, wholeDayQuery, type Coverage, type Feed, type Summary, type WholeDay } from "./lib/api";

const DAY = "2026-01-05";
const FEEDS: Feed[] = [
  {
    id: "lse-post",
    title: "LSE Post-Trade Documents",
    kind: "post",
    venue: "LSE",
    region: "UK",
    days: [{ day: DAY, files: 488, aggregated: 488, rows: 1000, first: "08:00:00", last: "16:30:00" }],
  },
];
const SUMMARY: Summary = {
  rows: 10,
  instruments: 1,
  first: null,
  last: null,
  activity: [{ t: `${DAY}T10:00:00Z`, n: 10 }],
  columns: [],
};
const COVERAGE: Coverage = {
  first: "08:00:00",
  last: "16:30:00",
  expected: 511,
  seen: 486,
  empty: 2,
  missing: 23,
  gaps: [{ from: "10:12:00", to: "10:14:00" }],
};

// A query's key holds the feed, day and window, then what /feeds says the day held (lib/api.ts).
const scope = { feed: "lse-post", day: DAY, start: "", end: "" };
const held = edition(FEEDS[0].days[0]);

/** The explorer's text for one feed's day, with what the query cache holds set by `fill`. */
function render(fill: (client: QueryClient) => void, params = "", client = new QueryClient()) {
  client.setQueryData(["feeds"], FEEDS);
  // The day's first request answered (it fills nothing here: each test sets what it needs).
  client.setQueryData(wholeDayQuery(client, "lse-post", FEEDS[0].days[0]).queryKey, {} as WholeDay);
  client.setQueryData(summaryQuery({ ...scope, edition: held }).queryKey, SUMMARY);
  fill(client);
  return renderToString(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/?feed=lse-post&day=${DAY}${params}`]}>
        <App />
      </MemoryRouter>
    </QueryClientProvider>,
  )
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ");
}

describe("the day's coverage in the header", () => {
  it("says how many minutes are missing once known", () => {
    expect(render((c) => c.setQueryData(coverageQuery("lse-post", FEEDS[0].days[0]).queryKey, COVERAGE))).toContain("23 minutes missing");
  });

  it("says coverage is not known yet while it loads", () => {
    const shown = render(() => {});
    expect(shown).toContain("checking coverage");
    expect(shown).not.toContain("missing");
  });

  it("says coverage is unavailable when the request failed, never showing an earlier answer", () => {
    const shown = render((c) => {
      const query = c.getQueryCache().build(c, { queryKey: coverageQuery("lse-post", FEEDS[0].days[0]).queryKey });
      query.setState({
        ...query.state,
        data: COVERAGE,
        dataUpdatedAt: 1,
        status: "error",
        error: new Error("502 Bad Gateway"),
        errorUpdateCount: 1,
        fetchStatus: "idle",
      });
    });
    expect(shown).toContain("coverage unavailable");
    expect(shown).not.toContain("23 minutes missing");
  });
});

describe("a day taken in after its coverage was read", () => {
  it("does not open on the earlier answer once the day's files changed", () => {
    // The collector backfilled a minute: /feeds now lists one more file for the same day. (While
    // the day is open, the earlier answer stands in as refreshing: lib/api.test.ts.)
    const before = { ...FEEDS[0].days[0], files: 487 };
    const shown = render((c) => c.setQueryData(coverageQuery("lse-post", before).queryKey, COVERAGE));
    expect(shown).not.toContain("23 minutes missing");
    expect(shown).toContain("checking coverage");
  });
});

describe("paging", () => {
  it.each([
    ["rows", "c101", ["rows", scope, null, null, null, 200, "c101", held], { total: 1, columns: ["old"], rows: [["old result"]] }],
    ["instruments", "101", ["instruments", scope, "", { sort: "notional", desc: true, page: 101 }, held], { total: 0, items: [] }],
  ] as const)("shows a failed %s page even with cached data", (tab, page, queryKey, data) => {
    const shown = render((c) => {
      const query = c.getQueryCache().build(c, { queryKey });
      query.setState({ data, dataUpdatedAt: 1, status: "error", error: new Error("422 refused"), errorUpdateCount: 1 });
    }, `&tab=${tab}&page=${page}`);
    expect(shown).toContain(`Could not load ${tab}: 422 refused`);
    expect(shown).not.toContain("old result");
  });

  it("keeps the previous instruments while paging but drops them on a new search", () => {
    // Use the hook's actual key and placeholder policy from the rendered app.
    function options(params: string) {
      const client = new QueryClient();
      render(() => {}, params, client);
      const [query] = client.getQueryCache().findAll({ queryKey: ["instruments"] });
      return { ...query.options, queryKey: query.queryKey };
    }
    const client = new QueryClient();
    const first = options("&q=old");
    const page = { total: 1, items: [{ isin: "ZZ0000000001" }] };
    client.setQueryData(first.queryKey, page);
    const observer = new QueryObserver(client, first);
    observer.setOptions(options("&q=old&page=1"));
    expect(observer.getCurrentResult().data).toEqual(page);
    observer.setOptions(options("&q=new"));
    expect(observer.getCurrentResult().data).toBeUndefined();
  });
});

it("marks an exclusive midnight URL as an empty window", () => {
  expect(render(() => {}, "&to=00:00")).toContain("Empty window");
});
