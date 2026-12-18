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
