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
| `eviction_interrupted` | `markets-evict` is killed (SIGKILL) halfway through dropping a day | the day is whole again and nothing is recorded; the next run evicts it; every answer read through the archive is unchanged, and the store alone refuses rather than answer without the rows |
| `eviction_restored` | a report for a day already evicted arrives | the projector stops before it and projects nothing over the missing rows; `markets-evict --restore` puts the day back, the projector takes the report, the serving tables match the events, and the store and the archive answer alike; once released, the day is evicted again |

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

`archive_unavailable`, `eviction_interrupted` and `eviction_restored` also run
`markets-archive`: set `MARKETS_DRILL_ARCHIVE` to its path, with the DuckDB extensions installed
beforehand; the eviction drills run `markets-evict` too, from `MARKETS_DRILL_EVICT`:

```sh
(cd python && uv sync && uv run markets-archive --install-extensions)
export MARKETS_DRILL_ARCHIVE=$PWD/python/.venv/bin/markets-archive
export MARKETS_DRILL_EVICT=$PWD/python/.venv/bin/markets-evict
```

## What each drill does

### Archive unavailable

The engine takes in two files (I = Q = 2); their batches are then dated a day back, so that the
nightly run has closed batches to publish. `markets-archive` runs against an S3 stand-in in the
drill that takes the run's first upload and hangs. The drill checks that:

- the run reaches S3: the stand-in sees a `PUT` under `archive/data/` (a run that failed
  earlier, at its catalog say, does not pass);
- while that upload hangs, the feed publishes a third file, the engine commits and projects it
  (I = Q = 3) and stays ready, and the query layer (`market_query::Store`, as the
  `markets_read` role) answers every quote and the exact trades of the three files; the run is
  still blocked when all this is checked;
- once the stand-in fails every request, the run exits 1 and says B is unchanged
  (`ingestion.heads.verified` stays empty), naming the failed upload;
- every event row is still in the store.

Eviction ([DESIGN.md, section 9](DESIGN.md#9-the-archive-publish-verify-then-evict)) may only
drop what a verified release covers, and the release head B is what says so; the drill therefore
checks that B does not move while the archive is unavailable.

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
2. **Stopped during recovery.** Restarted while the writer lock is still held, the engine
   reports `recovering` on `/readyz`, and `/metrics` answers `503 recovering`. It is then sent
   SIGTERM: it stops after its round, whose commits wait, and serves its endpoints meanwhile;
   `/readyz` says `stopping`, and `/metrics` still answers `503 recovering` (no freshness from a
   start that never recovered). It is killed there.
3. **Mid-projection.** Restarted once more with the lock still held, then the drill locks a
   serving table (`serving_v2.series_minute`) and releases the writer lock: a file commits, and
   the projector waits with its batch half written. (A projector stopped there can also hold up
   the next commit, so I is 1 or 2.) `/readyz` and `/metrics` still answer `503`. The engine
   is killed there; Q is left empty.
4. **Free restart.** The first time `/metrics` answers `200`, I = Q = 2 already: freshness
   (discovery lag, gaps, missing minutes) is reported only after recovery. Each file has one
   version and one batch, each source row appears once, and the query layer answers every quote
   once and exactly the file's five trades. The interrupted projection was redone: the serving
   tables hold what the events say (`latest_quote` and `latest_trade` are the series' latest
   events as the query layer finds them; `series_minute` and `trade_minute` count the events
   per series and minute), so a recovery that moved Q without writing the rows fails here.

### Corrupted landing file

The engine takes in two files and stops. The drill then damages the landing area in four ways
and restarts the engine:

- a committed file whose bytes changed (one price);
- a file kept while the database was away (the drill keeps it as the engine does) and never
  committed, whose bytes changed the same way: nothing but the landing area knows what it was;
- a second version `<name>.<sha256>` whose bytes do not match the digest in its name;
- a file the feed delivers as garbage, kept as delivered.

The first three are **refused before the ledger**: reported once in the round's log (stage
`Corrupt`) and not offered again until the next start. The landing area holds the digest of
every first version it keeps, in a record of its own (`<originals>/.sha256/<feed>/<date>/<name>`,
written before the file's link, so no first version is visible without one; a keep whose
record cannot be written keeps nothing), and a file whose bytes no longer match it is refused;
an alternate version's digest is in its name. A record that cannot be read for the moment is a
storage error, tried again each round, not damage. The garbage is committed as **refused**, with its
reason (`ingestion.processing_errors`) and no batch.

The drill checks that the engine becomes ready (a damaged file does not hold up recovery), that
no batch and no version came of the damaged files, that the query layer's answers are exactly
those of before the damage (the changed price never shows), and that every damaged file is
still in the landing area, byte for byte as the drill left it. Nothing in the landing area is
ever deleted or rewritten by the engine.

Both collectors write the record (`markets_core.originals` and the engine's landing area). A
first version kept without one, by a version of either from before records, is read as it is;
a damaged one is then taken as a new version of its file, which is held until a review and
counts in no figure, unless no version of that file was committed before.

### Eviction interrupted

The engine takes in two files (I = Q = 2); their batches are dated a day back, and
`markets-archive` publishes them to an S3 stand-in in the drill, which holds objects in memory
(B = 2); the stand-in keeps one version per object and Object Lock retention, and the run puts
each file's version under retention (`archive.retain_days = 30`) and backs up the catalog.
The release is then recorded as verified two days earlier, past the overlap period.
`markets-evict` runs with `evict.keep_days = 1` and `evict.overlap_days = 1`, logged in with the
`markets_evict` role. The drill checks that:

- the query layer answers the day's quotes and trades the same from the store alone and through
  the archive (`market_archive::Lake` reading the stand-in), naming release 2;
- `markets-evict --dry-run` says the day would go and why it is safe, and drops nothing;
- **killed mid-eviction:** the drill holds a lock on `ingestion.evictions`, so a run drops the
  day's chunks in its transaction and then waits to record the eviction (the drill waits until
  its session waits for that table, and no other); it is killed there
  (SIGKILL) and the lock released. Once its session has ended, every event row is still in the
  store, no eviction is recorded, the heads are as they were, the store alone answers as before,
  and the engine is ready;
- the next run evicts the day: no event row of it is left, `ingestion.evictions` records it with
  B = 2, the answers through the archive are exactly those of before, a reader of the store alone
  gets `ReadError::Evicted` instead of an answer without the rows, and the engine is still
  ready.

### Eviction restored

Set up as the eviction drill (above), and the day is evicted (B = 2). The feed then publishes a
third file: one report of the same day, published four minutes after the others. The drill
checks that:

- the engine commits it (I = 3) and the projector stops before it (Q stays 2, checked again
  after a pause): its minute is on the evicted day, whose rows the store no longer holds;
- `markets-evict --dry-run --restore 2026-01-05` says the day would be restored and changes
  nothing;
- `markets-evict --restore 2026-01-05` puts the day's quotes and reports back from the release
  files, and marks the eviction restored;
- the projector then applies the third batch (Q = 3); the serving tables hold what the events
  say (latest quote and trade, minute counts, effective trade minutes); the store answers the
  six reports, and through the archive (release 2 and batch 3 from the store) every answer is
  the same;
- once the next nightly run releases batch 3, `markets-evict` evicts the day again (B = 3), and
  the answers through the archive are still those.
