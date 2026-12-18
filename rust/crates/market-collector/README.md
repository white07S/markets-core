# market-collector

The collector's composition root: the one place that reads the time, makes HTTP requests and
reads `markets.toml`, and wires them to the scheduler of `market-ingest`.

| Item | What it is |
|---|---|
| `Settings` | The collector's options from `markets.toml` (`[collector]`, `[originals]`), with the types, bounds and defaults of the schema in `python/src/markets_core/settings.py`; an unknown option or a value out of range is refused, naming the key. Relative paths are taken from the file's directory. |
| `Http`, `HttpLimits` | The HTTP client behind `market_ingest::HttpGet`: follows redirects, sends `collector.user_agent`, 30 s to connect, 120 s between reads, 10 minutes per request, a body of at most 1 GiB kept as sent (never decompressed), refused if shorter or longer than its `Content-Length`. Errors name the URL without its query string, which for a signed link is a credential. |
| `SystemClock` | The system's clock, for the received time of each file. |
| `collect`, `Stop` | Builds one DMD adapter per configured feed, the landing area at `originals.dir` and the scheduler with `collector.concurrency`, `collector.parse_workers`, `collector.queue_files` and `collector.queue_mib`, and runs a round every `collector.round_seconds` until stopped, with the `Ledger` the caller supplies. |

```rust,ignore
let settings = market_collector::Settings::load(Path::new("markets.toml"), home.as_deref())?;
let stop = market_collector::Stop::default();
let report = market_collector::collect(&settings, &ledger, &stop, |round| eprintln!("{round:?}"))?;
```

Every port is blocking (HTTP, files, the PostgreSQL client), so the scheduler runs on threads it
owns and joins; no async runtime is started. The program's `main`, with its signal handling, comes
with the batch ledger that implements `Ledger`.

## Tests

- `tests/http.rs`: a scripted server on the loopback interface: the user agent, a redirect, a body
  kept as sent, an error status and a short body reported without the query string, a read
  time-out (the one test that waits on the clock, 200 ms).
- `tests/examples.rs`: the repository's example and smoke-test configurations load.
- Unit tests: each refusal of `Settings` names its option.
