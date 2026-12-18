import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { renderToString } from "react-dom/server";
import { MemoryRouter } from "react-router";
import { describe, expect, it } from "vitest";

import { App } from "./App";
import { coverageKey, type Coverage, type Feed, type Summary } from "./lib/api";

const DAY = "2026-01-05";
const FEEDS: Feed[] = [
  {
    id: "lse-post",
    title: "LSE Post-Trade Documents",
    kind: "post",
    venue: "LSE",
    region: "UK",
    days: [{ day: DAY, files: 488, rows: 1000, first: "08:00:00", last: "16:30:00" }],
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

/** The explorer's text for one feed's day, with what the query cache holds set by `fill`. */
function render(fill: (client: QueryClient) => void) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  client.setQueryData(["feeds"], FEEDS);
  client.setQueryData(["summary", { feed: "lse-post", day: DAY, start: "", end: "" }], SUMMARY);
  fill(client);
  return renderToString(
    <QueryClientProvider client={client}>
      <MemoryRouter initialEntries={[`/?feed=lse-post&day=${DAY}`]}>
        <App />
      </MemoryRouter>
    </QueryClientProvider>,
  )
    .replace(/<[^>]+>/g, " ")
    .replace(/\s+/g, " ");
}

describe("the day's coverage in the header", () => {
  it("says how many minutes are missing once known", () => {
    expect(render((c) => c.setQueryData(coverageKey("lse-post", FEEDS[0].days[0]), COVERAGE))).toContain("23 minutes missing");
  });

  it("says coverage is not known yet while it loads", () => {
    const shown = render(() => {});
    expect(shown).toContain("checking coverage");
    expect(shown).not.toContain("missing");
  });

  it("says coverage is unavailable when the request failed, never showing an earlier answer", () => {
    const shown = render((c) => {
      const query = c.getQueryCache().build(c, { queryKey: coverageKey("lse-post", FEEDS[0].days[0]) });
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
  it("never shows the earlier answer once the day's files changed", () => {
    // The collector backfilled a minute: /feeds now lists one more file for the same day.
    const before = { ...FEEDS[0].days[0], files: 487 };
    const shown = render((c) => c.setQueryData(coverageKey("lse-post", before), COVERAGE));
    expect(shown).not.toContain("23 minutes missing");
    expect(shown).toContain("checking coverage");
  });
});
