# market-ingest

Gets files from a feed and turns them into `market-core` events, with every refused row counted
and explained.

## What it holds

| Item | What it is |
|---|---|
| `FeedAdapter`, `Listing` | A feed: `discover` the files it lists, `fetch` one's bytes as published, `parse` a kept version of them. The contract every implementation keeps is written on the trait: each file listed once; a fetch returns the whole file or an error; parsing is a function of name, version and bytes, and accounts for every line. |
| `Dmd`, `DmdFeed`, `FEEDS`, `dmd_feed`, `MinuteFile` | LSEG Delayed Market Data: its eight feeds with the series key each declares, its minute-file names (`XLON-pre-2026-01-05T10_00.csv`), and its API (`<api>/files`, `<api>/download?fileName=<key>`). |
| `HttpGet`, `HttpError`, `DmdError` | The HTTP port the DMD adapter fetches through. Its implementation (with time-outs, a user agent and the length check) is `market_collector::Http`; an error never holds a URL's query string, which for a signed link is a credential. |
| `Landing`, `FileDate`, `Kept`, `Found`, `Scan`, `LandingError` | The landing area: the original bytes of each file, kept durably before anything parses them, in the layout of `python/src/markets_core/originals.py` (below). For an upload, `Landing::version` finds the kept file of a version by its digest (its alternate if it has one), and `Landing::days_with` the days a name is kept under. |
| `Scheduler`, `Source`, `Limits`, `Ledger`, `Version`, `Opened`, `Outcome`, `Commit`, `Clock`, `Report`, `Failure`, `Stage`, `QueueUsage` | Discover, download, land, parse and commit, with bounded concurrency and back-pressure, and recovery from the landing area after a restart (below). `Ledger` is the port the batch ledger implements; each commit gets the `Version`: its id and key, the landing area's day it is kept under, received time, the time of the catalogue response that first listed it, kept across rounds when a download is retried and across restarts in the landing area's listing record (`<root>/.listed/<feed>/<date>/<name>`; `None` for a kept file with no record or a damaged one, or an alternate version; while a record cannot be read, its file waits for a later round, so its first listing is never replaced by a later time), and the bytes parsed. `Clock` gives the received and listing times. |
| `dmd_availability`, `DMD_DELAY`, `lines` | A DMD file version's `available_at`: observed at the listing seen, else estimated by `dmd-minute-plus-delay` v1 (the minute's end plus 15 minutes). A file's lines as the parser numbers them (the header is line 0), for keeping each event's raw line. |
| `parse`, `Feed`, `Kind` | One file version's bytes into events: the columns are found by the file's own header, so a reordered or renamed column is followed per file version. |
| `ParsedFile`, `Event`, `Rejection`, `RowError` | The header as delivered, the events in line order, and the refused rows with their line and reason; `rejection_counts` counts them per kind. Every non-empty data line is exactly one event or one rejection. |
| `FileError`, `HeaderError`, `Column` | Why a whole file is refused (not UTF-8, no header, a missing or repeated column, a name that is not a minute file of the feed's kind); such a file is quarantined, no row of it used. |

## The landing area

A file lands at `<root>/<feed>/<date>/<name>`, where the date is the one the feed's catalogue
gives it. The bytes go to a temporary file in that folder (`.<name>.<unique>.part`), are flushed
to disk, then hard-linked to the final name, which fails if the name exists; then the folder is
flushed. A version, once there, is never replaced. A resent identical file changes nothing; one
whose bytes differ lands beside the first as `<name>.<sha256>`. The feed id and the name must
each be one plain path component (`[A-Za-z0-9][A-Za-z0-9._-]*`, no `..`), the date `YYYY-MM-DD`,
the folder must resolve under the root, and a symbolic link where a kept file should be is
refused, as is a feed or day folder that is a link (even to another feed's folder under the
root). After each file, its day's, feed's and root's folders are flushed, whoever created them,
so a new day's folder survives a power loss with the file; a kept file read back for parsing is
flushed the same way first, so nothing is committed from a name that might not survive. The Python collector writes the same layout, so both can share `originals.dir`.

## The scheduler

```text
discover ─▶ download ×downloads ─▶ keep bytes ─▶ queue (files, bytes) ─▶ parse ×parse_workers ─▶ Ledger
                                       │                                         ▲
                                       └──────────── recovery at start ──────────┘
```

- **Nothing is lost.** A file enters the queue only once its bytes are kept, so a crash loses the
  queue and nothing else. `Scheduler::run` first queues every kept file of its feeds again, then
  starts downloading; the ledger says which are committed. A feed's catalogue forgetting a file
  does not matter once it is kept. A listed file that is kept but was not queued by this run
  (another collector kept it after the scan, or this run's keep failed after its link) is read
  from the landing area and queued, never taken as handled because its name exists. The scan
  reads only a feed folder that is a real folder under the root; an entry that is not a kept
  file (a link, a folder, an unreadable day) is reported as a stray and the rest is recovered.
- **Nothing is committed twice.** A version is identified by (feed, name, SHA-256), the same key
  on every attempt. The `Ledger` registers each key once, commits each version at most once, and
  answers `Opened::Committed` for one already committed; after an error, whose outcome may be
  unknown, the scheduler asks again with the same key, never assumes.
- **Bounds.** `downloads` files are fetched at once (default 4), `parse_workers` files parsed and
  committed at once (default 2), and the queue holds at most `queue_files` files and
  `queue_bytes` bytes (64 and 256 MiB), counting the files being parsed. When it is full the
  downloads wait, and a round ends only when its downloads have queued their files: a slow
  database slows downloading instead of filling memory. A single file larger than the byte bound
  passes alone.
- **Waiting for the ledger.** While the ledger is unreachable, kept files wait in the landing
  area. Once the files this run holds uncommitted (queued, being handled, or waiting after a
  failed commit; one counter, updated when a file is taken on and when it is done with) reach
  `waiting_bytes` (default 4 GiB), no new file is downloaded; the feed's catalogue keeps
  it until commits make room. The landing area so grows by at most `waiting_bytes` plus one
  file per download while the database is away.
- **Retries.** A failed discovery or download is tried again at the next round (the file is not
  kept yet). A kept file this run has taken on (by recovery, by discovery, or after a ledger
  failure) whose read-back or commit fails is read again from the landing area at the start of
  each next round until it is queued. A kept file whose bytes do not match its digest (the one
  in an alternate's name, or the record `Landing::keep` writes for a first version at
  `<root>/.sha256/<feed>/<date>/<name>`) is the exception: it is refused (stage `Corrupt`), left where it is for review, and not offered again
  in this run. Every failure is in the `Report`.
- **Memory.** At most `queue_bytes` (counting files being parsed) plus one file per download.
- **Threads.** Downloads and parse workers are scoped threads, joined before `run` returns; there
  is no async runtime. A parse worker that panics closes the queue, so no download waits for the
  room its file held; the run stops after that round and the panic reaches `run`'s caller. A
  later `run` on the same scheduler starts from an empty queue. Time comes from the `Clock` port; the system clock lives in
  `market-collector`.

`Scheduler::feed_usage()` samples all configured feeds, including idle ones.
It reports each feed's share of the queue bytes and the time of its last
successful discovery. Both reset on a new run. These values supply the
[engine metrics](../market-engine/README.md#prometheus-metrics).

Recovery reads every kept file of the configured feeds once at start, and the ledger skips the
committed ones; its cost grows with the landing area until the archive evicts originals. While
the ledger is down, each round reads the waiting files back and offers them again.

Not yet here: rechecking committed files for corrections (the Python collector's
`recheck_days`), a share of the queue for backfills, and refusing new work before the disk
fills.

## The three layouts

Headings are matched with case, spaces, digits and punctuation ignored.

| Field | Pre-trade | UK post-trade | EU post-trade |
|---|---|---|---|
| time | `distributionTime` | `tradingDateAndTime` | `Trading date and time` |
| publication time | | `publicationDateAndTime` | `Publication date and time` |
| book (key) | `sourceVenue`, `instrumentId` | `sourceVenue`, `instrumentId` | |
| instrument | `instrumentIdentificationCode` | same, with `instrumentIdentificationCodeType` (`ISIN`, `UPI`, blank for ISIN) | `Instrument identification code` |
| prices and sizes | `bidLimitPrice`, `bidLimitSize`, `offerLimitPrice`, `offerLimitSize` | `mifidPrice`, `mifidQuantity` | `Price`, `Missing Price`, `Quantity` |
| price details | | `priceCurrency`, `priceNotation`, `notionalAmount`, `notionalCurrency` | `Price currency`, `Price notation` |
| venue, id, flags | | `venueOfExecution`, `transactionIdentificationCode`, `mifidFlags` | `Venue of execution`, `Transaction identification code`, `Flags` |

Every file needs its instrument column and its own time column, and the columns its feed's
series key is built from: the source venue and book id for the feeds whose layout has them
(pre-trade, and LSE and Turquoise UK post-trade), the venue of execution and currency for the
others (Turquoise Europe post-trade, in the EU layout, and the TRADEcho reports). Times are
`YYYY-MM-DDTHH:MM:SS`, an optional fraction of up to nine digits, and `Z` or `±HH:MM` (at most
`±23:59`, as RFC 3339 allows), kept to the nanosecond; a leap second (`:60`) is refused rather
than read as `:59`.

## How a row is read

- **Quotes.** A side whose price is blank or zero has no order, whatever its size says. A side
  with a price needs a size. Prices are in the book's own unit (`PriceUnit::BookUnit`), which the
  row does not carry.
- **Trades.** The price is in the row's currency (`PriceUnit::NotReported` when that is blank).
  On the instrument-keyed feeds a blank price currency refuses the row, except on a report
  priced in percent of nominal (`PERC`): that is kept, its series keyed without a currency, and
  no currency is taken from the notional.
  A blank price is `TradePrice::Missing`, with the `PNDG` or `NOAP` reason if the row gives one
  (none is invented) and the row's notation and currency, which a report keeps with or without a
  price. The quantity and the notional are as reported. `CANC` makes a
  cancellation, `AMND` an amendment; a row with both, or a correction without a transaction id,
  is refused.
- **Line numbers** are the Python parser's: the header is line 0, the first data line is line 1,
  an empty line keeps its number, and lines break where Python's `str.splitlines` breaks them.

## Where it differs from the Python parser

`python/src/markets_core/ingest.py` is the reference. On files it reads cleanly both keep the
same rows with the same values; `tests/parity.rs` checks this on the synthetic files in
`tests/fixtures/dmd/`, against the Python parser's output checked in beside them (and checked
by `python/tests/test_ingest_parity.py`). This parser is stricter, and says so per row:

| Case | Python | Rust |
|---|---|---|
| a number that is not a plain decimal (`1e5`, `nan`, ` 10`) | stored as missing, counted | row refused |
| an invalid ISIN, MIC, currency, flag or notation | stored as delivered | row refused |
| a row whose series key field is blank | stored | row refused (it has no series) |
| a `PERC` report without a price currency, on an instrument-keyed feed (bonds on the TRADEcho reports, UK and EU layouts) | stored, currency empty | kept alike: price unit not reported, series keyed without a currency; no currency inferred from the notional |
| flags | as delivered: in order, repeats kept | a set: code order, no repeats |
| a quote side with a price and no size | stored with the size missing | row refused |
| no publication time | the file's minute, flagged as estimated | absent (`published: None`) |
| notional | price × quantity (÷ 100 for `PERC`) | the reported `notionalAmount` |
| a heading that appears twice | the last one | file refused |
| a time not in the RFC 3339 shape above, or a leap second | passed on as text | row refused |
| a minute file of the other kind | read | file refused |

## Tests

- `tests/parity.rs`: parity with the Python parser on every fixture.
- `tests/parse.rs`: each refusal and each reading rule above.
- `tests/landing.rs`: the layout, resends and changed versions, unsafe names and links, and the
  scan recovery reads: a feed folder linked outside the root is refused, a stray link or folder
  does not stop the others. A unit test checks that each new folder is flushed into its parent.
- `tests/scheduler.rs`: an in-memory feed, a scripted ledger and a fixed clock. A crash before
  the ledger was reached, between registering and committing, and after a commit whose reply
  was lost each recover every file exactly once, even after the feed forgot them; the queue's
  bounds hold while the ledger stalls, with the downloads waiting; a file another writer keeps
  after the scan is committed; a panicking ledger ends the run instead of blocking it.
- `tests/adapter.rs`: the `FeedAdapter` contract, run against the DMD adapter over a scripted
  HTTP fake and against an in-memory feed; the download asks for the unescaped key.
- `tests/fuzz.rs`: proptest, 512 cases per property in `cargo test` (raise with
  `PROPTEST_CASES`): arbitrary bytes never panic, and on files in the three layouts with valid,
  malformed and hostile fields every non-empty line is one event or one rejection, every event
  carries the given file version, and parsing is deterministic.

## Rules

- Never trust a file's name for its content: the digest is the identity.
- Tests use made-up files only; no rows from a licensed feed.

## Instrument names

`OpenFigi::new(url, post_json)` implements `market_core::resolution::NamingSource` for
OpenFIGI's mapping API (`OPENFIGI_URL` is its own). `lookup_many(&isins)` asks for several ISINs
in one request; `lookup(&isin)` for one. Supply a function taking the URL and JSON bytes and
returning `Result<Vec<u8>, HttpError>` for a successful response; it handles time-outs, the user
agent and the optional key from `names.openfigi_key_env` (header `X-OPENFIGI-APIKEY`). Pace the
requests with `OpenFigiLimits::new(keyed)`: 10 ISINs a request and 2.4 s between requests without
a key, 100 and 0.24 s with one, OpenFIGI's published limits.

Each ISIN's answer (`NameRecord`) keeps its own part of the response, byte for byte, and the key
`ID_ISIN:<isin>` as evidence, whatever it says (`NameAnswer`):

- `Named { name, class, passed_over }`: every listing gives the same name, or, where they
  disagree, the name of the listing on the ISIN's home market (OpenFIGI's exchange code for the
  ISIN's country, as the Python collector's table), else on London (`LN`), else of the first
  listing; `passed_over` holds the other names. The class is what every listing's
  market sector and security type agree on: `Corp`, `Govt`, `Muni`, `Mtge` or `M-Mkt` is debt,
  `Index` an index, an `Equity` `Common Stock` or `Preference` a share class, an `Equity`
  `Mutual Fund` a fund unit; anything else, or listings that disagree, `Other`.
- `Unknown`: OpenFIGI does not know the ISIN (a warning, or no listing).

A job failure or a malformed answer is an error for that ISIN alone; a failed request or an
answer count that does not match the jobs fails them all. Exchange codes and tickers stay in the
response. A name never selects a listing.
