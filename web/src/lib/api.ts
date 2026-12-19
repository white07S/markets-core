import { queryOptions, useQuery, useQueryClient, type QueryClient, type QueryClientConfig } from "@tanstack/react-query";
import { useEffect } from "react";

import { sameView } from "./view";

export type Kind = "pre" | "post";

/** A UTC day on which the feed holds rows: the minute files with rows held that day, how many of them the per-minute aggregates cover yet, their rows, the first and last minute. */
/** The state of the engine's store an answer is as of: the projected batch and the reviews applied. */
export type Revision = { batch: number; reviews: number };

/**
 * A UTC day on which the feed holds rows: the minute files with rows held that day, how many of them the per-minute aggregates cover yet, their rows, the first and last minute;
 * read from the engine's store, the revision it is as of.
 */
export type Day = { day: string; files: number; aggregated: number; rows: number; first: string | null; last: string | null; revision?: Revision };

export type Feed = { id: string; title: string; kind: Kind; venue: string; region: string; days: Day[] };

/** Runs of missing minutes, "HH:MM:SS" UTC, both ends included. */
export type Gap = { from: string; to: string };

/**
 * How complete a feed's day is: the minutes expected (its first file to its last), those with a
 * file holding rows (seen), with a file holding none (empty), and with no file (missing).
 */
export type Coverage = {
  first: string | null;
  last: string | null;
  expected: number;
  seen: number;
  empty: number;
  missing: number;
  gaps: Gap[];
};

export type Summary = {
  rows: number;
  instruments: number;
  first: string | null;
  last: string | null;
  quantity?: number;
  by_currency?: { currency: string | null; trades: number; notional: number | null }[];
  by_venue?: { venue: string | null; trades: number }[];
  activity: { t: string; n: number }[];
  columns: string[];
};

/** An instrument of the ranking: by ISIN, or, read from the engine's store, a series (`series`) with its instrument code as `isin`. */
type Named = { isin: string | null; series?: number; name: string | null; ticker: string | null; exch_code: string | null; security_type: string | null };

/** An instrument opened: its series where the day is read from the engine's store, else its ISIN. */
export type Pick = { isin: string | null; series: number | null };
const picked = (p: Pick | null) => (p === null ? {} : p.series !== null ? { series: p.series } : { isin: p.isin });

export type QuoteRow = Named & {
  updates: number;
  bid: number | null;
  bid_size: number | null;
  offer: number | null;
  offer_size: number | null;
  spread_bps: number | null;
  last: string;
};

export type TradeRow = Named & {
  trades: number;
  volume: number;
  notional: number | null;
  vwap: number | null;
  first_price: number | null;
  last_price: number | null;
  low: number | null;
  high: number | null;
  currency: string | null;
  venues: string | null;
  change_pct: number | null;
  last: string;
};

export type Page<T> = { total: number; items: T[] };

/**
 * A whole day as the explorer first shows it, from one request: the summary, the coverage and the
 * first page of instruments in the default order (`sort`, descending when `desc`).
 */
export type WholeDay = {
  summary: Summary;
  coverage: Coverage;
  instruments: Page<QuoteRow | TradeRow> & { sort: string; desc: boolean };
};

/** Lines as published. A part is a run of lines whose files share a header: each keeps its own columns. */
/**
 * One page of rows as published. `next` and `prev` are the cursors of the pages either side (null at
 * either end) and `last` that of the last page; the first page is asked for without a cursor.
 */
export type Rows = {
  total: number;
  parts: { columns: string[]; rows: (string | null)[][] }[];
  next: string | null;
  prev: string | null;
  last: string;
};
export type Candle = { t: string; open: number; high: number; low: number; close: number; volume: number | null };
export type Glossary = { flags: Record<string, string>; mics: Record<string, string>; notes: string[] };

/**
 * What /feeds last reported a day held: its file count, how many of those the aggregates cover
 * yet, and its session. A backfill changes it twice, once when the file is taken in and again
 * when the aggregates are refreshed over it, and with it the key of every query about that day:
 * totals read in between are not kept as the final ones.
 */
