import { BookOpen, Search, X } from "lucide-react";
import { useMemo, useState } from "react";
import { useSearchParams } from "react-router";

import { ActivityChart } from "./components/ActivityChart";
import { GuidePanel, InstrumentPanel } from "./components/Panels";
import { SchemeSwitch } from "./components/SchemeSwitch";
import { InstrumentTable, RawTable, instrumentKey, rowKey } from "./components/Tables";
import { Card, CursorPager, Empty, Pager, Segmented, Stat } from "./components/ui";
import {
  PAGE,
  edition,
  useFeeds,
  useGlossary,
  useInstruments,
  useRows,
  useCoverage,
  useSummary,
  useWholeDay,
  type Coverage,
  type Day,
  type Feed,
  type Pick,
  type QuoteRow,
  type Scope,
  type Summary,
  type TradeRow,
} from "./lib/api";
import { clock, compact, count } from "./lib/format";
import { coverageNote, endAfter, gapSpans, lastMinuteOf, outcome, rowsCursor, sessionSpan, type Outcome } from "./lib/view";

/** Everything you are looking at lives in the address, so a view can be shared or reloaded. */
function useView() {
  const [params, setParams] = useSearchParams();
  const set = (changes: Record<string, string | null>) =>
    setParams(
      (current) => {
        const next = new URLSearchParams(current);
        for (const [k, v] of Object.entries(changes)) {
          if (v === null || v === "") next.delete(k);
          else next.set(k, v);
        }
        return next;
      },
      { replace: true },
    );
  return {
    feed: params.get("feed"),
    day: params.get("day"),
    start: params.get("from") ?? "",
    end: params.get("to") ?? "",
    tab: (params.get("tab") as "instruments" | "rows") ?? "instruments",
    q: params.get("q") ?? "",
    sort: params.get("sort") ?? "",
    desc: params.get("desc") !== "0",
    page: Number(params.get("page") ?? 0),
    // The same `page`, on the rows tab: where the page of rows starts.
    cursor: rowsCursor(params.get("page")),
    isin: params.get("isin"),
    // The opened instrument's series, on a day read from the engine's store.
    series: params.get("series"),
    ccy: params.get("ccy"),
    interval: params.get("iv") ?? "5m",
    set,
  };
}

type View = ReturnType<typeof useView>;

/** The market a feed belongs to: its title without the "Pre-Trade"/"Post-Trade Documents" part. */
const market = (f: Feed) => f.title.replace(/ (Pre|Post)-Trade Documents$/, "");

/** The configured feeds by market, in the server's order, trades before quotes. */
function groups(feeds: Feed[]) {
  const out: { label: string; feeds: Feed[] }[] = [];
  for (const f of feeds) {
    const group = out.find((g) => g.label === market(f));
    if (group) group.feeds.push(f);
    else out.push({ label: market(f), feeds: [f] });
  }
  for (const g of out) g.feeds.sort((a, b) => (a.kind === b.kind ? 0 : a.kind === "post" ? -1 : 1));
  return out;
}

const dayLabel = (d: string) =>
  new Date(`${d}T00:00:00Z`).toLocaleDateString("en-GB", { weekday: "short", day: "numeric", month: "short", timeZone: "UTC" });

