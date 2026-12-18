/**
 * Small rules of the explorer's views, kept apart from the components so they can be tested
 * without a browser.
 */

/** "HH:MM" in UTC of a time in seconds since the epoch. */
export const hhmm = (t: number) => new Date(t * 1000).toISOString().slice(11, 16);

/**
 * The exclusive end of a window that runs through the minute starting at `lastMinute`. The end of
 * the day is "24:00", not "00:00", which the API would read as the start of the same day.
 */
export const windowEnd = (lastMinute: number) => {
  const end = hhmm(lastMinute + 60);
  return end === "00:00" ? "24:00" : end;
};

/** The point a chart shows: the one under the pointer while it is still in the data, else the last. */
export const shownIndex = (active: number | null, length: number) =>
  active !== null && active >= 0 && active < length ? active : length - 1;

/**
 * The points a chart labels under its axis: the first, the last and those a third and two thirds
 * along, each once. A series of fewer than four points labels each of its points.
 */
export const tickIndices = (length: number) =>
  length === 0 ? [] : [...new Set([0, 1 / 3, 2 / 3, 1].map((part) => Math.round(part * (length - 1))))];

/** Pages a pager offers: enough for `total` rows, and at least one. */
export const pageCount = (total: number, size: number) => Math.max(1, Math.ceil(total / size));

/**
 * The rows cursor in an address's `page`: on the rows tab it holds a cursor, not a number. A number
 * there is from an address made before rows were paged by cursor, and opens the first page.
 */
export const rowsCursor = (page: string | null) => (page === null || /^\d+$/.test(page) ? null : page);

/**
 * Whether a query's previous result may stand in while the next loads: only when the first `n`
 * parts of its key (what is being looked at: the feed, the day, the window, the instrument) are
 * the same, and only the page, the sort or the search moved. Never under a new feed, day or window.
 */
export function sameView(previous: readonly unknown[] | undefined, next: readonly unknown[], n: number) {
  return previous !== undefined && JSON.stringify(previous.slice(0, n)) === JSON.stringify(next.slice(0, n));
}

const minutes = (hhmm: string) => {
  const [h, m] = hhmm.split(":").map(Number);
  return h * 60 + m;
};
const clock = (total: number) => `${String(Math.floor(total / 60)).padStart(2, "0")}:${String(total % 60).padStart(2, "0")}`;

/**
 * The window's end as a time input shows it: the last minute inside the window, since the API's
 * exclusive end can be "24:00", which a time input cannot hold. "24:00" shows as "23:59".
 * At "00:00" there is no included minute, so the input is empty.
 */
export const lastMinuteOf = (end: string) => end === "00:00" ? "" : clock(minutes(end) - 1);

/** The API's exclusive end for a window through the minute `through`: "23:59" gives "24:00". */
export const endAfter = (through: string) => through ? clock(Math.min(24 * 60, minutes(through) + 1)) : "00:00";

/** A gap as seconds since the epoch: its first and last missing minute. */
export type GapSpan = { from: number; to: number };

/** The API's gaps of one day ("HH:MM:SS" UTC) as minutes since the epoch. */
export const gapSpans = (day: string, gaps: readonly { from: string; to: string }[]): GapSpan[] =>
  gaps.map((g) => ({ from: Date.parse(`${day}T${g.from}Z`) / 1000, to: Date.parse(`${day}T${g.to}Z`) / 1000 }));

/**
 * The areas a chart shades for gaps, in its x units (seconds): each missing minute's point plus
 * half a minute either side, so that a single missing minute is visible too, cut to the chart's
 * domain (`chartDomain`). Gaps wholly outside [first, last] are left out.
 */
export function gapAreas(spans: readonly GapSpan[], first: number, last: number) {
  const [lo, hi] = chartDomain(first, last);
  return spans
    .filter((g) => g.to >= first && g.from <= last)
    .map((g) => ({ x1: Math.max(lo, g.from - 30), x2: Math.min(hi, g.to + 30) }));
}

/**
 * The x range of a chart whose points run from `first` to `last`: those, or half a minute either
 * side of a single minute, which would otherwise have no width to draw in.
 */
export const chartDomain = (first: number, last: number): [number, number] =>
  first === last ? [first - 30, last + 30] : [first, last];

/**
 * The minutes a chart of the window covers, first and last (seconds since the epoch): the window
 * (`start`/`end` "HH:MM", end exclusive; empty for the whole day) cut to the feed's session that
 * day (`first`/`last` "HH:MM:SS"), so gaps at either edge of the window are inside it. Null when
 * the session is not known or the window is outside it.
 */
export function sessionSpan(day: string, start: string, end: string, session: { first: string | null; last: string | null }): GapSpan | null {
  if (!session.first || !session.last) return null;
  const at = (time: string) => Date.parse(`${day}T${time}Z`) / 1000;
  const from = Math.max(at(session.first), at(`${start || "00:00"}:00`));
  const to = Math.min(at(session.last), end ? at("00:00:00") + minutes(end) * 60 - 60 : Infinity);
  return from <= to ? { from, to } : null;
}

/**
 * One point per minute from the earlier of the first point and the span's start to the later of
 * the last point and the span's end, a minute without a point as 0. Points outside the span (a
 * trade published in the minute after the session's last file) are kept.
 */
export function everyMinute(points: readonly { t: number; v: number }[], span: GapSpan | null) {
  if (points.length === 0 && !span) return [];
  const ts = points.map((p) => p.t);
  const first = Math.min(...ts, span?.from ?? Infinity);
  const last = Math.max(...ts, span?.to ?? -Infinity);
  const byT = new Map(points.map((p) => [p.t, p.v]));
  const out: { t: number; v: number }[] = [];
  for (let t = first; t <= last; t += 60) out.push({ t, v: byT.get(t) ?? 0 });
  return out;
}

/** Whether the minute starting at `t` had no file. */
export const missingAt = (spans: readonly GapSpan[], t: number) => spans.some((g) => g.from <= t && t <= g.to);

const minutesOf = (n: number) => `${n.toLocaleString("en-GB")} ${n === 1 ? "minute" : "minutes"}`;

/** The day's coverage in words, for its header: "3 minutes missing · 1 minute empty". */
export function coverageNote(c: { expected: number; empty: number; missing: number }) {
  if (c.expected === 0) return "";
  const parts = [c.missing === 0 ? "no minutes missing" : `${minutesOf(c.missing)} missing`];
  if (c.empty > 0) parts.push(`${minutesOf(c.empty)} empty`);
  return parts.join(" · ");
}

/**
 * What to show for a query: its error first, even over an earlier result, then its data. Data
 * that stands in for a newer answer still loading (a placeholder) is `refreshing`.
 */
export type Outcome<T> = { state: "error"; message: string } | { state: "loading" } | { state: "ready"; data: T; refreshing: boolean };

export function outcome<T>(query: { isError: boolean; error: Error | null; data: T | undefined; isPlaceholderData: boolean }): Outcome<T> {
  if (query.isError) return { state: "error", message: query.error?.message ?? "request failed" };
  return query.data === undefined ? { state: "loading" } : { state: "ready", data: query.data, refreshing: query.isPlaceholderData };
}
