# market-store

This workspace crate owns the PostgreSQL adapter. The Rust API is internal.
The stored format starts at v2 and follows [the storage design](../../../docs/DESIGN.md#5-storage).

## Apply the schema

Run `market_store::migrate(&mut client)?` as an explicit step with a connected
`postgres::Client`. The caller supplies the connection and its security settings.
Use PostgreSQL 17 with TimescaleDB in `public` (CI uses 2.32.3). The migration
login needs permission to install the extension if absent, create schemas,
tables and roles, and own TimescaleDB policy jobs. Keep it separate from
application logins. Use an empty database or one with the prototype installed.

The runner serializes migrations with a transaction advisory lock, checks the
ordered versions and SHA-256 digests in `ingestion.schema_version`, then commits
pending DDL and history together with synchronous commit enabled. Retry after an
unknown commit outcome. Add a new numbered entry for changes to the format.
Never edit the files of an applied migration.

| Schema | Contents |
| --- | --- |
| `ref.event_series` | Numeric series by feed and venue/book or scheme/identifier/MIC/currency. The prototype's `ref.series` includes notation and cannot represent both keys. Its links stay separate. |
| `ingestion` | File identity, receipt and availability, reviewed replacements, batches, heads, affected ranges, seals, coverage, errors and work queues. |
| `market` | Quotes by distribution, trade reports by publication (execution if missing), late rows by receipt, trade revisions and the sparse execution-day map. |
| `serving_v2` | Latest state, minute bars and summaries, independent of the prototype's `serving` tables. |

For a source row, join `ingestion.source_rows` to `ingestion.file_versions` on
`file_version_id` for the header, file clocks and availability method. The view
reads the original lines from the three hypertables. The writer must claim a
file once and check unique line numbers in staging. It assigns batch numbers
under a lock on `ingestion.heads`, in the transaction that advances `ingested`.
The projector advances `projected` with its serving writes. NULL means no batch yet.

For event predicates, supply `chunk_time` as `market.floor_micros(ns)` for the
partition clock. Keep all original nanoseconds, including a null publication
time. For replay order use the original clock, `source_sequence NULLS FIRST`,
file version and line. The one-day event and bar chunks move to columnstore
after a day. There is no automatic retention policy.

## Access

Grant each application login only its group role, for example
`GRANT markets_read TO example_reader;`. The first migration reserves four
cluster-wide role names and refuses pre-existing roles with those names.

| Role | Access beyond reading the store |
| --- | --- |
| `markets_read` | None |
| `markets_ingest` | Append events and lineage, maintain work and projections, advance ingestion and projection heads |
| `markets_publish` | Advance the verified head |
| `markets_evict` | Call `market.drop_chunks(target, before_time, after_time)` for event and minute bar hypertables |

The last function delegates a bounded TimescaleDB drop to the owner without
giving the caller ownership. For example, after checking archive coverage and
leases, use `SELECT market.drop_chunks('market.quote_events', '2025-01-02 00:00Z', '2025-01-01 00:00Z');`.
The caller owns those safety checks. The migration does not schedule eviction.

## Tests

From `rust/`, run `cargo test --locked -p market-store -- --nocapture` with
`MARKETS_TEST_DATABASE_URL` pointing to an empty, disposable TimescaleDB
database with administrative access. The suite rolls back its changes.
An unset variable skips the database test. An empty value, a connection error
or a migration failure fails it.
