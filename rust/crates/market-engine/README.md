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
