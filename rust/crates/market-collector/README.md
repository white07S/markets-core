# market-collector

The collector's composition root: the one place that reads the time, makes HTTP requests and
reads `markets.toml`, and wires them to the scheduler of `market-ingest`.

| Item | What it is |
|---|---|
| `Settings` | The collector's options from `markets.toml` (`[collector]`, `[originals]`), with the types, bounds and defaults of the schema in `python/src/markets_core/settings.py`; an unknown option, a value of the wrong type or out of range is refused, naming the key. Relative paths are taken from the file's directory. |
| `document::{Document, Section}` | `markets.toml` as TOML tables, each option taken by its key: every refusal names the key (`collector.concurrency: must be an integer`) and never quotes a value, which may be a secret pasted in the wrong place. `markets-engine` reads `[database]` and `[engine]` with it. |
| `Http`, `HttpLimits` | The HTTP client behind `market_ingest::HttpGet`: follows redirects, sends `collector.user_agent`, accepts only `200 OK` (a `206 Partial Content` would be kept as an original that is not the whole file), 30 s to connect, 120 s of silence at most between two reads (a download that keeps receiving is bounded only by the total), 10 minutes per request, a body of at most 1 GiB kept as sent (never decompressed), refused if shorter than its `Content-Length`. Errors name the URL by scheme, host, port and path only; a protocol error, which can quote a redirect's `Location`, is shown by kind. |
| `SystemClock` | The system's clock, for the received time of each file. |
| `Collector`, `Stop` | Builds one DMD adapter per configured feed and the landing area at `originals.dir`; `scheduler(&ledger)` gives the scheduler with `collector.concurrency`, `collector.parse_workers`, `collector.queue_files`, `collector.queue_mib` and `collector.waiting_mib` for the `Ledger` the caller supplies, and `run` drives it, a round every `collector.round_seconds`, until stopped. The caller may sample the scheduler meanwhile (`feed_usage`, for metrics). |

```rust,ignore
let settings = market_collector::Settings::load(Path::new("markets.toml"), home.as_deref())?;
let stop = market_collector::Stop::default();
let collector = market_collector::Collector::new(&settings)?;
let scheduler = collector.scheduler(&ledger);
let report = collector.run(&scheduler, &stop, |round| eprintln!("{round:?}"));
```

Every port is blocking (HTTP, files, the PostgreSQL client), so the scheduler runs on threads it
owns and joins; no async runtime is started. The program, with its signal handling and the batch
ledger that implements `Ledger`, is `markets-engine` in [`market-service`](../market-service/README.md).

## Tests

- `tests/http.rs`: a scripted server on the loopback interface: the user agent, a redirect, a body
  kept as sent; an error status, a `206 Partial Content` and a short body refused without the
  query string; a malformed redirect whose `Location` holds a signature, reported without it; a
  read time-out, and a slow download that outlasts it while data keeps coming (the tests that
  wait on the clock, under a second each).
- `tests/examples.rs`: the repository's example and smoke-test configurations load.
- Unit tests: each refusal of `Settings` names its option.
