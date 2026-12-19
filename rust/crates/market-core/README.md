# market-core

The domain of markets-core: the types every other crate shares. It has no I/O, no database
client, no runtime and reads no clock; time is always an argument. Its only dependency is
`proptest`, for tests.

## Rules

- No `f32` or `f64` for a price, quantity or amount; numbers are exact [`Decimal`]s.
- Every constructor with a rule validates and returns a typed error naming what is wrong;
  nothing is rounded, trimmed, padded, case-folded or clamped silently.
- A value is kept as the source reported it: no conversion between notations, between major and
  minor currency units, or from a quantity to a nominal.
- No dependency on any other crate of this workspace.

## Identities

| Type | What it is |
|---|---|
| `EntityId`, `InstrumentId`, `ListingId`, `SeriesId`, `FileVersionId`, `BatchId` | Internal ids: positive `i64`, assigned by the system, never reused. Distinct types, so one cannot be passed for another. `new` refuses zero and negatives (`IdError::NotPositive`). |
| `FeedId` | A feed's short name: lower-case letters, digits and inner hyphens, starting with a letter, at most 64 bytes (`MAX_FEED_ID_LEN`). |
| `Isin` | ISO 6166, check digit verified. |
| `Upi` | ISO 4914 Unique Product Identifier: twelve upper-case letters or digits (check character not verified). |
| `IdScheme`, `InstrumentCode` | The identifier a row gives for its instrument, with its scheme (ISIN or UPI). |
| `Mic` | ISO 10383 market identifier code: four upper-case letters or digits. |
| `Currency` | A three-letter code as reported, minor units included (`GBX`). |
| `FlagCode` | A MiFID II post-trade flag as reported (`CANC`, `LRGS`). |
| `TransactionId`, `VenueBookId`, `SourceVenue`, `FileName` | A feed's own text identifiers: printable ASCII, not blank, no space at either end, at most 128 bytes (`MAX_TEXT_ID_LEN`). |
| `CodeError`, `IdError` | Why a code or an id was refused. |

## Source identity

| Type | What it is |
|---|---|
| `FileVersionKey` | What identifies a file version: feed, logical name and SHA-256 of the bytes. A resent identical file has the same key; a changed file a new one. Deduplicate by this key. |
| `FileVersion` | One version of a published file: ledger id, `FileVersionKey`, received time and available time. Not `Hash`: the times are records, not identity. |
| `Sha256` | A digest; read from and printed as 64 lower-case hexadecimal digits. |
| `LineNumber` | A line of a file, from 1. |
| `SourceRow` | (file version, line): where an event came from. |
| `SourceSequence` | A source's own sequence number, where a feed has one. |
| `SourceError` | Why a line number or a digest was refused. |

## Clocks

All instants are `UtcNanos`: integer nanoseconds since 1970 in UTC (`i64`, about 1677 to 2262).
`floor_to_micros` gives the microsecond form for partitioning, rounded towards the past.

| Type | Meaning |
|---|---|
| `EventTime` | When the trade executed, or when the quote changed. |
| `PublishedAt` | When the venue or approved publication arrangement published the report. Absent when the row has none; never filled in. |
| `DistributedAt` | When the source distributed the row. |
| `ReceivedAt` | When this system first held the file's bytes. |
| `AvailableAt` | The earliest time a strategy could have used the row, with its `Availability`. |
| `Availability` | `Observed` (the first catalogue response listing the file, an upper bound on the listing) or `Estimated(EstimateRule)`. |
| `EstimateRule` | A named, versioned estimate: `DmdMinutePlusDelayV1` is `dmd-minute-plus-delay` v1. |
| `DmdMinute` | A minute file of a delayed feed: `estimate()` is the end of the minute plus the feed's delay; `classify(listed)` places an observed listing as `ListingTiming::BeforeDelay`, `Expected` or `AfterEstimate`; `BeforeDelay` and `AfterEstimate` raise an alert, `Expected` does not. |
| `TimeError` | Out of range, or not the start of a minute. |

A minute with no file is unknown, not empty; that is for coverage, not for these types.

## Numbers

| Type | What it is |
|---|---|
| `Decimal` | `mantissa × 10^-scale` with at most 28 significant digits and 28 after the point (`MAX_DIGITS`, `MAX_SCALE`): enough for every field the feeds carry (at most 17 significant digits). `parse` reads a plain decimal only (no exponent, sign `+`, spaces or separators). `checked_add`, `checked_sub`, `checked_mul` return the exact result or a `DecimalError`; nothing rounds. The scale is kept for printing; comparison, equality and hashing are by value. |
| `Notation` | `MONE`, `PERC`, `YIEL`, `BAPO`. A blank notation is `None` on the price, never a notation. |
| `PriceUnit` | `Currency(code)` as reported; `BookUnit`, the order book's own quote unit, which pre-trade rows do not carry and which comes from the listing once the series is resolved; or `NotReported` when the currency field is blank. |
| `Price` | Value, optional notation, unit. Any sign. |
| `Quantity` | Units as reported, never negative. |
| `Notional` | A notional as reported, with its currency or `None`; its meaning varies between rows, so it is never used to derive a price or quantity. |
| `MissingPriceReason`, `MissingPrice`, `TradePrice` | A trade's price, or `Missing` with the reason if the row gives one (`PNDG` pending, `NOAP` not applicable; `None` when the price is blank and no reason is stated, so none is invented) and the notation and unit the row gives, so a report without a price keeps its currency. `unit()` and `notation()` read them either way. |
| `PriceError` | A negative quantity, or an unknown code. |