export function App() {
  const view = useView();
  const feeds = useFeeds();
  const [guide, setGuide] = useState(false);
  const markets = groups(feeds.data ?? []);
  const feed = feeds.data?.find((f) => f.id === view.feed) ?? markets[0]?.feeds[0];

  return (
    <div className="flex min-h-dvh flex-col bg-page">
      <header className="flex h-14 shrink-0 items-center justify-between gap-4 border-b border-rule bg-panel px-(--page-pad)">
        <div className="flex min-w-0 items-baseline gap-3">
          <h1 className="text-base font-semibold tracking-tight text-ink">Markets</h1>
          <span className="truncate text-xs text-muted">LSEG delayed data · 15 minutes behind · times in UTC</span>
        </div>
        <div className="flex items-center gap-2">
          <button
            type="button"
            onClick={() => setGuide(true)}
            className="inline-flex h-(--control-h) cursor-pointer items-center gap-2 rounded-control px-3 text-xs text-muted transition-[color,transform] duration-150 ease-out hover:bg-subtle hover:text-ink active:scale-[0.97]"
          >
            <BookOpen size={15} aria-hidden />
            Guide
          </button>
          <SchemeSwitch />
        </div>
      </header>

      <div className="flex min-h-0 flex-1">
        <nav aria-label="Feeds" className="w-60 shrink-0 border-r border-rule bg-panel px-3 py-4">
          {markets.map((g) => (
            <div key={g.label} className="mb-4">
              <div className="px-3 pb-1 text-[11px] font-medium tracking-wide text-muted uppercase">{g.label}</div>
              {g.feeds.map(({ id, kind }) => (
                <button
                  key={id}
                  type="button"
                  aria-current={feed?.id === id ? "page" : undefined}
                  onClick={() => view.set({ feed: id, page: null, isin: null, series: null, ccy: null, q: null, sort: null, desc: null, tab: null })}
                  className="flex h-9 w-full cursor-pointer items-center rounded-small px-3 text-left text-sm text-muted transition-colors duration-100 hover:bg-subtle hover:text-ink aria-[current=page]:bg-subtle aria-[current=page]:font-medium aria-[current=page]:text-ink"
                >
                  {kind === "pre" ? "Quotes" : "Trades"}
                </button>
              ))}
            </div>
          ))}
        </nav>

        <main className="min-w-0 flex-1 p-(--page-pad)">
          {feeds.isError ? (
            <Card>
              <Empty>Could not reach the database: {feeds.error.message}</Empty>
            </Card>
          ) : !feed ? (
            <Card>
              <Empty>Loading…</Empty>
            </Card>
          ) : feed.days.length === 0 ? (
            <Card>
              <Empty>Nothing taken in for this feed yet. The collector fetches LSEG's files as they appear.</Empty>
            </Card>
          ) : (
            <FeedView feed={feed} view={view} />
          )}
        </main>
      </div>
      <GuidePanel open={guide} onClose={() => setGuide(false)} />
    </div>
  );
}

function FeedView({ feed, view }: { feed: Feed; view: View }) {
  const day = feed.days.find((d) => d.day === view.day) ?? feed.days[0];
  const group = market(feed);
  // A whole day opens from one request, whose answer the views below find in the cache. Should it
  // fail, they ask their own endpoints.
  const waiting = useWholeDay(feed.id, day, !view.start && !view.end);

  return (
    <div className="mx-auto flex max-w-[1400px] flex-col gap-(--block-gap)">
      <div className="flex flex-wrap items-end justify-between gap-4">
        <div>
          <h2 className="text-xl font-semibold tracking-tight text-ink">
            {group} {feed.kind === "pre" ? "quotes" : "trades"}
          </h2>
          <p className="mt-1 text-sm text-muted">
            {feed.kind === "pre"
              ? "Best bid and offer: every change of the top of the book."
              : "Every trade published, with price, quantity, venue and flags."}
          </p>
        </div>
        <Segmented
          label="Day"
          value={day.day}
          options={feed.days.map((d) => ({ value: d.day, label: dayLabel(d.day) }))}
          onChange={(d) => view.set({ day: d, page: null, isin: null, series: null, ccy: null })}
        />
      </div>
      {waiting ? (
        <Card>
          <Empty>Loading {day.day}…</Empty>
        </Card>
      ) : (
        <DayView feed={feed} day={day} view={view} />
      )}
    </div>
  );
}