export type Edition = readonly [files: number, aggregated: number, first: string | null, last: string | null, revision: string | null];
export const edition = (day: Day): Edition => [
  day.files,
  day.aggregated,
  day.first,
  day.last,
  day.revision ? `${day.revision.batch}.${day.revision.reviews}` : null,
];

/** One feed, one UTC day as /feeds reported it, and a window in it ("HH:MM", both optional: the whole day). */
export type Scope = { feed: string; day: string; edition: Edition; start: string; end: string };

/**
 * A GET of the API. React Query's `signal` aborts it once no view on screen needs the answer any
 * more (its panel closed, its tab left, its page or window changed), so a slow request does not
 * keep running unseen.
 */
async function get<T>(path: string, signal?: AbortSignal): Promise<T> {
  const response = await fetch(`/api${path}`, { signal });
  if (!response.ok) throw new Error(`${response.status} ${(await response.text()).slice(0, 200)}`);
  return response.json() as Promise<T>;
}

function params(s: Scope, more: Record<string, string | number | boolean | null | undefined> = {}) {
  const p = new URLSearchParams({ day: s.day });
  if (s.start) p.set("start", s.start);
  if (s.end) p.set("end", s.end);
  for (const [k, v] of Object.entries(more)) if (v !== null && v !== undefined && v !== "") p.set(k, String(v));
  return p.toString();
}

/** A trade's currency in a query: "" asks for trades that state none, null means not by currency. */
const withCurrency = (query: string, currency: string | null) =>
  currency === null ? query : `${query}&currency=${encodeURIComponent(currency)}`;

// The data of a day still being taken in changes each minute; a past day's does not.
const live = (day: string) => (day === new Date().toISOString().slice(0, 10) ? 60_000 : false);

/**
 * The query client's defaults, shared by the app and its tests. An answer stays fresh for a
 * minute: a view opened again in that time, or one whose answer came with the whole day, is not
 * asked for again on mounting. Live days still refresh on their interval.
 */
export const QUERY_DEFAULTS: QueryClientConfig = { defaultOptions: { queries: { staleTime: 60_000, retry: 1 } } };

export const useFeeds = () => useQuery({ queryKey: ["feeds"], queryFn: ({ signal }) => get<Feed[]>("/feeds", signal), refetchInterval: 60_000 });

/**
 * A query's key: what is looked at (the feed, the day and the window, then `parts`), and last the
 * day's edition. `n` parts from the front name the view: under a new edition, or a new page or
 * sort, the previous answer stands in while the next loads, never under another view.
 */
function scoped(name: string, s: Scope, view: unknown[], more: unknown[] = []) {
  const { edition, ...where } = s;
  const queryKey: unknown[] = [name, where, ...view, ...more, edition];
  const n = 2 + view.length;
  return {
    queryKey,
    placeholderData: <T,>(previous: T | undefined, query?: { queryKey: readonly unknown[] }) =>
      sameView(query?.queryKey, queryKey, n) ? previous : undefined,
  };
}

export const summaryQuery = (s: Scope) =>
  queryOptions({
    ...scoped("summary", s, []),
    queryFn: ({ signal }) => get<Summary>(`/feeds/${s.feed}/summary?${params(s)}`, signal),
    enabled: !!s.day,
    refetchInterval: live(s.day),
  });
export const useSummary = (s: Scope) => useQuery(summaryQuery(s));

/**
 * A day's coverage, asked for again under each new edition of the day. Until the new answer
 * arrives, the previous one for the same feed and day stands in (`isPlaceholderData`): on the
 * current day the edition moves every minute.
 */
export const coverageQuery = (feed: string, day: Day) => {
  const queryKey = ["coverage", feed, day.day, edition(day)];
  return queryOptions({
    queryKey,
    queryFn: ({ signal }) => get<Coverage>(`/feeds/${feed}/coverage?day=${day.day}`, signal),
    enabled: !!day.day,
    refetchInterval: live(day.day),
    placeholderData: (previous, query) => (sameView(query?.queryKey, queryKey, 3) ? previous : undefined),
  });
};
export const useCoverage = (feed: string, day: Day) => useQuery(coverageQuery(feed, day));

