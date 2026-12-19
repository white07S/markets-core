# market-service

`markets-engine`: the Rust engine as one program, and its composition root. It is the one place
that reads the clock, opens sockets, installs signal handlers and starts threads; every thread is
scoped and joined before it returns.

```text
signals ─▶ stop ─┬─▶ collector: discover ─▶ download ─▶ keep ─▶ parse ─▶ ledger (head I) ─┐ ring
                 ├─▶ projector: project_next until Q = I, then wait for a ring ◀─────────────┤
                 ├─▶ uploader (with [s3]): each pending original ─▶ PUT ─▶ HEAD ─▶ verified │
                 └─▶ namer: ISINs the ledger queued ─▶ OpenFIGI ─▶ names in `ref`            │
http: /livez /readyz /metrics
```

- **Collector:** the scheduler of `market-ingest`, built by `market-collector` from
  `[collector]` and `[originals]`, keeping originals in the landing area the Python collector
  also uses.
- **Ledger:** `StoreLedger` implements the scheduler's `Ledger` port over the batch ledger of
  `market-store`: each file version is committed once, with its events, their raw lines, its
  rejections and its availability (observed at the first catalogue listing a collector run
  recorded for it, this run's or an earlier one's, or estimated by `dmd-minute-plus-delay` v1
  for a kept file with no listing record).
  Sessions come from a small pool; a session that failed is dropped, so a restarted database
  costs one failed commit, which the scheduler retries from the landing area.
- **Projector:** `market_store::projector::project_next` one batch per transaction until Q
  reaches I, woken by each commit or every second. Every error is retried after a pause that
  doubles up to a minute; a batch that keeps failing holds Q there, visible as I − Q.
- **Uploader**, when `markets.toml` has `[s3]`: a round of `market_originals::upload_pending`
  every `collector.round_seconds`, through a session of its own. The ledger records each
  version as pending upload, with its landing day, in the commit that claims it (a quarantined
  one too); a round reads each pending original from the landing area, checks it against its
  SHA-256, and puts it at `originals/<feed>/<day>/<file>` in the bucket, where the Python
  collector puts its own, then records it once the object is verified
  ([`market-originals`](../market-originals/README.md)). One that fails is logged and tried
  again in the next round; three failed requests to the bucket in a row end a round. The
  landing area's copy is never removed. Without `[s3]` nothing is uploaded, and the start logs
  a warning; the metrics still count what has no copy.
- **Namer:** asks OpenFIGI's mapping API (`names.openfigi_url`) for the ISINs the ledger queued,
  through `market_ingest::OpenFigi`, a batch per request at OpenFIGI's pace
  (`OpenFigiLimits`: 10 ISINs and 2.4 s between requests without a key, 100 and 0.24 s with the
  key `names.openfigi_key_env` names, sent as `X-OPENFIGI-APIKEY`), and records each answer with
  `market_store::names` under the engine's login: the evidence, the rule's decision, and the
  instrument, its ISIN and its name in `ref`. It looks for due ISINs every 5 s. A request that
  fails is retried after a minute, an ISIN OpenFIGI fails alone after an hour, an unknown ISIN
  after a week; none of this affects readiness. Each request is logged with what came of it
  (`named`, `instruments_created`, `already_named`, `unknown`, `held`, `failed`, `lost`).

## Running it

```sh
markets-engine            # until SIGTERM or SIGINT
markets-engine migrate    # bring the store's schema forward, then exit
markets-engine backfill-digests  # record the line digests of trade reports stored without one
markets-engine ready      # exit 0 if the running engine is ready: a health check's probe
```

`backfill-digests` is for a store with trade reports committed before store migration 4, which
have no line digest: run it once before their raw lines are dropped, with the engine running or
not, under the engine's own login (`market_store::digests`). It logs how many digests it wrote
and how many reports it left without one, and can be run again.

`ready` asks `/readyz` where `engine.host` and `engine.port` say the engine listens (the
loopback address of its family when it listens on every interface), so a container's health
check follows the configuration instead of repeating the port. `compose.yaml` uses it.

