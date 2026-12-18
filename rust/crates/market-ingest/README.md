# market-ingest

Gets files from a feed and turns them into validated, typed batches.

## What it will hold

- **The feed adapter interface**: list available files, fetch one, describe its layout.
- **Landing**: write the bytes to a temporary file, check the length, compute SHA-256, fsync,
  rename atomically, fsync the directory; the file version is (feed, name, digest).
- **Parsers** per layout, mapping headers to `market-core` events, with per-row rejection
  reasons and quarantine for an incompatible layout.
- **Scheduling**: bounded concurrency, byte-bounded queues, new files before backfill, backoff
  with jitter.
- The first adapter: LSEG Delayed Market Data (pre-trade and post-trade minute files and daily
  archives).

## Rules

- Never trust a file's name for its content: the digest is the identity.
- Tests use made-up files only; no rows from a licensed feed.
