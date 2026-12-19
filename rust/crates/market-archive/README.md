# market-archive

Reads the archive's verified releases for `market-query`
([the design](../../../docs/DESIGN.md#9-the-archive-publish-verify-then-evict)). `markets-archive`
publishes each release as Parquet files in the `[s3]` bucket. `Lake` reads them back, so a
query answers the batches up to the release head B even after their rows have left the store.

## What it reads

- **The manifest.** `markets-archive` records each release in the store, in the transaction
  that moves B to it (store migration 7):
  - `ingestion.releases`: the first and last batch of each release.
  - `ingestion.release_files`: each file's table, UTC day, object key, length and SHA-256. For
    a late-events file it also records the first and last distribution time of its quotes.

  Releases follow one another from batch 1, and B moves only to a recorded release. The
  DuckLake catalog is the publisher's own and is never read here.
- **Where trade reports are.** `market.trade_lifecycle` holds a row for every report, and
  eviction keeps it. A request finds its reports there by series and time, and then every report
  of their chains by feed and transaction id. Each report is fetched from the one file that
  holds it: the release of its batch, its table (late or not) and the UTC day of its partition
  clock. A report the store places in a release but the release does not hold is an error.
- **Quotes** are found by distribution time:
  - the quote files of the days in the range;
  - the late-event files whose quotes' distribution times, as the manifest records them, meet
    the range.
- **Every object** is checked against the manifest's length and SHA-256 before it is read.
  Its rows are rebuilt into events by the store's own rules (`market_store::release`), with the
  file version's availability and header and the series key read from the store.

## Using it

```rust
use std::time::Duration;
use market_archive::{Lake, S3};
use market_query::Store;

// From markets.toml's [s3] section; the keys come from the environment variables it names.
let bucket = S3::new(
    "https://s3.example.com",
    "example-archive",
    "eu-central-1",
    (access_key_id, secret_access_key),
    Duration::from_secs(30),
)?;
let mut lake = Lake::new(read_client, bucket); // read_client: markets_read, its own connection
let answer = Store::with_archive(&mut client, &mut lake).trades(&request)?;
```

`Objects` is the port for fetching an object by key and version. `Lake` asks for the version
`markets-archive` recorded as retained (`ingestion.release_files.version_id`) once there is one,
so a newer version or a delete marker under the key changes nothing it reads; before that, the
key's current version. `S3` implements it with signed GET requests, path-style
(`<endpoint>/<bucket>/<key>`, with `?versionId=` when a version is asked for), using AWS
Signature Version 4. An error never shows the signed URL.

Errors (`LakeError`):

| Error | Meaning |
| --- | --- |
| `NoRelease` | No release ends at B. |
| `Store` | The store could not be read, or its manifest is not whole. |
| `Object` | An object could not be fetched. |
| `Changed` | An object's length or digest differs from the manifest. |
| `Format` | An object is not Parquet as the publisher writes it. |
| `Missing` | A located report is not in its file. |

A request that meets any of them fails; it never answers from part of a release.

## Tests

- `src/file.rs` reads files written by DuckDB through the publisher's own code
  (`tests/fixtures`). `python/tests/test_lake_fixtures.py` checks that those fixtures are still
  what `markets-archive` writes, schema and rows.
- `tests/s3.rs` runs the S3 adapter against a fake store on 127.0.0.1.
- `market-query`'s `tests/store.rs` (TimescaleDB) publishes each batch as a release, evicts the
  released rows from the store, and checks that every answer is unchanged for every B. It
  covers trades on both bases, bars, quotes, four cutoffs and every pinned revision. It also
  checks that changed and missing objects are refused. Another test there evicts the day through
  the store (`market.evict_day`) once the releases hold it, and checks every answer again,
  also when every key's current version has been replaced or hidden by a delete marker.
- The drill `eviction_interrupted` ([docs/DRILLS.md](../../../docs/DRILLS.md)) reads through
  `Lake` and `S3` from an S3 stand-in, before and after `markets-evict` drops the day.

## Not yet

- **Fetching:** a request fetches whole day files, and does it again on the next request.
  There is no cache, and rows are not pruned by row group.
- **Lease:** nothing keeps a release's files from cleanup while they are read
  (`docs/DESIGN.md`, section 8), because nothing cleans them up yet.
