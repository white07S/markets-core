# Changelog

All notable changes to this project are listed here, one section per release, newest first.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Until 1.0 there is
no stable API: a minor version may change any public item, and the entry says how.

## [Unreleased]

- The collector records the byte count and time each original was kept. It rechecks recent
  minute files by SHA-256 and keeps changed versions for review without counting rows twice.
  Run `markets-migrate` before restarting the collector. Python callers of `ingest.store` now
  pass the original returned by `ingest.land` in place of decoded text and an optional digest.

- `markets-sizes` reports storage by table, continuous aggregate and day, including chunk
  compression and the daily share of logical row bytes used by `raw`. Use `--json` for scripts.

- Configuration is one TOML file, `markets.toml` (or the path in `MARKETS_CONFIG`), validated
  when a program starts: an unknown key, a wrong type, a value out of range, an empty or blank
  string or a missing required option is refused with the key named. Options are grouped as
  `database`, `collector`, `originals`, `retention`, `api` and `names`; secrets are given as the
  name of an environment variable (`database.password_env`, `names.openfigi_key_env`), and a
  database URL holding a password or any other option libpq treats as secret is refused. Error
  messages and logs never show a secret's value. `api.host` must be an IP address (default
  `127.0.0.1`). New options: `collector.round_seconds` (the catalogue is now asked once per
  round) and `collector.concurrency`. `database.url` is required. The `MARKETS_*` variables of
  the prototype are no longer read; the README's Configuration table lists every option, and
  `examples/minimal.toml` and `examples/full.toml` are starting points.

- The working prototype: a Python package (`python/`, `markets_core`) with the collector
  (`markets-collect`) for the eight LSEG DMD feeds, the HTTP API that also serves the explorer
  (`markets-api`) and the schema step (`markets-migrate`, `sql/schema.sql`); the explorer
  (`web/`, React) with a neutral, replaceable theme (`web/src/theme/default.css`, or
  `api.theme_css` at run time). Original files are kept on arrival with their SHA-256. Retention
  is `retention.days`, applied by `markets-migrate`; unset keeps everything.

- The design (`docs/DESIGN.md`) and the workspace skeleton: `market-core`, `market-ingest`,
  `market-store`, `market-engine`, `market-query` and `market-py`, each with its contract in its
  README and no public API yet.