Why not a decimal crate: `rust_decimal` rounds a sum or product that needs more than its
precision and returns it as a success. This type is about 300 lines over `i128` and either gives
the exact result or an error, which property tests check against an integer model.

## Series keys

The series key is declared per feed (`SeriesKeyRule`), and the price notation is not part of it:
it travels on every event.

| Type | What it is |
|---|---|
| `SeriesKeyRule` | `VenueBook`: the venue's order-book id scoped by the source venue, for feeds that give one (ISIN, currency and MIC are then attributes to check against reference data). `InstrumentMicCurrency`: identifier scheme and value, MIC and currency, for feeds that do not. |
| `KeyFields` | A row's candidate key fields as delivered; `""` for a field the feed lacks. Also the price notation, which is not a key part but decides whether the currency may be blank. |
| `SeriesKey` | The key built by `SeriesKeyRule::key`. A store assigns a `SeriesId` to each new key. |
| `KeyPart`, `SeriesKeyError` | A blank (empty or white-space-only) or invalid key field. A blank never becomes a key part: the row gets no series. The exception: a price in percent of nominal (`PERC`) may have no currency, and its `InstrumentMicCurrency` key then has `currency: None`, a series of its own; no currency is inferred. `TradeEvent::new` accepts such a key only with prices whose unit is `NotReported`. |

## Events

| Type | What it is |
|---|---|
| `QuoteEvent`, `QuoteFields` | A change of a book's best bid and offer, built by `QuoteEvent::new(QuoteFields)`: source row, series key, optional instrument identifier, distribution time, optional sequence, and each side as an optional `BookLevel` (price and size). An absent side is `None`, never a zero. It refuses a quote that contradicts its series key (`EventError::KeyMismatch`). |
| `TradeEvent` | A published trade report, built by `TradeEvent::new(TradeFields)`: source row, series key, instrument identifier, `Lifecycle`, execution, publication and distribution times, sequence, `TradePrice`, quantity, notional, MIC of execution, transaction id and `TradeFlags`. It refuses a report with neither a publication nor an execution time; a report that contradicts its series key; a lifecycle that contradicts the `CANC` or `AMND` flag; and a correction without a transaction id (`EventError`). |
| `Event` | A `QuoteEvent` or a `TradeEvent`: what a parser produces and a store keeps, with its source row, series key and ordering key. |
| `Lifecycle` | `New`, `Cancel` (`CANC`), `Amend` (`AMND`), `Supplement` (deferred full details of a report first published with details omitted). Which earlier report a correction applies to is decided by the engine's lifecycle rule, not here. |
| `TradeFlags` | The flags as a set, deferral flags included. |
| `EventError` | Why an event was refused. `KeyMismatch(part)`: for an instrument-keyed series, the event's instrument identifier, MIC of execution, or a price's unit differs from the key (a price must be in the key's currency). A book-keyed series states no instrument, MIC or currency, so those are checked against reference data instead. `LifecycleFlags`: a cancellation must carry `CANC` and not `AMND`, an amendment `AMND` and not `CANC`, a new report or a supplement neither. |
| `OrderingKey` | The deterministic order: original timestamp (quotes: distribution time; trades: publication time, else execution time), then the source sequence (absent first), then file version and line. No two events of a stream tie. |

## Resolution

`resolution::IdentifierResolver` takes a `Request` with the source row, its input evidence,
the feed's key rule and identifiers, trade day and knowledge time. A complete key keeps its
`SeriesId` even while held. If a key field is missing, the file version and line identify
the work item. `Outcome::Linked` gives the event series, instrument and optional listing.
`Outcome::Held` gives the work item. Errors mean the operation failed.

Each `Decision` carries a reference to the recorded decision, its time, recorded method
(rule, model or manual), evidence, basis, optional confidence in thousandths and alternatives.
Publish it as a model decision whenever `models` is nonempty. The separate `NamingSource`
port returns evidence only: per ISIN a `NameRecord` with the provider's answer as received and
what it says (`NameAnswer`: one name and the `InstrumentClass` it describes, unknown, or several
names). `lookup_many` asks for several ISINs in one request where the provider takes several.

To test another implementation, enable the `testing` feature on the `market-core`
dev-dependency, load the fixture described in [contract.rs](src/resolution/contract.rs)
and call `market_core::resolution::contract::run(&mut resolver)?`. The
[store test](../market-store/tests/resolver.rs) shows the required facts and checks
persistence separately. The Rust API is internal to the workspace.
