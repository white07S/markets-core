# market-query

Answers a request without the caller knowing where the data lives
([the design](../../../docs/DESIGN.md#8-the-request-model-and-routing)). The rows of batches up
to the release head B can be read from the archive's verified release and the later ones from
the recent store (routes B and C); the answer is the same wherever B is. An archive is anything
that implements `Archive` (see [Extending](#extending-sources-and-the-archive));
[`market-archive`](../market-archive/README.md)'s `Lake` reads the releases `markets-archive`
publishes.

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
    Basis, Cutoff, Estimates, Knowledge, Request, Resolution, SeriesSet, Store, TimeRange, Version,
};

let request = Request {
    series: SeriesSet::new([SeriesId::new(7)?])?,
    range: TimeRange::new(UtcNanos::from_nanos(start), UtcNanos::from_nanos(end))?,
    basis: Basis::Effective,
    knowledge: Knowledge::Cutoff(Cutoff { at: UtcNanos::from_nanos(decision), estimates: Estimates::Exclude }),
    version: Version::Visible,
};
let mut store = Store::new(&mut client); // or Store::with_archive(&mut client, archive)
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
bars come from the serving tables when they hold exactly the answer: the revision the tables are
at (Q and the reviews the projector applied, `recent::Heads::serving`) has the answer's batch and
the reviews that count at it, and a cutoff admits every
version committed in the series' feeds or named a replacement by a review (a refused file has
no batch but still replaces). Otherwise the events are read and the rules applied for the request. Both
give the same bars; `Answer::read` says which was used.

## Routing by the release head B

`Store::new` reads every row from the recent store (route A). `Store::with_archive` takes an
`Archive` as well. In the request's snapshot it reads B (`ingestion.heads.verified`, advanced
by `markets-archive`) with Q and the reviews, opens the release whose last batch is B, and
reads:

| Rows | From |
| --- | --- |
| Trade reports and quotes of batches up to B | the release |
| Trade reports and quotes of batches B+1 up to the revision's batch | the recent store |
| File versions and reviews, which decide what counts | the recent store, which keeps them |

A revision at or before B reads its rows from the release alone (route B). A revision after B
reads the release plus the tail (route C). Before the first release is verified, every row
comes from the recent store. Trade reports are found by series and time on each side, and
then every report of their chains (feed and transaction id) on both sides. A cancellation in
the tail of a trade in the release, published outside the range asked, is therefore still
applied. The rules then run once over everything read. `Answer::released` names the release
read (its last batch), or is absent when every row came from the recent store.

- **No other release in its place.** `Archive::release(B)` returns the release ending at B
  or fails. An older release would leave batches out; a newer one would count them twice.
  The request then fails with `QueryError::Source(RouteError::Archive(_))`. It does not fall
  back to the recent store, which may no longer hold the rows.
- **After eviction** (`markets-evict`), the recent store no longer holds the event rows of the
  days it dropped, all in batches up to B. With an archive, those batches come from the
  release, so every answer is the one given before. Without one (`Store::new`), a request that
  reads a batch up to the last one evicted fails with
  `QueryError::Source(RouteError::Recent(ReadError::Evicted(batch)))` rather than answer
  without its rows. A request's snapshot holds an eviction back until it ends.
- **Trade bars from the serving tables** are used on route A only. With a release, bars are
  computed from the rows read.

Refusals (`QueryError`): an invalid request (`Request`), a series that does not exist
(`UnknownSeries`), a pinned revision not yet visible (`NotVisible`), a bar sum beyond 28 digits
(`Bar`), a source that left out a version of a replacement chain (`IncompleteSource`), and a
failed read (`Source`, retrying may succeed; `RouteError` says whether the archive or the recent
store failed). Before any batch is visible, a request for
`Version::Visible` has an empty answer without a revision.

## Extending: sources and the archive

- `Rows` finds the rows of a range of batches (`Batches`, after one batch up to another):
  trade reports by series and time, every trade report of given chains (feed and transaction
  id) whatever its series and time, and quotes by series and time. Reports and quotes of every
  version, counted or not.
- `Source` is `Rows` plus what decides whether each file version counts, for every version of
  their replacement chains. The recent store's snapshot (`market_store::recent::Snapshot`) is a
  source.
- `Archive` opens one verified release by its last batch; the release is `Rows`. It returns
  that release or an error, never another release.
- `Routed` puts a release and a source together at B. `compute` applies the rules over
  whatever it reads, so any source, routed or not, gives answers by the same rules.

The tests hold the contract in memory (`tests/common/memory.rs`). A property test
(`tests/route.rs`) checks that routing at any B gives the recent store's answer. It covers
every revision, cutoff, range and basis, with correction chains on both sides of B, and with
the recent store either keeping or no longer holding the released batches.

## Not yet

- A universe (every series of a feed or a venue) instead of a list of series.
- Columns, adjustment policy, rule and calendar versions, and completeness requirements: each
  rule has one version today, and coverage is read apart (`market_store::coverage`).
- Paging of raw rows; a request is bounded by its series and range only.
- Quote bars longer than a minute.
- The lease that keeps a release's files from cleanup while it is read. Nothing cleans them up
  yet; a reader's snapshot already holds an eviction of the recent store back.
- A fallback to the recent store when the archive cannot be read and the rows are still local
  (`ingestion.evictions` says which days are not).
- An HTTP surface.
