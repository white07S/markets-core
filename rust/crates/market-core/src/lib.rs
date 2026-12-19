//! The domain of markets-core: identities, clocks, exact prices and quantities with their units,
//! series keys, and quote and trade events.
//!
//! This crate has no I/O, no database client, no runtime, and reads no clock: every time is an
//! argument. Every constructor that has a rule validates and returns a typed error; nothing is
//! rounded, trimmed or clamped silently. The contract is in the crate's README and in
//! `docs/DESIGN.md` at the root of the repository.

mod codes;
mod decimal;
mod event;
mod ids;
mod price;
pub mod resolution;
mod series;
mod source;
mod time;

pub use codes::{
    CodeError, Currency, FileName, FlagCode, IdScheme, InstrumentCode, Isin, MAX_TEXT_ID_LEN, Mic,
    SourceVenue, TransactionId, Upi, VenueBookId,
};
pub use decimal::{Decimal, DecimalError, DecimalSum, MAX_DIGITS, MAX_SCALE};
pub use event::{
    BookLevel, Event, EventError, Lifecycle, OrderingKey, QuoteEvent, QuoteFields, TradeEvent, TradeFields,
    TradeFlags,
};
pub use ids::{
    BatchId, EntityId, FeedId, FileVersionId, IdError, InstrumentId, ListingId, MAX_FEED_ID_LEN,
    ResolutionId, SeriesId, SourceRecordId,
};
pub use price::{
    MissingPrice, MissingPriceReason, Notation, Notional, Price, PriceError, PriceUnit, Quantity, TradePrice,
};
pub use series::{KeyFields, KeyPart, SeriesKey, SeriesKeyError, SeriesKeyRule};
pub use source::{FileVersion, FileVersionKey, LineNumber, Sha256, SourceError, SourceRow, SourceSequence};
pub use time::{
    Availability, AvailableAt, DistributedAt, DmdMinute, EstimateRule, EventTime, ListingTiming, PublishedAt,
    ReceivedAt, TimeError, UtcNanos,
};
