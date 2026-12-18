# markets-core

Building blocks for a market data platform that records delayed exchange data event by event,
serves it to an explorer in milliseconds, and replays it for research exactly as it was known at
any moment. Written in Rust, with a Python package for research.

> **Status: design and skeleton.** The crates below exist as boundaries with their contracts
> written down; their code arrives release by release. The design they implement is
> [docs/DESIGN.md](docs/DESIGN.md). Until 1.0 there is no stable API.

The first feed adapter targets [LSEG Delayed Market Data](https://dmd.lseg.com/) (DMD): MiFID
pre-trade (top of book) and post-trade (trade reports) files, published once a minute with a
15-minute delay. Nothing in the core depends on that source: a feed is an adapter behind an
interface. Check the terms of any data source you connect; this project ships no market data.

| Crate | Responsibility |
|---|---|
| [`market-core`](rust/crates/market-core/README.md) | Identities, clocks, exact prices and quantities, units, quote and trade events. No I/O. |
| [`market-ingest`](rust/crates/market-ingest/README.md) | Feed adapters: discovery, download, durable landing of the original bytes, parsing and validation. |
| [`market-store`](rust/crates/market-store/README.md) | PostgreSQL with TimescaleDB: schema, bulk COPY, the batch ledger, the serving tables. |
| [`market-engine`](rust/crates/market-engine/README.md) | Quote state, trade lifecycles and corrections, incremental bars and summaries, replay. |
| [`market-query`](rust/crates/market-query/README.md) | One request model (series, range, basis, knowledge cutoff, version) routed across the recent store and the archive. |
| [`market-py`](rust/crates/market-py/README.md) | Python bindings: `latest`, `bars`, `events`, `snapshot`, `replay`, returning Arrow. |

## Quick start

There is nothing to run yet. To build and test the workspace:

```sh
git clone https://github.com/white07S/markets-core && cd markets-core/rust
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

`rust/rust-toolchain.toml` pins the toolchain; [rustup](https://rustup.rs) fetches it on first
use.

## How it works

```text
 feed files ──▶ market-ingest ──▶ original bytes kept (SHA-256, fsync, rename)
                     │
                     ▼ typed batches
                market-store ── one transaction: events + file version + batch ──▶ ingestion head I
                     │
                     ▼ committed batches, in order
                market-engine ── latest state, minute bars, day summaries ─────▶ visible head Q
                     │
       nightly ──────┴──▶ archive (DuckLake: Parquet + catalog), verified ───────▶ release head B
                                                                       B ≤ Q ≤ I
                market-query ── reads the recent store, the archive, or a release plus the tail
```

- **Every source event is kept once**, with its file version and line, so a batch can be replayed
  and an answer traced to the bytes it came from.
- **Several clocks per event**: when it happened, when it was published, when it was distributed,
  when it was received, and when a strategy could first have used it. Research asks with a
  knowledge cutoff, and never sees what was not yet known.
- **Exact numbers**: prices and quantities are decimals with declared units, never floats.
- **Reads are prepared when data arrives**: the latest quote per series, minute bars that roll up
  into any longer bar, and day summaries, so a dashboard reads a few rows.
- **The archive is published, verified, then trusted**: local data is deleted only after a
  verified release holds it.

The full design, with its reasons and its open questions, is [docs/DESIGN.md](docs/DESIGN.md).

## Configuration

None yet. Each component will take a validated configuration file with documented defaults; the
options will be listed here, with a minimal and a full example under `examples/`, checked in CI.

## Deployment

Nothing to deploy yet. The intended shape is two long-running processes (the Rust engine, and a
web API of your choice reading the serving tables) plus a scheduled archive job, on one machine
with PostgreSQL 17 or later and TimescaleDB 2.2x, and an S3-compatible bucket for the archive.
Systemd and Docker Compose examples will come with the engine.

## Extending

The extension points planned in the design:

- **Feed adapters** (`market-ingest`): discover files, fetch bytes, map a header to typed events.
- **Identifier resolvers** (`market-core` port): map a source identifier (an ISIN, say) to a name
  and listing, from any reference data service.
- **Archive targets** (`market-query`): where verified releases live.

Each will have a written contract and a test suite any implementation can run against itself.

## Versioning

Semantic versions, `v0.x.y` until the API is declared stable; a minor version may change any
public item until then, and [CHANGELOG.md](CHANGELOG.md) says how. Depend on a release tag:

```toml
[dependencies]
market-core = { git = "https://github.com/white07S/markets-core", tag = "v0.1.0" }
```

## Licence

Licensed under the Apache License, Version 2.0 (see `LICENSE` and `NOTICE`).
