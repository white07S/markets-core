# Contributing

Thank you for helping. This page says how to build and test the project, what a commit and a
pull request should look like, and how a change lands. Everything in this repository is public:
write code, comments, commit messages and pull request text for a stranger who uses the project,
and keep out anything private to one deployment (hostnames, paths, accounts, real figures,
secrets). A need that only one deployment has becomes a configuration option or an extension
point with a neutral default.

**No market data in this repository.** Tests and examples use made-up instruments, prices and
times. Never commit rows from a licensed feed, even a few, even altered.

## Toolchain

The Rust workspace is in `rust/`. `rust/rust-toolchain.toml` pins the toolchain (with `rustfmt`
and `clippy`); with [rustup](https://rustup.rs) installed, it is fetched on first use.

The Python package is in `python/` and uses [uv](https://docs.astral.sh/uv/) (Python 3.13). The
explorer is in `web/` and needs Node.js 22.22 or later.

## What CI runs

A pull request must pass these, so run them before you push:

```sh
cd rust
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

cd ../python
uv run ruff format --check .
uv run ruff check .
uv run pytest

cd ../web
npm ci
npx tsc --noEmit
npx vitest run
npx vite build
```

The Python tests never use the network. Those in `python/tests/test_database.py` need a
PostgreSQL database with TimescaleDB that they may empty and fill: name it in
`MARKETS_TEST_DATABASE_URL` (CI runs them against a TimescaleDB container); without it they are
skipped.

CI also fails when a build output file is tracked, and runs `leaks`, which scans the code, the
commit messages and the pull request text for secrets and for text that must not go public.
`scripts/leakscan.py` is the part you can run locally.

Add or update tests for the behaviour you change. Read [docs/DESIGN.md](docs/DESIGN.md) before
changing a contract; a change to the design is a pull request to that file first.

## Commits

One coherent change per commit, with a message of this form:

```text
<area>: <what changed, imperative, at most 72 characters>

<optional: one to three short lines on why, for a user of the project>
```

For example `market-core: add UtcNanos with floor to microseconds` or `docs: describe series
identity`. Do not add trailers that credit a tool or a person (`Co-authored-by`,
`Signed-off-by`, session links, "Generated with" lines); CI rejects them. Mention an issue of
this repository as `#12`.

A commit-message hook refuses such a message before the commit is made. Install it once per
clone, from the repository root:

```sh
git config core.hooksPath .githooks
```

It needs `python3` and `git`.

## Pull requests

- Branch from `main`; name the branch `<area>-<short-topic>`. Do not commit to `main`.
- Start the description with `Closes #<issue>` when there is one, then use this layout:
  Summary, Why (what a user gains), How to use (with placeholder values), Tests, Breaking
  changes, and Changelog (one line).
- Keep the diff to one change. Do not mix a feature with renaming or reformatting.
- Say which existing code you reused or extended, or that nothing fit.

A maintainer reviews every pull request. Review is about the code and its users: correctness,
tests, the public API, documentation and compatibility. A pull request lands once CI is green
and a maintainer approves it; it is merged as a fast-forward, so the commits you push are the
commits that appear on `main`. Rebase on `main` if it has moved, and keep each commit message
in the form above, because it will not be rewritten.

## Licence

By contributing you agree that your contribution is licensed under the Apache License,
Version 2.0, like the rest of the project (see `LICENSE`).
