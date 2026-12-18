/** Number and time formats. Every time in this data is UTC, and is shown as UTC. */

const int = new Intl.NumberFormat("en-GB", { maximumFractionDigits: 0 });

export const count = (n: number | null | undefined) => (n == null ? "–" : int.format(n));

/** A price as given: up to 6 decimals, never fewer than the value has. */
export const price = (n: number | null | undefined) =>
  n == null ? "–" : n.toLocaleString("en-GB", { minimumFractionDigits: 2, maximumFractionDigits: 6 });

/** A large amount in short form: 1.2k, 3.4m, 5.6bn. */
export function compact(n: number | null | undefined) {
  if (n == null) return "–";
  const abs = Math.abs(n);
  const [d, s] = abs >= 1e9 ? [1e9, "bn"] : abs >= 1e6 ? [1e6, "m"] : abs >= 1e3 ? [1e3, "k"] : [1, ""];
  return `${(n / d).toLocaleString("en-GB", { maximumFractionDigits: d === 1 ? 2 : 1 })}${s}`;
}

export const pct = (n: number | null | undefined, digits = 2) =>
  n == null ? "–" : `${n > 0 ? "+" : ""}${n.toFixed(digits)}%`;

export const bps = (n: number | null | undefined) => (n == null ? "–" : n.toFixed(1));

/** An ISO time from the API (UTC, with or without a zone) to "12:14:43.480" in UTC. */
export const clock = (iso: string | null | undefined, millis = true) =>
  iso ? new Date(zoned(iso)).toISOString().slice(11, millis ? 23 : 19) : "–";

const zoned = (iso: string) => (/[zZ]|[+-]\d\d:?\d\d$/.test(iso) ? iso : `${iso}Z`);

export const day = (iso: string | null | undefined) => (iso ? new Date(zoned(iso)).toISOString().slice(0, 10) : "–");

/** Seconds since the epoch; a time without a zone is UTC. */
export const epoch = (iso: string) => Date.parse(zoned(iso)) / 1000;
