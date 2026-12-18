# market-core

The domain of markets-core: the types every other crate shares. It has no I/O, no database
client, no runtime and reads no clock; time is always an argument.

## What it will hold

- **Identities**: `InstrumentId`, `ListingId`, `SeriesId`, `FeedId`, `FileVersionId`,
  `BatchId`, and the source row reference (file version, line).
- **Clocks**: `UtcNanos` (integer nanoseconds since the Unix epoch) with an explicit floor to
  microseconds; the event, publication, distribution, received and available times of §3 of the
  design.
- **Numbers**: exact `Price` and `Quantity` with a declared scale and unit, price notation
  (monetary, percentage, yield, basis points), checked arithmetic, and the missing-price reasons.
- **Events**: `QuoteEvent` (bid and offer, a side may be absent) and `TradeReport` (execution
  and publication times, venues, identifiers, flags), with the deterministic ordering key.
- **Ports** other crates implement: an identifier resolver, a clock.

## Rules

- No `f32` or `f64` for a price, quantity or amount.
- Every constructor validates and returns an error naming the field; nothing is rounded or
  clamped silently.
- No dependency on any other crate of this workspace.