The configuration is `markets.toml` in the working directory, or the file `MARKETS_CONFIG`
names: `[database]`, `[collector]`, `[originals]`, `[s3]`, `[names]` and `[engine]` of the README's
Configuration table, checked as the Python programs check them; anything refused stops it with exit status 2
and a message naming the key, never quoting a value (a value can be a secret pasted in the wrong
place).

- `database.url` is read by the Rust PostgreSQL client, which takes libpq URLs and `key=value`
  strings with the options it knows; one it does not know is refused at start, and so is an
  address or TLS setting the client would refuse only when it connects (more than one port but
  not one per host, a different number of hosts and `hostaddr`s, `sslnegotiation=direct`
  without `sslmode=require`, `sslmode=require` without a host name). The password
  comes from `database.password_env`, or else from `PGPASSWORD`; `~/.pgpass` is not read. With
  `sslmode=prefer` (the default) or `require`, the server's certificate is verified against the
  certificates of `database.ca_file` (a PEM file, read at start), or else the Mozilla roots, and
  its host name, as libpq's `verify-full` does: a server whose certificate a private CA signed
  needs that CA in `database.ca_file`, which also makes TLS required (`sslmode=prefer`, the
  default, becomes `require`), so a server that declines TLS never gets the login in plain text.
- Deadlines, the engine's defaults where `database.url` sets none: a connection attempt as a
  whole (TCP, TLS and the login) ends after `connect_timeout` (10 s), also against a server
  that accepts and then says nothing; with several hosts, each is tried in turn with the whole
  deadline; the kernel closes a connection whose peer stops
  acknowledging after `tcp_user_timeout` (30 s) and probes an idle one after
  `keepalives_idle` (30 s); and the server cancels any statement of the engine's sessions that
  runs longer than 60 s (`statement_timeout`; `markets-engine migrate` has none). A URL raises
  one with its own option, as in
  `postgresql://markets@db.example.com/markets?connect_timeout=20&options=-c%20statement_timeout%3D5min`.
- `[s3]`, if given, needs all five options, checked as the Python programs check them; the
  keys come from the variables `s3.access_key_id_env` and `s3.secret_access_key_env` name. The
  endpoint is used path-style (`<endpoint>/<bucket>/<key>`), each request signed (AWS
  Signature Version 4) and given 60 s. The bucket must exist and accept conditional PUTs
  (`If-None-Match: *`); the keys need to write and read objects.
- Run it under a login granted `markets_ingest` and nothing else (`CREATE ROLE example_engine
  LOGIN PASSWORD '…' IN ROLE markets_ingest`); that role is a member of `ref_writer`, so the
  login records names in `ref`. `migrate` needs the owner's rights, as `market_store::migrate`
  says. Errors are logged with their causes.
- `names.openfigi_key_env`, when set, names a variable that must hold the key (printable ASCII,
  no spaces), as for the Python collector: the engine refuses to start without it.

**Start.** It listens on `engine.host:engine.port` at once, then waits for the database (not
ready meanwhile, retrying with a pause up to 30 s) and checks the store's schema
(`market_store::verify`): a schema not migrated, newer than this build or changed stops it with
exit status 1, naming `markets-engine migrate`; so does a connection the client refuses as
configured (a password the server asks for and the configuration does not give, say) or the
server refuses (a wrong password or an unknown role, `28P01` and `28000`; no such database,
`3D000`; no right to connect or read the store, `42501`), naming `database.url` and
`database.password_env` with the server's message, since no retry can change it. A server that
is starting, shutting down or full is waited for. Then the collector, after recovering the landing area, and the projector
start. It is ready once a collector round has ended with nothing queued or being committed and
no file left to retry (so every recovered file is committed), and a projector step begun after
that found Q = I;
later lag shows in the metrics as I − Q, not as readiness, so a busy engine is not taken out of
service.

**Stop.** On SIGTERM or SIGINT it is no longer ready; the collector finishes its round (the files
it kept are committed), the projector its batch and the uploader its original (two requests of
60 s at most); then the endpoints close and it exits 0. A
harder stop loses nothing: the landing area and the ledger hold what was kept, and the next
start takes it up. A scrape still waiting on a store that stopped answering holds the stop up
for 2 s at most, then is left to end with the process. A worker that panics stops the others
and the engine exits 1.