function DayView({ feed, day, view }: { feed: Feed; day: Day; view: View }) {
  const scope: Scope = { feed: feed.id, day: day.day, edition: edition(day), start: view.start, end: view.end };
  // An error wins over an earlier answer: gaps from a failed refresh would look current.
  const coverage = outcome(useCoverage(feed.id, day));
  const known = coverage.state === "ready" ? coverage.data : undefined;
  return (
    <>
      <WindowBar day={day} coverage={coverage} view={view} />
      <FileView feed={feed} scope={scope} day={day} coverage={known} view={view} />
    </>
  );
}

/** The window of the day: the whole day unless narrowed, by presets, two times, or a drag on the chart. */
function WindowBar({ day, coverage, view }: { day: Day; coverage: Outcome<Coverage>; view: View }) {
  const whole = !view.start && !view.end;
  const first = day.first?.slice(0, 5) ?? "00:00";
  const last = day.last?.slice(0, 5) ?? "23:59";
  const add = (hhmm: string, minutes: number) => {
    const [h, m] = hhmm.split(":").map(Number);
    const t = Math.min(24 * 60, Math.max(0, h * 60 + m + minutes));
    return `${String(Math.floor(t / 60)).padStart(2, "0")}:${String(t % 60).padStart(2, "0")}`;
  };
  const presets = [
    { value: "day", label: "Whole day", from: null, to: null },
    { value: "first", label: "First hour", from: first, to: add(first, 60) },
    { value: "last", label: "Last hour", from: add(last, -59), to: add(last, 1) },
  ];
  const chosen = whole ? "day" : (presets.find((p) => p.from === view.start && p.to === view.end)?.value ?? "custom");
  const input = "h-(--control-h) rounded-control border border-rule bg-panel px-3 font-mono text-sm tabular-nums text-ink";

  return (
    <div className="flex flex-wrap items-center gap-3">
      <Segmented
        label="Window"
        value={chosen}
        options={[...presets.map((p) => ({ value: p.value, label: p.label })), ...(chosen === "custom" ? [{ value: "custom", label: "Custom" }] : [])]}
        onChange={(v) => {
          const p = presets.find((x) => x.value === v);
          if (p) view.set({ from: p.from, to: p.to, page: null });
        }}
      />
      <div className="flex items-center gap-2 text-xs text-muted">
        <label htmlFor="from">From</label>
        <input id="from" type="time" step={60} value={view.start || first} onChange={(e) => view.set({ from: e.target.value, page: null })} className={input} />
        <label htmlFor="to">through</label>
        {/* The input shows the last minute inside the window; the API gets the minute after it,
            so the end of the day is shown as 23:59 and sent as 24:00. */}
        <input
          id="to"
          type="time"
          step={60}
          value={view.end ? lastMinuteOf(view.end) : last}
          onChange={(e) => view.set({ to: e.target.value || view.end === "00:00" ? endAfter(e.target.value) : null, page: null })}
          className={input}
        />
        <span>UTC</span>
        {view.end === "00:00" && <span>Empty window (ends at 00:00)</span>}
        {!whole && (
          <button
            type="button"
            onClick={() => view.set({ from: null, to: null, page: null })}
            className="inline-flex h-8 cursor-pointer items-center gap-1 rounded-control px-2 text-muted hover:bg-subtle hover:text-ink"
          >
            <X size={14} aria-hidden /> Whole day
          </button>
        )}
      </div>
      <span className="ml-auto text-xs text-muted">
        {count(day.files)} minute files taken in · {first}–{last} UTC
        <CoverageNote coverage={coverage} />
      </span>
    </div>
  );
}

