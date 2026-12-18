# market-py

The Python face of markets-core, built with PyO3 when the query layer exists.

## What it will hold

- `latest`, `bars`, `events`, `snapshot`, `replay`, each returning Arrow record batches
  usable from Polars, pandas or NumPy without a Python object per row.
- A run record: release, tail, knowledge rules, series, coverage, calendar, code revision and an
  output digest, so a result can be reproduced.

## Rules

- The interpreter is released during heavy work on owned buffers.
- No calculation is reimplemented in Python: it calls `market-engine`.