export type InstrumentQuery = { q: string; sort: string; desc: boolean; page: number };
export const PAGE = 100;

// The previous page or sort may stand in while the next loads; a new feed, day, window or search
// may not.
export const instrumentsQuery = <T,>(s: Scope, p: InstrumentQuery) =>
  queryOptions({
    ...scoped("instruments", s, [p.q], [{ sort: p.sort, desc: p.desc, page: p.page }]),
    queryFn: ({ signal }) =>
      get<Page<T>>(`/feeds/${s.feed}/instruments?${params(s, { q: p.q, sort: p.sort, desc: p.desc, limit: PAGE, offset: p.page * PAGE })}`, signal),
    enabled: !!s.day,
    refetchInterval: live(s.day),
  });
export const useInstruments = <T,>(s: Scope, p: InstrumentQuery) => useQuery(instrumentsQuery<T>(s, p));

/**
 * The first paint of a whole day, in one request (/feeds/{feed}/day): its answer is stored as the
 * answers of the summary, the coverage and the first page of instruments, under their own keys
 * and the day's edition, so those views find them instead of asking. Asked once per feed and day:
 * later editions, other windows, pages, sorts and searches go to the separate endpoints.
 */
export const wholeDayQuery = (client: QueryClient, feed: string, day: Day) =>
  queryOptions({
    queryKey: ["day", feed, day.day],
    queryFn: async ({ signal }) => {
      const whole = await get<WholeDay>(`/feeds/${feed}/day?day=${day.day}&limit=${PAGE}`, signal);
      const scope: Scope = { feed, day: day.day, edition: edition(day), start: "", end: "" };
      const { sort, desc, ...page } = whole.instruments;
      client.setQueryData(summaryQuery(scope).queryKey, whole.summary);
      client.setQueryData(coverageQuery(feed, day).queryKey, whole.coverage);
      client.setQueryData(instrumentsQuery(scope, { q: "", sort, desc, page: 0 }).queryKey, page);
      return whole;
    },
    staleTime: Infinity,
  });
/**
 * Asks for the whole day while `wanted`, and says whether its views should wait for the answer.
 * Once it is no longer wanted (a narrower window was chosen meanwhile), a request still running is
 * cancelled and nothing waits for it: those views ask their own endpoints.
 */
export function useWholeDay(feed: string, day: Day, wanted: boolean): boolean {
  const client = useQueryClient();
  const whole = useQuery({ ...wholeDayQuery(client, feed, day), enabled: wanted });
  useEffect(() => {
    if (!wanted) void client.cancelQueries({ queryKey: ["day", feed, day.day] });
  }, [client, wanted, feed, day.day]);
  return wanted && whole.isLoading;
}

/** Rows as published: the whole feed's, or one instrument's (in one currency, for trades); the page at `cursor`, or the first. */
export const useRows = (s: Scope, pick: Pick | null, currency: string | null, cursor: string | null, size = 200) =>
  useQuery({
    ...scoped("rows", s, [pick?.isin ?? null, pick?.series ?? null, currency, size], [cursor]),
    queryFn: ({ signal }) =>
      get<Rows>(`/feeds/${s.feed}/rows?${withCurrency(params(s, { ...picked(pick), limit: size, cursor }), currency)}`, signal),
    enabled: !!s.day,
  });

/** Candles of one instrument; for trades, in one currency. */
export const useCandles = (s: Scope, pick: Pick, currency: string | null, interval: string) =>
  useQuery({
    ...scoped("candles", s, [pick.isin, pick.series, currency, interval]),
    queryFn: ({ signal }) =>
      get<Candle[]>(`/feeds/${s.feed}/candles?${withCurrency(params(s, { ...picked(pick), interval }), currency)}`, signal),
    enabled: !!s.day && (pick.series !== null || !!pick.isin),
    refetchInterval: live(s.day),
  });

export const useGlossary = () => useQuery({ queryKey: ["glossary"], queryFn: ({ signal }) => get<Glossary>("/glossary", signal), staleTime: Infinity });
