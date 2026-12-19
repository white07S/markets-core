import { X } from "lucide-react";
import { useState, type ReactNode } from "react";
import { Drawer } from "vaul";

import { useCandles, useGlossary, useRows, type Feed, type Pick, type QuoteRow, type Scope, type TradeRow } from "../lib/api";
import { bps, compact, count, pct, price } from "../lib/format";
import { outcome } from "../lib/view";
import { CandleChart, INTERVALS } from "./CandleChart";
import { RawTable } from "./Tables";
import { CursorPager, Empty, Segmented, Stat } from "./ui";

/**
 * A detail opened from a row slides in from the right edge: Vaul, no backdrop,
 * no shadow, a line on its left edge. The page behind stays usable.
 */
function Side({ open, onClose, title, sub, children }: { open: boolean; onClose: () => void; title: string; sub?: ReactNode; children: ReactNode }) {
  return (
    <Drawer.Root direction="right" open={open} onOpenChange={(next) => !next && onClose()} modal={false}>
      <Drawer.Portal>
        <Drawer.Content
          className="fixed top-0 right-0 bottom-0 z-50 flex w-[min(820px,100vw)] flex-col border-l border-rule bg-panel outline-none"
          aria-describedby={undefined}
        >
          <header className="flex items-start justify-between gap-4 border-b border-rule px-(--page-pad) py-4">
            <div className="min-w-0">
              <Drawer.Title className="truncate text-base font-semibold text-ink">{title}</Drawer.Title>
              {sub && <div className="mt-0.5 text-xs text-muted">{sub}</div>}
            </div>
            <button
              type="button"
              onClick={onClose}
              aria-label="Close"
              className="flex size-8 shrink-0 cursor-pointer items-center justify-center rounded-control text-muted transition-[color,transform] duration-150 ease-out hover:bg-subtle hover:text-ink active:scale-[0.97]"
            >
              <X size={16} aria-hidden />
            </button>
          </header>
          <div className="min-h-0 flex-1 overflow-y-auto">{children}</div>
        </Drawer.Content>
      </Drawer.Portal>
    </Drawer.Root>
  );
}

type InstrumentProps = {
  feed: Feed;
  scope: Scope;
  /** The instrument opened, if any. */
  pick: Pick | null;
  /** For trades, the one currency shown ("" for trades that state none); null for quotes. */
  currency: string | null;
  row: QuoteRow | TradeRow | undefined;
  interval: string;
  onInterval: (interval: string) => void;
  onClose: () => void;
};

/** The panel of one instrument; it asks for its prices and rows only while it is open. */
export function InstrumentPanel(props: InstrumentProps) {
  const { feed, pick, currency, row, onClose } = props;
  const isin = pick?.isin ?? null;
  const title = row?.name ?? isin ?? (pick?.series ? `Series ${pick.series}` : "");
  const shownCurrency = currency === null ? null : currency || "no currency stated";
  const sub = [row?.name ? isin : null, row?.ticker, row?.security_type, shownCurrency, feed.title].filter(Boolean).join(" · ");

  return (
    <Side open={pick !== null} onClose={onClose} title={title} sub={sub}>
      {pick && <InstrumentDetail {...props} pick={pick} />}
    </Side>
  );
}

