import { ArrowDown, ArrowUp } from "lucide-react";
import type { ReactNode } from "react";

import type { Glossary, Kind, Pick, QuoteRow, Rows, TradeRow } from "../lib/api";

/** The instrument: its name and ticker when OpenFIGI knows it, always its ISIN. */
function Instrument({ r }: { r: QuoteRow | TradeRow }) {
  return (
    <div className="max-w-[280px] min-w-0 font-sans">
      <div className="truncate text-xs text-ink" title={r.name ?? undefined}>
        {r.name ?? <span className="text-faint">Name not known</span>}
        {r.ticker && <span className="ml-1.5 font-mono text-[11px] text-muted">{r.ticker}</span>}
      </div>
      <div className="font-mono text-[11px] text-muted">{r.isin}</div>
    </div>
  );
}
import { bps, clock, compact, count, pct, price } from "../lib/format";

/** A row of the instrument table: an instrument (a series, from the engine's store), and for trades one currency of it. */
export const rowKey = (r: QuoteRow | TradeRow) =>
  instrumentKey({ isin: r.isin, series: r.series ?? null }, "currency" in r ? (r.currency ?? "") : null);

/** The key of an opened instrument, in one currency for trades: as `rowKey` names its row. */
export const instrumentKey = (p: Pick, currency: string | null) => {
  const id = p.series !== null ? `series:${p.series}` : (p.isin ?? "");
  return currency === null ? id : `${id}|${currency}`;
};

type Column<T> = { key: string; label: string; align?: "right"; sortable?: boolean; cell: (row: T) => ReactNode; title?: string };

const QUOTES: Column<QuoteRow>[] = [
  { key: "name", label: "Instrument", sortable: true, cell: (r) => <Instrument r={r} /> },
  { key: "updates", label: "Updates", align: "right", sortable: true, cell: (r) => count(r.updates) },
  { key: "bid_size", label: "Bid size", align: "right", cell: (r) => count(r.bid_size) },
  { key: "bid", label: "Bid", align: "right", sortable: true, cell: (r) => price(r.bid) },
  { key: "offer", label: "Offer", align: "right", sortable: true, cell: (r) => price(r.offer) },
  { key: "offer_size", label: "Offer size", align: "right", cell: (r) => count(r.offer_size) },
  {
    key: "spread_bps",
    label: "Spread bp",
    align: "right",
    sortable: true,
    title: "(offer − bid) ÷ mid, in basis points, at the last update",
    cell: (r) => bps(r.spread_bps),
  },
  { key: "last", label: "Last update", align: "right", sortable: true, cell: (r) => clock(r.last, false) },
];

const TRADES: Column<TradeRow>[] = [
  { key: "name", label: "Instrument", sortable: true, cell: (r) => <Instrument r={r} /> },
  { key: "trades", label: "Trades", align: "right", sortable: true, cell: (r) => count(r.trades) },
  { key: "volume", label: "Quantity", align: "right", sortable: true, cell: (r) => compact(r.volume) },
  { key: "vwap", label: "VWAP", align: "right", sortable: true, cell: (r) => price(r.vwap) },
  { key: "last_price", label: "Last", align: "right", sortable: true, cell: (r) => price(r.last_price) },
  {
    key: "change_pct",
    label: "Change",
    align: "right",
    sortable: true,
    title: "Last trade price against the first in this file",
    cell: (r) => pct(r.change_pct),
  },
  { key: "range", label: "Low – high", align: "right", cell: (r) => `${price(r.low)} – ${price(r.high)}` },
  { key: "notional", label: "Notional", align: "right", sortable: true, cell: (r) => compact(r.notional) },
  { key: "currency", label: "Ccy", cell: (r) => r.currency ?? "–" },
  { key: "venues", label: "Venues", cell: (r) => r.venues ?? "–" },
  { key: "last", label: "Last trade", align: "right", sortable: true, cell: (r) => clock(r.last, false) },
];

