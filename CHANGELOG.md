# Changelog

All notable changes to this project are listed here, one section per release, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Until 1.0 there is
no stable API: a minor version may change any public item, and the entry says how.

## [Unreleased]

- `markets-sizes` reports storage by table, continuous aggregate and day, including chunk
  compression and the daily share of logical row bytes used by `raw`. Use `--json` for scripts.

- The working prototype: a Python package (`python/`, `markets_core`) with the collector
  (`markets-collect`) for the eight LSEG DMD feeds, the HTTP API that also serves the explorer
  (`markets-api`) and the schema step (`markets-migrate`, `sql/schema.sql`); the explorer
  (`web/`, React) with a neutral, replaceable theme (`web/src/theme/default.css`, or
  `MARKETS_THEME_CSS` at run time). Every deployment value is an environment variable (see the
  README's Configuration). Original files are kept on arrival with their SHA-256. Retention is
  `MARKETS_RETENTION_DAYS`, applied by `markets-migrate`; unset keeps everything.

- The design (`docs/DESIGN.md`) and the workspace skeleton: `market-core`, `market-ingest`,
  `market-store`, `market-engine`, `market-query` and `market-py`, each with its contract in its
  README and no public API yet.
