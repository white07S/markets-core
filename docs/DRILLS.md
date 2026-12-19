# Failure drills

Each drill breaks one thing on purpose and checks the outcome
[DESIGN.md, section 12](DESIGN.md#12-operating-limits-and-failure-behaviour) promises. They run
the real engine (`markets-engine`, in process or as its own process) against TimescaleDB and a
stand-in DMD feed on the loopback interface, so they need no network and no Docker. CI runs
each as a job of its own (`drills` in [`.github/workflows/ci.yml`](../.github/workflows/ci.yml)),
on every pull request.

| Drill | What breaks | What must hold |
|---|---|---|
| `archive_unavailable` | the S3 endpoint refuses every connection during the nightly `markets-archive` run | ingestion and warm reads continue; the run fails with B unchanged, so nothing can be evicted |
| `database_unavailable` | the database goes away while the feed publishes new files | verified bytes wait in the landing area up to its limit; once the database is back, each file is committed once |
| `restart_mid_batch` | the engine is killed (SIGKILL) halfway through a commit, then halfway through a projection | no file is lost or committed twice; freshness is reported only once the committed state is recovered |
| `corrupted_landing_file` | kept files are damaged on disk while the engine is stopped | a damaged file is refused and kept for review; no figure changes; the engine still becomes ready |

## Running them

They are `#[ignore]`d tests in
[`rust/crates/market-service/tests/drills.rs`](../rust/crates/market-service/tests/drills.rs),
run by name:

```sh
export MARKETS_TEST_DATABASE_URL=postgresql://postgres:postgres@127.0.0.1:5432/postgres
cd rust
cargo test -p market-service --test drills -- --ignored --exact database_unavailable
```

`MARKETS_TEST_DATABASE_URL` names a TimescaleDB server where a drill may create and drop the
database `markets_engine_test`, the store's roles (`markets_ingest`, `markets_read`,
`markets_publish`, `markets_evict`) and two logins; it refuses a cluster where any of them
exists. A drill asked for without it fails rather than skips. Run together (`-- --ignored`),
the drills take turns.

`archive_unavailable` also runs `markets-archive`: set `MARKETS_DRILL_ARCHIVE` to its path, with
the DuckDB extensions installed beforehand:

```sh
(cd python && uv sync && uv run markets-archive --install-extensions)
export MARKETS_DRILL_ARCHIVE=$PWD/python/.venv/bin/markets-archive
```

## What each drill does

### Archive unavailable

The engine takes in two files (I = Q = 2); their batches are then dated a day back, so that the
nightly run has closed batches to publish. `markets-archive` runs with an S3 endpoint where
nothing listens, while the feed publishes a third file. The drill checks that:

- the run exits 1 and says B is unchanged (`ingestion.heads.verified` stays empty);
- the engine commits and projects the third file meanwhile (I = Q = 3) and stays ready;
- the query layer (`market_query::Store`, as the `markets_read` role) answers every quote
  and trade of the three files;
- every event row is still in the store.

Eviction is not implemented yet ([DESIGN.md, section 9](DESIGN.md#9-the-archive-publish-verify-then-evict)).
It may only drop what a verified release covers, and the release head B is what says so; the
drill therefore checks that B does not move while the archive is unavailable.

### Database unavailable

The engine runs with its database behind a proxy in the drill. After the first two files are
committed and projected, the proxy closes every session and refuses new ones, and the feed
publishes six more files of the same size. The waiting limit is set to two and a half files,
with one download at a time. The drill checks that:

- `/readyz` answers `503 database unavailable` and `/livez` stays `200`;
- the landing area settles with at least one and fewer than six new files, their bytes summing
  to at most the limit plus one file (a download already started), each byte-identical to what
  the feed served; the other files stay in the feed's catalogue;
- nothing is committed meanwhile;
- once the proxy lets sessions through again, all eight files are committed and projected
  (I = Q = 8), each once, with each file's rows once, and the engine is ready again.

The limit is the option `collector.waiting_mib` (default 4096): once the kept files the engine
holds uncommitted reach it, no new file is downloaded until commits make room. While the
database is away, the landing area grows by at most that much plus one file per concurrent
download.

### Restart mid-batch

The engine runs as its own process, so the drill can kill it with SIGKILL, and the drill holds
locks that stop it at chosen points.

1. **Mid-commit.** The drill holds the writer lock (`ingestion.heads` for update); the engine
   keeps both files, stages one commit's rows and waits for the lock. It is killed there. The
   store holds no batch and no file version: an aborted commit advances nothing.
2. **Mid-projection.** Restarted while the writer lock is still held, the engine reports
   `recovering` on `/readyz`, and `/metrics` answers `503 recovering`. The drill then locks a
   serving table (`serving_v2.series_minute`) and releases the writer lock: a file commits, and
   the projector waits with its batch half written. (A projector stopped there can also hold up
   the next commit, so I is 1 or 2.) `/readyz` and `/metrics` still answer `503`. The engine
   is killed there; Q is left empty.
3. **Free restart.** The first time `/metrics` answers `200`, I = Q = 2 already: freshness
   (discovery lag, gaps, missing minutes) is reported only after recovery. Each file has one
   version and one batch, each source row appears once, and the query layer answers every row
   once.

### Corrupted landing file

The engine takes in two files and stops. The drill then damages the landing area in three ways
and restarts the engine:

- a committed file whose bytes changed (one price): read back as a new version of the same
  file, committed (batch 3) and **held** (`market.uncounted_versions`) until a review names it
  the replacement; every figure leaves it out;
- a committed file turned to garbage: a new version **refused** with its reason
  (`ingestion.processing_errors`) and no batch;
- a second version `<name>.<sha256>` whose bytes do not match the digest in its name: refused
  before the ledger, reported once in the round's log (stage `Corrupt`), and not offered again
  until the next start.

The drill checks that the engine becomes ready (a damaged file does not hold up recovery), that
the query layer's answers are exactly those of before the damage, and that every damaged file is
still in the landing area, byte for byte as the drill left it. Nothing in the landing area is
ever deleted or rewritten by the engine; reviewing a held version is recording it in
`ingestion.replacements`.