const th = "sticky top-0 z-10 h-10 border-b border-rule bg-panel px-3 text-left text-xs font-medium whitespace-nowrap text-muted";
const td = "h-(--row-h) border-b border-rule px-3 font-mono text-xs tabular-nums whitespace-nowrap text-ink";

export function InstrumentTable({
  kind,
  items,
  sort,
  desc,
  onSort,
  onOpen,
  selected,
}: {
  kind: Kind;
  items: (QuoteRow | TradeRow)[];
  sort: string;
  desc: boolean;
  onSort: (key: string) => void;
  onOpen: (pick: Pick, currency: string | null) => void;
  selected: string | null;
}) {
  const columns = (kind === "pre" ? QUOTES : TRADES) as Column<QuoteRow | TradeRow>[];
  return (
    <div className="overflow-x-auto">
      <table className="w-full border-separate border-spacing-0">
        <thead>
          <tr>
            {columns.map((c) => (
              <th key={c.key} scope="col" className={`${th} ${c.align === "right" ? "text-right" : ""}`} title={c.title}>
                {c.sortable ? (
                  <button
                    type="button"
                    onClick={() => onSort(c.key)}
                    className={`inline-flex cursor-pointer items-center gap-1 ${sort === c.key ? "text-ink" : ""}`}
                    aria-label={`Sort by ${c.label}`}
                  >
                    {c.label}
                    {sort === c.key && (desc ? <ArrowDown size={12} aria-hidden /> : <ArrowUp size={12} aria-hidden />)}
                  </button>
                ) : (
                  c.label
                )}
              </th>
            ))}
          </tr>
        </thead>
        <tbody>
          {items.map((row) => (
            <tr
              key={rowKey(row)}
              onClick={() => onOpen({ isin: row.isin, series: row.series ?? null }, "currency" in row ? (row.currency ?? "") : null)}
              aria-selected={selected === rowKey(row)}
              className="cursor-pointer transition-colors duration-100 hover:bg-subtle aria-selected:bg-subtle"
            >
              {columns.map((c) => (
                <td key={c.key} className={`${td} ${c.align === "right" ? "text-right" : ""}`}>
                  {c.cell(row)}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
    </div>
  );
}

const FLAG_COLUMNS = new Set(["mifidFlags", "Flags"]);
const MIC_COLUMNS = new Set(["venueOfExecution", "Venue of execution", "venueOfPublication", "Venue of Publication", "Venue of publication"]);

/** Each file's own columns and values, as published: when a file's header differs from the line
 * before, its lines start under a header row of their own. Flags and venue codes explain themselves on hover. */
export function RawTable({ data, glossary }: { data: Rows; glossary?: Glossary }) {
  return (
    <div className="max-h-[70vh] overflow-auto">
      <table className="border-separate border-spacing-0">
        {data.parts.map((part, p) => (
          <tbody key={p}>
            <tr>
              {part.columns.map((c, j) => (
                <th key={j} scope="col" className={th}>
                  {c}
                </th>
              ))}
            </tr>
            {part.rows.map((row, i) => (
              <tr key={i} className="hover:bg-subtle">
                {row.map((v, j) => {
                  const column = part.columns[j];
                  if (v && FLAG_COLUMNS.has(column)) {
                    const flags = v.split(",").filter(Boolean);
                    return (
                      <td key={j} className={td}>
                        {flags.length === 0 ? (
                          <span className="text-faint">none</span>
                        ) : (
                          flags.map((f) => (
                            <abbr key={f} title={glossary?.flags[f] ?? "See LSEG's GTP specification"} className="mr-1.5 no-underline">
                              {f}
                            </abbr>
                          ))
                        )}
                      </td>
                    );
                  }
                  if (v && MIC_COLUMNS.has(column)) {
                    return (
                      <td key={j} className={td}>
                        <abbr title={glossary?.mics[v] ?? v} className="no-underline">
                          {v}
                        </abbr>
                      </td>
                    );
                  }
                  return (
                    <td key={j} className={td}>
                      {v === null || v === "" ? <span className="text-faint">–</span> : v}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        ))}
      </table>
    </div>
  );
}
