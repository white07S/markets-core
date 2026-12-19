// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { createMemoryRouter, RouterProvider } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { App } from "./App";
import { QUERY_DEFAULTS, type Coverage, type Feed, type Page, type Rows, type Summary, type TradeRow, type WholeDay } from "./lib/api";

// What the explorer asks the API for, with a stand-in for fetch: no request leaves the test.

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const DAY = "2026-01-05";
const FEEDS: Feed[] = [
  {
    id: "acme-post",
    title: "Acme Post-Trade Documents",
    kind: "post",
    venue: "ACME",
    region: "XX",
    days: [{ day: DAY, files: 10, aggregated: 10, rows: 100, first: "08:00:00", last: "08:09:00" }],
  },
];
const SUMMARY: Summary = { rows: 100, instruments: 1, first: null, last: null, activity: [], columns: [] };
const COVERAGE: Coverage = { first: "08:00:00", last: "08:09:00", expected: 10, seen: 10, empty: 0, missing: 0, gaps: [] };
const INSTRUMENT: TradeRow = {
  isin: "XX0000000001",
  name: "Example plc",
  ticker: "EXM",
  exch_code: null,
  security_type: null,
  trades: 100,
  volume: 1000,
  notional: 10000,
  vwap: 10,
  first_price: 10,
  last_price: 10,
  low: 10,
  high: 10,
  currency: "EUR",
  venues: "ACME",
  change_pct: 0,
  last: `${DAY}T08:09:00Z`,
};
const INSTRUMENTS: Page<TradeRow> = { total: 1, items: [INSTRUMENT] };
const WHOLE_DAY: WholeDay = { summary: SUMMARY, coverage: COVERAGE, instruments: { sort: "notional", desc: true, ...INSTRUMENTS } };

const ROWS: Rows = { total: 450, parts: [{ columns: ["isin", "price"], rows: [[INSTRUMENT.isin, "10"]] }], next: "page-2", prev: null, last: "end" };

/** An answer that is a server error. */
const FAILED = Symbol("500");

/**
 * The answers the stand-in gives at once. A path not listed (or deleted by a test) is held: it
 * answers only when the test calls `answer`, or fails when it is aborted.
 */
const ANSWERS: Record<string, unknown> = {
  "/api/feeds": FEEDS,
  "/api/feeds/acme-post/day": WHOLE_DAY,
  "/api/feeds/acme-post/summary": SUMMARY,
  "/api/feeds/acme-post/coverage": COVERAGE,
  "/api/feeds/acme-post/instruments": INSTRUMENTS,
};

type Request = {
  path: string;
  query: URLSearchParams;
  signal: AbortSignal | undefined;
  answered: boolean;
  /** Answers a held request, even one already aborted (the stand-in for a late answer). */
  answer: (body: unknown) => void;
};
let answers: Record<string, unknown>;
let requests: Request[];
let root: Root;
let container: HTMLElement;

beforeEach(() => {
  answers = { ...ANSWERS };
  requests = [];
  vi.stubGlobal("fetch", (url: string, init?: RequestInit) => {
    const path = url.split("?")[0];
    const signal = init?.signal ?? undefined;
    return new Promise<Response>((resolve, reject) => {
      const request: Request = {
        path,
        query: new URLSearchParams(url.split("?")[1] ?? ""),
        signal,
        answered: false,
        answer: (body) => {
          request.answered = true;
          resolve(body === FAILED ? new Response("failed", { status: 500 }) : new Response(JSON.stringify(body)));
        },
      };
      requests.push(request);
      if (path in answers) request.answer(answers[path]);
      else signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError")));
    });
  });
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
});

/** Waits for `check` to pass, letting React apply the answers that arrive meanwhile. */
const until = (check: () => void) => act(() => vi.waitFor(check));

/** Shows the app at `address`; the router it returns moves through its history as a browser does. */
async function mount(address: string) {
  // The app's own defaults (an answer stays fresh for a while), without retries.
  const client = new QueryClient({ defaultOptions: { queries: { ...QUERY_DEFAULTS.defaultOptions?.queries, retry: false } } });
  const router = createMemoryRouter([{ path: "/", element: <App /> }], { initialEntries: [address] });
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    ),
  );
  return router;
}

async function open(address: string) {
  await mount(address);
  // Settle: the feeds' answer leads to the day's requests, whose answers lead to no more.
  await until(() => expect(container.textContent).toContain("Trades per minute"));
  await act(async () => {});
}

const paths = () => requests.map((r) => r.path).sort();
const requestOf = (path: string) => requests.find((r) => r.path === path);
const requestsOf = (path: string) => requests.filter((r) => r.path === path);
/** The requests still waiting for an answer that nobody aborted: what the page is asking for now. */
const live = () => requests.filter((r) => !r.answered && !r.signal?.aborted).map((r) => r.path).sort();
/** Lets timers and answers run for a while, so a request started late would be seen. */
const pause = () => act(() => new Promise((done) => setTimeout(done, 50)));

