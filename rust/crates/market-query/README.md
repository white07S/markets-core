# market-query

Answers a request without the caller knowing where the data lives
([the design](../../../docs/DESIGN.md#8-the-request-model-and-routing)). Route A, the recent
store, is in place; releases of the archive (routes B and C) are still to come.

## The request

| Part | Type | Meaning |
| --- | --- | --- |
| series | `SeriesSet` | One to 1 000 series ids, each once. |
| range | `TimeRange` | A half-open UTC range `[start, end)`, on the basis's time. |
| basis | `Basis` | `Effective`: trades that count once corrections are resolved, by execution time (publication time when there is none). `AsPublished`: every report by publication time (execution time when there is none), cancellations and amendments included, each with its status. Quotes have one time, their distribution, and no corrections: both bases give the same quotes. |
| knowledge | `Knowledge` | `Latest`, or `Cutoff { at, estimates }`: only rows whose file was available (`available_at`) by `at`, inclusive. `Estimates::Admit` takes an availability estimated by a rule as the availability; `Estimates::Exclude` admits only observed ones, since an estimate may be early. |
| version | `Version` | `Visible`: the visible revision when the request is read (head Q and the reviews recorded). `Pinned(revision)`: a revision an answer named, or any batch up to Q with at most the reviews recorded. |

Every answer names the revision it is as of (`Answer::revision`): its last batch and the
number of reviews of replaced files recorded by then. A review recorded while the ingestion
head is at batch `n` counts from `n`, so the batch alone would not fix an answer; the pair
does. Pinning it with `Version::Pinned` gives the same answer later, whatever has been
committed or reviewed since.

**Point in time.** A cutoff never returns a row that was not available by it, and corrections
are resolved over the rows that were: a cancellation published after the cutoff does not
withdraw a trade before it. One version of a file counts at a time, as the projector keeps it:
the reviews that count link a file's versions into a chain, and the chain counts its last
version available by the cutoff, so a replacement takes over only from its own availability and
a version left out (an excluded estimate) never lets two versions count. The rules are
`market_engine::knowledge`'s.

## Asking

With a `postgres::Client` that has the `markets_read` role:

```rust
use market_core::{SeriesId, UtcNanos};
use market_query::{
    Basis, Cutoff, Estimates, Knowledge, RecentStore, Request, Resolution, SeriesSet, TimeRange, Version,
};

let request = Request {
    series: SeriesSet::new([SeriesId::new(7)?])?,
    range: TimeRange::new(UtcNanos::from_nanos(start), UtcNanos::from_nanos(end))?,
    basis: Basis::Effective,
    knowledge: Knowledge::Cutoff(Cutoff { at: UtcNanos::from_nanos(decision), estimates: Estimates::Exclude }),
    version: Version::Visible,
};
let mut store = RecentStore::new(&mut client);
let bars = store.trade_bars(&request, Resolution::minutes(5)?)?;
// Ask again as of the same revision:
let again = Request { version: Version::Pinned(bars.revision.expect("a batch is visible")), ..request };
```

| Call | Answer |
| --- | --- |
| `trade_bars(&request, resolution)` | Effective trade bars by series, start and key (unit, notation, venue), rolled up from minutes to `resolution` (whole minutes dividing a day). The range must be on the resolution; the basis must be `Effective`. |
| `quote_bars(&request)` | Quote minute bars by series, minute and key. The range must be on minutes. |
| `trades(&request)` | Trade reports in time order, each with its status, batch and availability (instant and method). |
| `quotes(&request)` | Quotes in the ordering key, each with its batch and availability. |
| `latest_trades(&request)` | The effective report of each series published last among the request's trades on its basis (by the ordering key, as the projector keeps its latest trade), by series. |
| `latest_quotes(&request)` | The last quote of each series among the request's (by the ordering key), by series. |

Each call reads in one snapshot of its own, so the rows and the revision it names agree. Trade
bars come from the serving tables when they hold exactly the answer: as of the visible revision,
with every review that counts by Q applied by the projector, and a cutoff that admits every
version committed in the series' feeds or named a replacement by a review (a refused file has
no batch but still replaces). Otherwise the events are read and the rules applied for the request. Both
give the same bars; `Answer::read` says which was used.

Refusals (`QueryError`): an invalid request (`Request`), a series that does not exist
(`UnknownSeries`), a pinned revision not yet visible (`NotVisible`), a bar sum beyond 28 digits
(`Bar`), a source that left out a version of a replacement chain (`IncompleteSource`), and a
failed read (`Source`, retrying may succeed). Before any batch is visible, a request for
`Version::Visible` has an empty answer without a revision.

## Extending: sources

A `Source` finds rows: trade reports by series and time with every report of their chains,
quotes, and what decides whether each file version counts, for every version of their
replacement chains. `compute` applies the rules over
whatever a source read, so a release of the archive, or a release plus the recent tail, gives
answers by the same rules. The recent store's snapshot (`market_store::recent::Snapshot`) is a
source.

## Not yet

- A universe (every series of a feed or a venue) instead of a list of series.
- Columns, adjustment policy, rule and calendar versions, and completeness requirements: each
  rule has one version today, and coverage is read apart (`market_store::coverage`).
- Paging of raw rows; a request is bounded by its series and range only.
- Quote bars longer than a minute.
- Routes B and C, the archive's releases and the lease that protects them.
- An HTTP surface.
