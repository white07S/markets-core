# market-engine

The financial rules, in one place, used alike by live projection and historical replay.

## What it holds

- **Trade lifecycles** (`lifecycle`): the rule `echo-tid-chain` v1 for feeds whose
  cancellations and amendments repeat the transaction id of the report they change. See below.
- **Bars** (`bars`): trade and quote minute bars with sufficient statistics (OHLC with the
  times of the first and last priced row, counts, quantity, priced quantity, Σ price × quantity,
  cash turnover), `TradeBar::merge` to roll minutes up into any longer bar, and day breakdowns
  per venue and per currency.
- **Point-in-time knowledge** (`knowledge`): which file versions count as of a batch and a
  knowledge cutoff, and the statuses trade chains resolve to over the reports that count. See
  below.
- **Coverage** and **metrics**, below.

Still to come: seeding a quote window from the last valid quote where the session allows, and
day summaries per instrument once series are linked to instruments.

## Trade lifecycles: `echo-tid-chain` v1

`lifecycle::resolve(&chain)` gives each report of one chain (one feed and transaction id) its
`TradeStatus`. Reports are applied in publication order, so the result depends only on the set
held: a report that arrives late is placed where it was published, and the chain is resolved
again.

| Chain state | New | Cancel | Amend |
| --- | --- | --- | --- |
| no original yet | effective; live | orphan | orphan |
| live version | full details of a `VOLO` report without a quantity (old one superseded), else unresolved | equal on the line: version cancelled, this one a cancellation; else unresolved | unresolved |
| withdrawn | unresolved | unresolved | effective; live |

A cancellation must repeat the live version on the whole line apart from its publication and
distribution times, sequence and lifecycle mark (`CANC`, or the `AMND` of an amended version).
Orphan and unresolved reports are kept as observed and excluded from every effective figure; a
mismatch is never guessed. Reports without a transaction id are always effective.

## Bars

A trade bar holds the effective reports of one series in the minute of their execution time
(publication time when there is none), per price unit (the currency as reported), notation and
venue of execution. VWAP over any interval is `price_quantity / priced_quantity` of the merged
bars; a report without a price adds to neither. Cash turnover is Σ price × quantity for monetary
(`MONE`) prices only. A quote bar holds the quotes of one series by distribution time; the mid
and the time-weighted spread use valid quotes only (both sides, one unit and notation, offer not
below bid), each held until the series' next quote or the end of the minute. A valid quote whose
spread, mid, or spread held for up to a minute needs more than 28 digits cannot be measured
exactly (`bars::measurable`): the bars leave it out, as if it was not published. Its status
(`QuoteStatus`) is decided by comparing its sides, so it still has one.

## Rules

- Pure functions over `market-core` types: no I/O, time as an argument.
- One owner per metric: a value computed here is never recomputed elsewhere.

## Point-in-time knowledge

An answer is as of a `Revision` (the system's knowledge: the last batch included and the number
of reviews of replaced files recorded by then) and under a `Knowledge`: `Latest`, or a
`Cutoff { at, estimates }` (the market's). A cutoff admits a row when its file version's
`available_at` is not after `at`. An availability estimated by `dmd-minute-plus-delay` may be
early, since a later listing cannot be excluded: `Estimates::Admit` takes the estimate as the
availability, `Estimates::Exclude` admits only observed ones.

`knowledge::counted(&versions, revision, &knowledge)` gives the versions whose rows count. A
review counts at a revision when it was recorded by then and counts from a batch it includes;
the reviews that count link the versions of a logical file into chains. Only a chain that
starts at the first version of its file counts, and it counts one version at most: its last
that was available. Versions in a chain that starts elsewhere are held, so two versions of one
file never count at once, whatever order the reviews were recorded in. Before a replacement was
available, the version it replaces is what could be used; a version left out never lets two of
one file count. With `Latest` this is the projector's rule. The caller gives every version of
the chains concerned; one missing is an error.

`knowledge::statuses(&reports)` resolves every chain (feed and transaction id) among the
reports given with `echo-tid-chain` v1. Given only the reports that count, a correction
published after the cutoff withdraws nothing before it.

## Coverage and freshness

`coverage::coverage_of` takes the minute files of one feed on one UTC day.
The observed session runs from the first file through the last, inclusive.
There is no assumed schedule before or after it. A day without files has no
endpoints and zero expected minutes. Times and both endpoints of each gap are
UTC minutes since midnight.

A file with data lines counts as seen even when every line was rejected.
A header alone confirms an empty minute. If multiple files or versions cover
the same minute, any evidence of lines wins. A missing minute has no file.
Each consecutive run of missing minutes forms one gap, and
`seen + empty + missing = expected`.

### Prometheus metrics

`metrics::render` returns Prometheus text for the caller to serve with
`Content-Type: text/plain; version=0.0.4; charset=utf-8`. All series are gauges
with one label, for example `markets_gaps{feed="example-pre"} 2`. Supply the
current UTC day for a live scrape. Day counts reset at midnight without adding
a date label.

| Name | Value per feed |
| --- | --- |
| `markets_discovery_lag_seconds` | Seconds since the most recent successful catalogue read, including an empty response. Failed reads leave the time unchanged. `NaN` until the first success of this run, zero if the clock moved backwards. |
| `markets_gaps` | Runs of missing file minutes in the observed session. |
| `markets_missing_minutes` | Total minutes in those runs. |
| `markets_rejections` | Rejected rows across committed minute file versions for the day. |
| `markets_queue_bytes` | Bytes queued or being parsed and committed, excluding downloads waiting for admission. |
| `markets_originals_pending` | File versions of the feed whose original has no verified copy in object storage yet (all of them while no bucket is configured). |
| `markets_originals_oldest_pending_seconds` | Seconds since the oldest of them was received; 0 when none is pending, and when the clock moved backwards. |
| `markets_projection_lag_batches` | I − Q. The ledger has one pair of heads, so this value is the same for every feed. Use `max` across feeds. |

`metrics::HeadReader` supplies both heads in one read. A missing head means
zero batches. A read failure or Q above I fails the scrape. The scheduler
supplies discovery and queue observations. Read committed files and heads
after recovery, in one snapshot with the [store reader](../market-store/README.md#read-coverage).
The binary owns the clock, HTTP listener and scrape deadline.