function InstrumentDetail({ feed, scope, pick, currency, row, interval, onInterval }: InstrumentProps & { pick: Pick }) {
  const candles = useCandles(scope, pick, currency, interval);
  // A cursor holds for the rows it came from: another instrument, currency or window starts at its first page.
  const view = JSON.stringify([scope.feed, scope.day, scope.start, scope.end, pick.isin, pick.series, currency]);
  const [at, setAt] = useState<{ view: string; cursor: string | null }>({ view, cursor: null });
  const rows = useRows(scope, pick, currency, at.view === view ? at.cursor : null, 100);
  const glossary = useGlossary();
  const shownCandles = outcome(candles);
  const shownRows = outcome(rows);

  return (
    <>
      {row && (
        <div className="grid grid-cols-2 gap-(--block-gap) border-b border-rule px-(--page-pad) py-4 sm:grid-cols-4">
          {"updates" in row ? (
            <>
              <Stat label="Bid" value={price(row.bid)} sub={`${count(row.bid_size)} shown`} />
              <Stat label="Offer" value={price(row.offer)} sub={`${count(row.offer_size)} shown`} />
              <Stat label="Spread" value={`${bps(row.spread_bps)} bp`} />
              <Stat label="Updates" value={count(row.updates)} />
            </>
          ) : (
            <>
              <Stat label="Trades" value={count(row.trades)} sub={row.venues ?? undefined} />
              <Stat label="VWAP" value={price(row.vwap)} sub={row.currency ?? undefined} />
              <Stat label="Last" value={price(row.last_price)} sub={pct(row.change_pct)} />
              <Stat label="Notional" value={compact(row.notional)} sub={`${compact(row.volume)} quantity`} />
            </>
          )}
        </div>
      )}
      <div className="border-b border-rule px-(--page-pad) py-4">
        <div className="mb-3 flex items-center justify-between gap-3">
          <span className="text-xs font-medium text-muted">
            {feed.kind === "pre" ? "Mid of bid and offer" : "Trade price"} · UTC
          </span>
          <Segmented label="Candle interval" value={interval} options={INTERVALS.map((i) => ({ value: i.value, label: i.label }))} onChange={onInterval} />
        </div>
        {shownCandles.state === "error" ? (
          <Empty>Could not load prices: {shownCandles.message}</Empty>
        ) : shownCandles.state === "loading" ? (
          <Empty>Loading prices…</Empty>
        ) : (
          <CandleChart candles={shownCandles.data} interval={interval} />
        )}
      </div>
      <div className="px-(--page-pad) pt-4 pb-2 text-xs font-medium text-muted">{feed.kind === "pre" ? "Quote updates" : "Trades"} as published</div>
      {shownRows.state === "error" ? (
        <Empty>Could not load rows: {shownRows.message}</Empty>
      ) : shownRows.state === "ready" ? (
        <>
          <RawTable data={shownRows.data} glossary={glossary.data} />
          <CursorPager page={shownRows.data} onCursor={(cursor) => setAt({ view, cursor })} />
        </>
      ) : (
        <Empty>Loading rows…</Empty>
      )}
    </>
  );
}

export function GuidePanel({ open, onClose }: { open: boolean; onClose: () => void }) {
  return (
    <Side open={open} onClose={onClose} title="Reading the data" sub="LSEG Delayed Market Data (DMD)">
      {open && <Guide />}
    </Side>
  );
}

/** The guide's text; the glossary is asked for when the guide is first opened. */
function Guide() {
  const g = useGlossary().data;
  return (
    <div className="space-y-6 px-(--page-pad) py-5 text-sm text-ink">
      <section>
        <h3 className="mb-2 text-base font-semibold">What these files are</h3>
        <ul className="list-disc space-y-1.5 pl-5 text-muted">{g?.notes.map((n) => <li key={n}>{n}</li>)}</ul>
        <p className="mt-3 text-xs text-muted">
          Source:{" "}
          <a className="text-accent underline-offset-2 hover:underline" href="https://dmd.lseg.com/dmd" target="_blank" rel="noreferrer">
            dmd.lseg.com
          </a>{" "}
          and its{" "}
          <a
            className="text-accent underline-offset-2 hover:underline"
            href="https://dmd.lseg.com/assets/delayed-market-data-notes.pdf"
            target="_blank"
            rel="noreferrer"
          >
            notes on interpretation
          </a>
          .
        </p>
      </section>
      <section>
        <h3 className="mb-2 text-base font-semibold">Trade flags (MiFID II)</h3>
        <p className="mb-3 text-xs text-muted">
          Each trade carries a comma-separated list with a fixed place per flag. Codes not listed here are in LSEG's GTP specification.
        </p>
        <Definitions entries={g?.flags} />
      </section>
      <section>
        <h3 className="mb-2 text-base font-semibold">Venue codes</h3>
        <Definitions entries={g?.mics} />
      </section>
    </div>
  );
}

function Definitions({ entries }: { entries?: Record<string, string> }) {
  return (
    <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1.5 text-xs">
      {Object.entries(entries ?? {}).map(([code, meaning]) => (
        <div key={code} className="contents">
          <dt className="font-mono text-ink">{code}</dt>
          <dd className="text-muted">{meaning}</dd>
        </div>
      ))}
    </dl>
  );
}
