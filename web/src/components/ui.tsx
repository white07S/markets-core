import type { ReactNode } from "react";

import { pageCount } from "../lib/view";

/** Small shared pieces, styled only through the theme's variables (src/theme/default.css). */

export function Stat({ label, value, sub }: { label: string; value: ReactNode; sub?: ReactNode }) {
  return (
    <div className="min-w-0">
      <div className="text-xs text-muted">{label}</div>
      <div className="mt-0.5 truncate font-mono text-base font-semibold tabular-nums text-ink">{value}</div>
      {sub && <div className="mt-0.5 truncate text-[11px] text-muted">{sub}</div>}
    </div>
  );
}

export function Card({ children, className = "" }: { children: ReactNode; className?: string }) {
  return <section className={`rounded-large border border-rule bg-panel shadow-card ${className}`}>{children}</section>;
}

export function Segmented<T extends string>({
  value,
  options,
  onChange,
  label,
}: {
  value: T;
  options: { value: T; label: string }[];
  onChange: (value: T) => void;
  label: string;
}) {
  return (
    <div role="group" aria-label={label} className="inline-flex gap-0.5 rounded-control bg-subtle p-[3px]">
      {options.map((o) => (
        <button
          key={o.value}
          type="button"
          aria-pressed={value === o.value}
          onClick={() => onChange(o.value)}
          className="h-[calc(var(--control-h)-6px)] cursor-pointer rounded-control px-3 text-xs text-muted transition-[color,transform] duration-150 ease-out active:scale-[0.97] aria-pressed:bg-panel aria-pressed:text-ink aria-pressed:shadow-card"
        >
          {o.label}
        </button>
      ))}
    </div>
  );
}

export function Empty({ children }: { children: ReactNode }) {
  return <div className="flex min-h-[160px] items-center justify-center px-6 text-center text-xs text-muted">{children}</div>;
}

/** Previous and next through `total` rows; with `maxOffset`, no further than the API pages. */
export function Pager({
  page,
  total,
  size,
  onPage,
  maxOffset,
}: {
  page: number;
  total: number;
  size: number;
  onPage: (page: number) => void;
  maxOffset?: number;
}) {
  const pages = pageCount(total, size, maxOffset);
  const capped = pages * size < total;
  return (
    <div className="flex items-center justify-between gap-4 border-t border-rule px-(--page-pad) py-3 text-xs text-muted">
      <span className="font-mono tabular-nums">
        {total === 0 ? "0" : `${(page * size + 1).toLocaleString("en-GB")}–${Math.min(total, (page + 1) * size).toLocaleString("en-GB")}`} of{" "}
        {total.toLocaleString("en-GB")}
        {capped && <span className="font-sans"> · the first {(pages * size).toLocaleString("en-GB")} can be paged; narrow the window for more</span>}
      </span>
      <div className="flex gap-2">
        <button type="button" disabled={page === 0} onClick={() => onPage(page - 1)} className={pagerButton}>
          Previous
        </button>
        <button type="button" disabled={page + 1 >= pages} onClick={() => onPage(page + 1)} className={pagerButton}>
          Next
        </button>
      </div>
    </div>
  );
}

const pagerButton =
  "h-8 cursor-pointer rounded-control border border-rule bg-panel px-3 text-ink transition-transform duration-150 ease-out active:scale-[0.97] disabled:cursor-default disabled:text-faint disabled:active:scale-100";
