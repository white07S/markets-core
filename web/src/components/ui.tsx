import type { ReactNode } from "react";

import type { Rows } from "../lib/api";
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

/** Previous and next through `total` rows. */
export function Pager({ page, total, size, onPage }: { page: number; total: number; size: number; onPage: (page: number) => void }) {
  const pages = pageCount(total, size);
  return (
    <div className="flex items-center justify-between gap-4 border-t border-rule px-(--page-pad) py-3 text-xs text-muted">
      <span className="font-mono tabular-nums">
        {total === 0 ? "0" : `${(page * size + 1).toLocaleString("en-GB")}–${Math.min(total, (page + 1) * size).toLocaleString("en-GB")}`} of{" "}
        {total.toLocaleString("en-GB")}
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

/**
 * First, previous, next and last through rows paged by cursor (the API's `prev`, `next` and `last`).
 * A page found by cursor has no number, so this shows the total only.
 */
export function CursorPager({ page, onCursor }: { page: Rows; onCursor: (cursor: string | null) => void }) {
  return (
    <div className="flex items-center justify-between gap-4 border-t border-rule px-(--page-pad) py-3 text-xs text-muted">
      <span className="font-mono tabular-nums">{page.total.toLocaleString("en-GB")} in the window</span>
      <div className="flex gap-2">
        <button type="button" disabled={page.prev === null} onClick={() => onCursor(null)} className={pagerButton}>
          First
        </button>
        <button type="button" disabled={page.prev === null} onClick={() => onCursor(page.prev)} className={pagerButton}>
          Previous
        </button>
        <button type="button" disabled={page.next === null} onClick={() => onCursor(page.next)} className={pagerButton}>
          Next
        </button>
        <button type="button" disabled={page.next === null} onClick={() => onCursor(page.last)} className={pagerButton}>
          Last
        </button>
      </div>
    </div>
  );
}

const pagerButton =
  "h-8 cursor-pointer rounded-control border border-rule bg-panel px-3 text-ink transition-transform duration-150 ease-out active:scale-[0.97] disabled:cursor-default disabled:text-faint disabled:active:scale-100";
