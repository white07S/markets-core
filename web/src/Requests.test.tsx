// @vitest-environment happy-dom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { MemoryRouter } from "react-router";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { App } from "./App";
import type { Coverage, Feed, Page, Summary, TradeRow } from "./lib/api";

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
    days: [{ day: DAY, files: 10, rows: 100, first: "08:00:00", last: "08:09:00" }],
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

/** The answers the stand-in gives; a path not listed never answers, until it is aborted. */
const ANSWERS: Record<string, unknown> = {
  "/api/feeds": FEEDS,
  "/api/feeds/acme-post/summary": SUMMARY,
  "/api/feeds/acme-post/coverage": COVERAGE,
  "/api/feeds/acme-post/instruments": INSTRUMENTS,
};

type Request = { path: string; signal: AbortSignal | undefined };
let requests: Request[];
let root: Root;
let container: HTMLElement;

beforeEach(() => {
  requests = [];
  vi.stubGlobal("fetch", (url: string, init?: RequestInit) => {
    const path = url.split("?")[0];
    requests.push({ path, signal: init?.signal ?? undefined });
    if (path in ANSWERS) return Promise.resolve(new Response(JSON.stringify(ANSWERS[path])));
    return new Promise((_, reject) =>
      init?.signal?.addEventListener("abort", () => reject(new DOMException("aborted", "AbortError"))),
    );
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

async function open(address: string) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <MemoryRouter initialEntries={[address]}>
          <App />
        </MemoryRouter>
      </QueryClientProvider>,
    ),
  );
  // Settle: the feeds' answer leads to the day's requests, whose answers lead to no more.
  await until(() => expect(container.textContent).toContain("Trades per minute"));
  await act(async () => {});
}

const paths = () => requests.map((r) => r.path).sort();
const requestOf = (path: string) => requests.find((r) => r.path === path);

/** Clicks the button, or the table row, showing `label`. */
async function click(label: string) {
  const target = [...document.querySelectorAll("button, tr")].find(
    (e) => (e.tagName === "TR" ? e.textContent?.includes(label) : e.textContent === label) || e.getAttribute("aria-label") === label,
  );
  if (!target) throw new Error(`nothing to click showing "${label}"`);
  await act(async () => (target as HTMLElement).click());
}

describe("the default view", () => {
  it("asks only for what it shows: the feeds, the day's summary, coverage and instruments", async () => {
    await open("/");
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

  it("are no longer asked for once their tab is left", async () => {
    await open("/?tab=rows");
    const rows = requestOf("/api/feeds/acme-post/rows");
    expect(rows?.signal?.aborted).toBe(false);
    await click("By instrument");
    await until(() => expect(rows?.signal?.aborted).toBe(true));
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

  it("stops asking once closed", async () => {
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
  });
});
