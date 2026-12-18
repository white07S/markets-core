# market-engine

The financial rules, in one place, used alike by live projection and historical replay.

## What it will hold

- **Quote state** per series: withdrawals, validity, time-weighted spread over valid intervals.
- **Trade lifecycles**: as-published and effective views, amendment and cancellation chains at a
  knowledge cutoff (§6).
- **Bars and summaries**: minute bars with sufficient statistics (OHLC with ordering keys, counts,
  eligible quantity, Σ price × quantity, turnover, coverage), rolled up into any longer bar; day
  summaries per feed, instrument, venue and currency.
- **Replay**: apply committed batches in order to rebuild any state.

## Rules

- Pure functions over `market-core` types: no I/O, time as an argument.
- One owner per metric: a value computed here is never recomputed elsewhere.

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
| `markets_projection_lag_batches` | I − Q. The ledger has one pair of heads, so this value is the same for every feed. Use `max` across feeds. |

`metrics::HeadReader` supplies both heads in one read. A missing head means
zero batches. A read failure or Q above I fails the scrape. The scheduler
supplies discovery and queue observations. Read committed files and heads
after recovery, in one snapshot with the [store reader](../market-store/README.md#read-coverage).
The binary owns the clock, HTTP listener and scrape deadline.
