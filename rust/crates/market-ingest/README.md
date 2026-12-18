# market-ingest

Gets files from a feed and turns them into `market-core` events, with every refused row counted
and explained.

## What it holds

| Item | What it is |
|---|---|
| `FeedAdapter`, `Listing` | A feed: `discover` the files it lists, `fetch` one's bytes as published, `parse` a kept version of them. The contract every implementation keeps is written on the trait: each file listed once; a fetch returns the whole file or an error; parsing is a function of name, version and bytes, and accounts for every line. |
| `Dmd`, `DmdFeed`, `FEEDS`, `dmd_feed`, `MinuteFile` | LSEG Delayed Market Data: its eight feeds with the series key each declares, its minute-file names (`XLON-pre-2026-01-05T10_00.csv`), and its API (`<api>/files`, `<api>/download?fileName=<key>`). |
| `HttpGet`, `HttpError`, `DmdError` | The HTTP port the DMD adapter fetches through. Its implementation (with time-outs, a user agent and the length check) belongs to the program that runs the adapter; an error never holds a URL's query string, which for a signed link is a credential. |
| `parse`, `Feed`, `Kind` | One file version's bytes into events: the columns are found by the file's own header, so a reordered or renamed column is followed per file version. |
| `ParsedFile`, `Event`, `Rejection`, `RowError` | The header as delivered, the events in line order, and the refused rows with their line and reason; `rejection_counts` counts them per kind. Every non-empty data line is exactly one event or one rejection. |
| `FileError`, `HeaderError`, `Column` | Why a whole file is refused (not UTF-8, no header, a missing or repeated column, a name that is not a minute file of the feed's kind); such a file is quarantined, no row of it used. |

The landing of the bytes (temporary file, SHA-256, fsync, rename), scheduling and the HTTP
client itself come with the landing and scheduler work; they use this crate's `FeedAdapter`.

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
| a quote side with a price and no size | stored with the size missing | row refused |
| no publication time | the file's minute, flagged as estimated | absent (`published: None`) |
| notional | price × quantity (÷ 100 for `PERC`) | the reported `notionalAmount` |
| a heading that appears twice | the last one | file refused |
| a time not in the RFC 3339 shape above, or a leap second | passed on as text | row refused |
| a minute file of the other kind | read | file refused |

## Tests

- `tests/parity.rs`: parity with the Python parser on every fixture.
- `tests/parse.rs`: each refusal and each reading rule above.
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

`OpenFigi(post_json)` implements `market_core::resolution::NamingSource`.
Call `lookup(&isin)` for one ISIN. Supply a function taking the URL and JSON bytes
and returning `Result<Vec<u8>, HttpError>` for a successful response. The caller handles
timeouts, rate limiting, the user agent and the optional key from `names.openfigi_key_env`.

Keep the returned bytes and `ID_ISIN:<isin>` key as evidence, including for no match.
A job failure, malformed answer or disagreement about the name returns an error.
Exchange codes and tickers stay in the response. A name never selects a listing.