## Endpoints

| Path | Answer |
|---|---|
| `GET /livez` | `200 live`; `503 failed` once a worker failed |
| `GET /readyz` | `200 ready` once started (above) and while the projector's last query succeeded; otherwise `503` and `starting`, `recovering`, `projecting the backlog`, `stopping`, `failed` or `database unavailable` |
| `GET /metrics` | the Prometheus text of [`market_engine::metrics`](../market-engine/README.md#prometheus-metrics): discovery lag, gaps, missing minutes, rejections, queue bytes and originals without a verified copy (how many, and the age of the oldest) per feed, and I − Q, read under one snapshot with a 5 s statement timeout; `503` with the reason until the start is complete (`starting`, `recovering`: freshness is reported only once the committed state is recovered), when the store cannot be read, or when another scrape is running |

Health is answered from memory, at once, on the endpoints' own thread; a scrape reads the store
on a thread of its own, one at a time, and one that comes while another runs is turned away. So
a store that stops answering, even during a connection attempt, never holds up a health probe
and holds up the stop for 2 s at most.
The endpoints carry no secret and change nothing; publish them only where the monitoring needs
them.

## Logs

JSON lines on standard error, one object per event with `timestamp`, `level`, `target`,
`message` and its fields: each commit (`feed`, `file`, `batch`, `late`), each quarantined file,
each projected batch, each collector round's totals and failures (`feed`, `file`, `stage`),
each original not uploaded (`feed`, `file`, `file_version`, `error`) and each upload round that
did something (`uploaded`, `failed`, `claimed_elsewhere`, `cut_short`), and every retry with
its error. Errors from PostgreSQL never hold the password.

## Tests

- Unit tests: `[s3]` is read with its keys from the environment, and each of its refusals
  names its option; each refusal of `Settings` names its option and quotes no value (a secret in a
  wrong-type value included), addresses the client would refuse are refused, the password is
  not in the debug text; readiness waits for recovery and the backlog; a hanging scrape holds up
  neither health endpoint and a second scrape is turned away; the probe's address; an error is
  described with its causes; the connection deadlines are set where the URL sets none and the
  URL's own win; a stand-in server that accepts and never answers fails the attempt at its
  deadline, and the abandoned attempt ends once the server closes; attempts beyond the bound
  fail at once; a stand-in server's `FATAL` refusals are told apart (`28P01`, `28000`, `3D000`,
  `42501` stop the start, `57P03`, `53300` are retried).
- `tests/examples.rs`: the repository's example and smoke-test configurations load (the full
  example's `[s3]`, and the smoke test's with `ci/smoke/s3.toml` appended), and the
  Compose smoke test's stand-in feed parses without a refused row.
- `tests/engine.rs`: without a database, the engine is live and not ready, `/metrics` answers
  `503`, `probe_ready` asks the loopback address for an engine on every interface, a stop ends
  it, and a port in use is refused naming the options. With
  `MARKETS_TEST_DATABASE_URL` (it creates and drops the database `markets_engine_test` and the
  `markets_*` roles, and refuses a cluster where they exist): a wrong password and a database
  that does not exist stop the start at once, naming the options; an unmigrated store is refused,
  then, run under a login that holds only `markets_ingest`, a stand-in feed on the loopback
  interface is taken in end to end until Q = I = 2, with
  rows in the event and serving tables, both versions' availability observed, the originals
  kept and uploaded to a stand-in bucket (each at its landing path, recorded with its key,
  none pending in the metrics), and the metrics read back.
- `tests/tls.rs`, with `MARKETS_TEST_TLS_DATABASE_URL` (CI's `tls` job starts a server whose
  certificate a CA of its own signed, accepting TCP logins over TLS only): the engine connects
  over TLS when `database.ca_file` names the CA, with its statement deadline in force; the
  Mozilla roots and another host name are refused, and so is a login without TLS, as a
  refusal no retry changes.
- `tests/drills.rs`: the failure drills of [docs/DRILLS.md](../../../docs/DRILLS.md), ignored by
  default and run by name, one CI job each.
