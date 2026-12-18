# market-store

Everything that touches PostgreSQL.

## What it will hold

- **Migrations** for the `reference`, `ingestion`, `market` and `serving` schemas of the
  design (§5), with hypertables, columnstore settings and indexes.
- **The commit path**: binary COPY into session-local staging, then one transaction that claims
  the file version, takes the next batch number, routes late rows, writes lineage and advances the
  ingestion head I.
- **The projection path**: write changed serving rows and advance the visible head Q atomically.
- **Roles**: separate roles for ingestion, reads, archive publication and eviction.

## Rules

- Tests run against a real PostgreSQL with TimescaleDB (a container in CI), never a mock.
- No business rule lives here: it stores what `market-engine` decides.