/** Clicks the button, or the table row, showing `label`. */
async function click(label: string) {
  const target = [...document.querySelectorAll("button, tr")].find(
    (e) => (e.tagName === "TR" ? e.textContent?.includes(label) : e.textContent === label) || e.getAttribute("aria-label") === label,
  );
  if (!target) throw new Error(`nothing to click showing "${label}"`);
  await act(async () => (target as HTMLElement).click());
}

describe("the default view", () => {
  it("paints from one request for the day after the feeds: its summary, coverage and instruments", async () => {
    await open("/");
    await until(() => expect(container.textContent).toContain("Example plc"));
    await pause();
    expect(paths()).toEqual(["/api/feeds", "/api/feeds/acme-post/day"]);
    expect(container.textContent).toContain("10 minute files taken in");
  });

  it("asks for each part on its own when the day cannot be read in one request", async () => {
    answers["/api/feeds/acme-post/day"] = FAILED;
    await open("/");
    await until(() => expect(container.textContent).toContain("Example plc"));
    expect(paths()).toEqual([
      "/api/feeds",
      "/api/feeds/acme-post/coverage",
      "/api/feeds/acme-post/day",
      "/api/feeds/acme-post/instruments",
      "/api/feeds/acme-post/summary",
    ]);
  });

  it("gives way to a narrower window reached while the day's request is pending", async () => {
    delete answers["/api/feeds/acme-post/day"];
    const router = await mount("/");
    await until(() => expect(requestOf("/api/feeds/acme-post/day")).toBeDefined());
    const day = requestOf("/api/feeds/acme-post/day")!;
    await act(() => router.navigate("/?from=08:00&to=09:00"));
    await until(() => expect(container.textContent).toContain("Example plc"));
    expect(day.signal?.aborted).toBe(true);
    expect(live()).toEqual([]);
    expect(paths()).toEqual([
      "/api/feeds",
      "/api/feeds/acme-post/coverage",
      "/api/feeds/acme-post/day",
      "/api/feeds/acme-post/instruments",
      "/api/feeds/acme-post/summary",
    ]);
  });

  it("asks for instruments in another order on their own", async () => {
    await open("/?sort=trades");
    await until(() => expect(container.textContent).toContain("Example plc"));
    expect(paths()).toEqual(["/api/feeds", "/api/feeds/acme-post/day", "/api/feeds/acme-post/instruments"]);
  });

  it("asks for each part of a narrower window on its own", async () => {
    await open("/?from=08:00&to=09:00");
    await until(() => expect(container.textContent).toContain("Example plc"));
    expect(paths()).toEqual([
      "/api/feeds",
      "/api/feeds/acme-post/coverage",
      "/api/feeds/acme-post/instruments",
      "/api/feeds/acme-post/summary",
    ]);
  });
});

describe("the rows as published", () => {
  it("are asked for once their tab is shown, with the glossary", async () => {
    await open("/");
    await click("Rows as published");
    await until(() => expect(requestOf("/api/feeds/acme-post/rows")).toBeDefined());
    expect(requestOf("/api/glossary")).toBeDefined();
  });

  it("opened directly, ask for no instruments", async () => {
    await open("/?tab=rows");
    await pause();
    expect(paths()).toEqual(["/api/feeds", "/api/feeds/acme-post/day", "/api/feeds/acme-post/rows", "/api/glossary"]);
  });

  it("paged, ask for no instruments", async () => {
    answers["/api/feeds/acme-post/rows"] = ROWS;
    await open("/?tab=rows");
    await until(() => expect(container.textContent).toContain("Next"));
    await click("Next");
    await until(() => expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(2));
    expect(requestsOf("/api/feeds/acme-post/rows")[1].query.get("cursor")).toBe("page-2");
    await pause();
    expect(requestsOf("/api/feeds/acme-post/instruments")).toHaveLength(0);
  });

  it("paged, keep their cursor with the feed and day it came from, even once a newer day arrives", async () => {
    answers["/api/feeds/acme-post/rows"] = ROWS;
    const router = await mount("/?tab=rows");
    await until(() => expect(container.textContent).toContain("Next"));
    await click("Next");
    await until(() => expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(2));
    const saved = new URLSearchParams(router.state.location.search);
    expect([saved.get("feed"), saved.get("day"), saved.get("page")]).toEqual(["acme-post", DAY, "page-2"]);

    act(() => root.unmount());
    root = createRoot(container);
    requests = [];
    const newer = { ...FEEDS[0].days[0], day: "2026-01-06" };
    answers["/api/feeds"] = [{ ...FEEDS[0], days: [newer, ...FEEDS[0].days] }];
    await mount(`/?${saved}`);
    await until(() => expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(1));
    const [again] = requestsOf("/api/feeds/acme-post/rows");
    expect([again.query.get("day"), again.query.get("cursor")]).toEqual([DAY, "page-2"]);
  });

  it("open at their first page when the day a saved cursor came from is gone", async () => {
    // Retention dropped 2026-01-04: the explorer shows the newest day held, from its start.
    answers["/api/feeds/acme-post/rows"] = ROWS;
    await mount("/?feed=acme-post&day=2026-01-04&tab=rows&page=page-2");
    await until(() => expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(1));
    const [rows] = requestsOf("/api/feeds/acme-post/rows");
    expect([rows.query.get("day"), rows.query.get("cursor")]).toEqual([DAY, null]);
  });

  it("open at their first page for a cursor saved without its day", async () => {
    answers["/api/feeds/acme-post/rows"] = ROWS;
    await mount("/?tab=rows&page=page-2");
    await until(() => expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(1));
    expect(requestsOf("/api/feeds/acme-post/rows")[0].query.get("cursor")).toBeNull();
  });

  it("are no longer asked for once their tab is left, and nothing replaces them", async () => {
    await open("/?tab=rows");
    const rows = requestOf("/api/feeds/acme-post/rows");
    expect(rows?.signal?.aborted).toBe(false);
    await click("By instrument");
    await until(() => expect(rows?.signal?.aborted).toBe(true));
    await pause();
    expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(1);
    expect(live()).toEqual([]);
  });

  it("answering after their tab was left, are not shown and lead to no other request", async () => {
    await open("/?tab=rows");
    const rows = requestOf("/api/feeds/acme-post/rows")!;
    await click("By instrument");
    await until(() => expect(container.textContent).toContain("Example plc"));
    const before = requests.length;
    await act(async () => rows.answer(ROWS));
    await pause();
    expect(container.textContent).not.toContain("450");
    expect(requests).toHaveLength(before);
    expect(live()).toEqual([]);
  });
});

