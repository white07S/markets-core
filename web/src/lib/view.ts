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
 * Pages a pager offers: enough for `total` rows, but none whose offset the API would refuse
 * (`maxOffset`, when the endpoint has one).
 */
export function pageCount(total: number, size: number, maxOffset?: number) {
  const all = Math.max(1, Math.ceil(total / size));
  return maxOffset === undefined ? all : Math.min(all, Math.floor(maxOffset / size) + 1);
}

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
 */
export const lastMinuteOf = (end: string) => clock(Math.max(0, minutes(end) - 1));

/** The API's exclusive end for a window through the minute `through`: "23:59" gives "24:00". */
export const endAfter = (through: string) => clock(Math.min(24 * 60, minutes(through) + 1));

/** What to show for a query: its error first, even over an earlier result, then its data. */
export type Outcome<T> = { state: "error"; message: string } | { state: "loading" } | { state: "ready"; data: T };

export function outcome<T>(query: { isError: boolean; error: Error | null; data: T | undefined }): Outcome<T> {
  if (query.isError) return { state: "error", message: query.error?.message ?? "request failed" };
  return query.data === undefined ? { state: "loading" } : { state: "ready", data: query.data };
}