/** The day's coverage in the header, or that it is not known: loading, or the request failed. */
function CoverageNote({ coverage }: { coverage: Outcome<Coverage> }) {
  if (coverage.state === "loading") return <span> · checking coverage…</span>;
  if (coverage.state === "error")
    return (
      <span title={coverage.message} className="font-medium text-ink">
        {" · "}coverage unavailable, gaps not marked
      </span>
    );
  const c = coverage.data;
  if (c.expected === 0) return null;
  return (
    <span
      title={`Of the ${count(c.expected)} minutes from the first file to the last: ${count(c.seen)} with lines, ${count(c.empty)} with an empty file, ${count(c.missing)} with no file.`}
      className={c.missing > 0 ? "font-medium text-ink" : undefined}
    >
      {" · "}
      {coverageNote(c)}
      {coverage.refreshing && <span className="text-faint"> (refreshing…)</span>}
    </span>
  );
}

function FileView({ feed, scope, day, coverage, view }: { feed: Feed; scope: Scope; day: Day; coverage: Coverage | undefined; view: View }) {
  const summary = useSummary(scope);
  const [typed, setTyped] = useState(view.q);
  const gaps = useMemo(() => gapSpans(day.day, coverage?.gaps ?? []), [day.day, coverage]);
  const span = useMemo(
    () => (coverage ? sessionSpan(day.day, view.start, view.end, coverage) : null),
    [day.day, view.start, view.end, coverage],
  );

  if (summary.isPending) return <Card><Empty>Loading {day.day}…</Empty></Card>;
  if (summary.isError) return <Card><Empty>Could not load {day.day}: {summary.error.message}</Empty></Card>;

  return (
    <>
      <Card className="flex flex-col gap-(--block-gap) p-(--page-pad)">
        <SummaryStats kind={feed.kind} s={summary.data} />
        <ActivityChart
          title={feed.kind === "pre" ? "Quote updates per minute" : "Trades per minute"}
          points={summary.data.activity}
          gaps={gaps}
          span={span}
          onPick={(from, to) => view.set({ from, to, page: null })}
        />
      </Card>
      <Card className="overflow-hidden">
        <div className="flex flex-wrap items-center justify-between gap-3 border-b border-rule px-(--page-pad) py-3">
          <Segmented
            label="View"
            value={view.tab}
            options={[
              { value: "instruments", label: "By instrument" },
              { value: "rows", label: "Rows as published" },
            ]}
            // The instrument panel belongs to the list: leaving the list closes it.
            onChange={(tab) => view.set({ tab: tab === "instruments" ? null : tab, page: null, isin: null, series: null, ccy: null })}
          />
          {view.tab === "instruments" && (
            <form
              role="search"
              onSubmit={(e) => {
                e.preventDefault();
                view.set({ q: typed.trim(), page: null });
              }}
              className="relative"
            >
              <Search size={15} className="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-faint" aria-hidden />
              <input
                type="search"
                value={typed}
                onChange={(e) => {
                  setTyped(e.target.value);
                  if (e.target.value === "") view.set({ q: null, page: null });
                }}
                placeholder="Name, ticker or ISIN"
                aria-label="Find an instrument by name, ticker or ISIN"
                className="h-(--control-h) w-72 rounded-control border border-rule bg-panel pr-3 pl-9 text-sm text-ink placeholder:text-faint"
              />
            </form>
          )}
        </div>
        {view.tab === "instruments" ? (
          <InstrumentsView feed={feed} scope={scope} view={view} />
        ) : (
          // A cursor is a place in one feed's day: the address keeps the feed and day it was found
          // in, and it is used only while they are the ones shown. When that day is gone (retention)
          // or the address does not name it, the day shown opens at its first page.
          <RowsView
            scope={scope}
            cursor={view.feed === scope.feed && view.day === scope.day ? view.cursor : null}
            onCursor={(c) => view.set({ feed: scope.feed, day: scope.day, page: c })}
          />
        )}
      </Card>
    </>
  );
}

/**
 * The window's instruments, one page, and the panel of the one opened; asked for only while this
 * tab is shown.
 */