describe("the instruments", () => {
  it("are no longer asked for once the rows are shown instead, and nothing replaces them", async () => {
    // Sorted otherwise than the day's first page, so the instruments are asked for on their own.
    delete answers["/api/feeds/acme-post/instruments"];
    await open("/?sort=trades");
    const instruments = requestOf("/api/feeds/acme-post/instruments");
    expect(instruments?.signal?.aborted).toBe(false);
    await click("Rows as published");
    await until(() => expect(instruments?.signal?.aborted).toBe(true));
    await pause();
    expect(requestsOf("/api/feeds/acme-post/instruments")).toHaveLength(1);
    expect(live()).toEqual(["/api/feeds/acme-post/rows", "/api/glossary"]);
  });
});

describe("an instrument's panel", () => {
  it("asks for its prices and rows only once opened", async () => {
    await open("/");
    await until(() => expect(container.textContent).toContain("Example plc"));
    expect(requestOf("/api/feeds/acme-post/candles")).toBeUndefined();
    await click("Example plc");
    await until(() => expect(requestOf("/api/feeds/acme-post/candles")).toBeDefined());
    expect(requestOf("/api/feeds/acme-post/rows")).toBeDefined();
  });

  it("asks for a series, not an ISIN, when the day is read from the engine's store", async () => {
    const series: TradeRow = { ...INSTRUMENT, series: 42 };
    answers["/api/feeds/acme-post/day"] = { ...WHOLE_DAY, instruments: { ...WHOLE_DAY.instruments, items: [series] } };
    await open("/");
    await until(() => expect(container.textContent).toContain("Example plc"));
    await click("Example plc");
    await until(() => expect(requestOf("/api/feeds/acme-post/candles")).toBeDefined());
    for (const path of ["/api/feeds/acme-post/candles", "/api/feeds/acme-post/rows"]) {
      const query = requestOf(path)?.query;
      expect([query?.get("series"), query?.get("isin"), query?.get("currency")]).toEqual(["42", null, "EUR"]);
    }
  });

  it("stops asking once closed, and nothing replaces its requests", async () => {
    await open(`/?isin=${INSTRUMENT.isin}&ccy=EUR`);
    const candles = requestOf("/api/feeds/acme-post/candles");
    const rows = requestOf("/api/feeds/acme-post/rows");
    expect(candles?.signal?.aborted).toBe(false);
    expect(rows?.signal?.aborted).toBe(false);
    await click("Close");
    await until(() => {
      expect(candles?.signal?.aborted).toBe(true);
      expect(rows?.signal?.aborted).toBe(true);
    });
    await pause();
    expect(requestsOf("/api/feeds/acme-post/candles")).toHaveLength(1);
    expect(requestsOf("/api/feeds/acme-post/rows")).toHaveLength(1);
    expect(live()).toEqual([]);
  });

  it("closes, and stops asking, when the rows as published are shown instead", async () => {
    await open(`/?isin=${INSTRUMENT.isin}&ccy=EUR`);
    const candles = requestOf("/api/feeds/acme-post/candles");
    await click("Rows as published");
    await until(() => expect(candles?.signal?.aborted).toBe(true));
    await pause();
    expect(requestsOf("/api/feeds/acme-post/candles")).toHaveLength(1);
    expect(document.body.textContent).not.toContain("Trade price");
  });
});