function InstrumentsView({ feed, scope, view }: { feed: Feed; scope: Scope; view: View }) {
  const sort = view.sort || (feed.kind === "pre" ? "updates" : "notional");
  const instruments = outcome(useInstruments<QuoteRow | TradeRow>(scope, { q: view.q, sort, desc: view.desc, page: view.page }));
  // A trades instrument is opened in one currency: "" for trades that state none.
  const pick: Pick | null = view.isin === null && view.series === null ? null : { isin: view.isin, series: view.series === null ? null : Number(view.series) };
  const currency = feed.kind === "post" && pick ? (view.ccy ?? "") : null;
  const selectedKey = pick === null ? null : instrumentKey(pick, currency);
  const selected = instruments.state === "ready" ? instruments.data.items.find((i) => rowKey(i) === selectedKey) : undefined;

  return (
    <>
      {instruments.state === "error" ? (
        <Empty>Could not load instruments: {instruments.message}</Empty>
      ) : instruments.state === "loading" ? (
        <Empty>Loading instruments…</Empty>
      ) : instruments.data.items.length === 0 ? (
        <Empty>{view.q ? `No instrument matches “${view.q}” in this window.` : "No instruments in this window."}</Empty>
      ) : (
        <>
          <InstrumentTable
            kind={feed.kind}
            items={instruments.data.items}
            sort={sort}
            desc={view.desc}
            selected={selectedKey}
            onSort={(key) => view.set({ sort: key, desc: key === sort && view.desc ? "0" : null, page: null })}
            onOpen={(p, ccy) => view.set({ isin: p.isin, series: p.series === null ? null : String(p.series), ccy })}
          />
          <Pager page={view.page} total={instruments.data.total} size={PAGE} onPage={(p) => view.set({ page: String(p) })} />
        </>
      )}
      <InstrumentPanel
        key={selectedKey ?? ""}
        feed={feed}
        scope={scope}
        pick={pick}
        currency={currency}
        row={selected}
        interval={view.interval}
        onInterval={(iv) => view.set({ iv })}
        onClose={() => view.set({ isin: null, series: null, ccy: null })}
      />
    </>
  );
}

/** The feed's rows as published, one page; asked for only while this tab is shown. */
function RowsView({ scope, cursor, onCursor }: { scope: Scope; cursor: string | null; onCursor: (cursor: string | null) => void }) {
  const rows = outcome(useRows(scope, null, null, cursor));
  const glossary = useGlossary();
  if (rows.state === "error") return <Empty>Could not load rows: {rows.message}</Empty>;
  if (rows.state === "loading") return <Empty>Loading rows…</Empty>;
  return (
    <>
      <RawTable data={rows.data} glossary={glossary.data} />
      <CursorPager page={rows.data} onCursor={onCursor} />
    </>
  );
}

function SummaryStats({ kind, s }: { kind: Feed["kind"]; s: Summary }) {
  const top = s.by_currency?.[0];
  const others = (s.by_currency ?? []).slice(1, 4);
  const venues = (s.by_venue ?? []).slice(0, 3);
  return (
    <div className="grid grid-cols-2 gap-(--block-gap) md:grid-cols-4">
      <Stat label={kind === "pre" ? "Quote updates" : "Trades"} value={count(s.rows)} />
      <Stat label="Instruments" value={count(s.instruments)} />
      {kind === "post" ? (
        <>
          <Stat
            label="Notional"
            value={top ? `${compact(top.notional)} ${top.currency ?? ""}` : "–"}
            sub={others.length ? others.map((c) => `${compact(c.notional)} ${c.currency ?? ""}`).join(" · ") : undefined}
          />
          <Stat label="Venues" value={count(s.by_venue?.length)} sub={venues.map((v) => `${v.venue ?? "?"} ${compact(v.trades)}`).join(" · ")} />
        </>
      ) : (
        <>
          <Stat label="First update (UTC)" value={clock(s.first, false)} />
          <Stat label="Last update (UTC)" value={clock(s.last, false)} />
        </>
      )}
    </div>
  );
}
