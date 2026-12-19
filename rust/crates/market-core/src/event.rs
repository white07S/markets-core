//! Quote and trade events, with their source row and their deterministic order.

use std::collections::BTreeSet;
use std::fmt;

use crate::codes::{FlagCode, InstrumentCode, Mic, TransactionId};
use crate::price::{Notional, Price, PriceUnit, Quantity, TradePrice};
use crate::series::{KeyPart, SeriesKey};
use crate::source::{LineNumber, Sha256, SourceRow, SourceSequence};
use crate::time::{DistributedAt, EventTime, PublishedAt, UtcNanos};

/// Why an event was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventError {
    /// A trade report has neither a publication time nor an execution time.
    NoTime,
    /// A cancellation, amendment or supplement has no transaction id, so it cannot name the
    /// report it changes.
    NoTransactionId(Lifecycle),
    /// A field the event repeats from its series key says something else: the instrument
    /// identifier, the MIC of execution, or a price's currency (a price of an
    /// instrument-keyed series must be in the key's currency).
    KeyMismatch(KeyPart),
    /// The lifecycle contradicts the correction flags: a cancellation carries `CANC` and not
    /// `AMND`, an amendment `AMND` and not `CANC`, any other report neither.
    LifecycleFlags(Lifecycle),
}

impl fmt::Display for EventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoTime => f.write_str("trade report has neither a publication nor an execution time"),
            Self::NoTransactionId(lifecycle) => {
                write!(f, "{lifecycle:?} report has no transaction id")
            }
            Self::KeyMismatch(part) => write!(f, "the event's {part} differs from its series key"),
            Self::LifecycleFlags(lifecycle) => {
                write!(f, "{lifecycle:?} report contradicts its CANC or AMND flag")
            }
        }
    }
}

impl std::error::Error for EventError {}

/// The deterministic order of events within a stream: the original timestamp, then the source's
/// sequence where the feed has one (rows without one first), then file version and line.
///
/// The tie-break makes replay reproducible; it cannot recover an order the source never
/// published.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct OrderingKey {
    /// The event's original timestamp.
    pub at: UtcNanos,
    /// The source's sequence number, if any.
    pub sequence: Option<SourceSequence>,
    /// The source row.
    pub source: SourceRow,
}

/// One side of the top of a book: a price and the size available at it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BookLevel {
    /// The price.
    pub price: Price,
    /// The size at that price.
    pub size: Quantity,
}

/// Checks the fields an event repeats from its series key. A book-keyed series names no
/// instrument, MIC or currency, so there is nothing to compare; its attributes are checked
/// against reference data when the series is resolved.
fn check_key<'a>(
    series: &SeriesKey,
    instrument: Option<&InstrumentCode>,
    venue: Option<&Mic>,
    units: impl IntoIterator<Item = &'a PriceUnit>,
) -> Result<(), EventError> {
    match series {
        SeriesKey::VenueBook { .. } => Ok(()),
        SeriesKey::InstrumentMicCurrency {
            instrument: key_instrument,
            mic,
            currency,
            ..
        } => {
            if instrument.is_some_and(|given| given != key_instrument) {
                return Err(EventError::KeyMismatch(KeyPart::Instrument));
            }
            if venue.is_some_and(|given| given != mic) {
                return Err(EventError::KeyMismatch(KeyPart::Mic));
            }
            // A key without a currency takes only prices that report none.
            let in_key_currency = |unit: &PriceUnit| match unit {
                PriceUnit::Currency(given) => currency.as_ref() == Some(given),
                PriceUnit::NotReported => currency.is_none(),
                PriceUnit::BookUnit => false,
            };
            if units.into_iter().all(in_key_currency) {
                Ok(())
            } else {
                Err(EventError::KeyMismatch(KeyPart::Currency))
            }
        }
    }
}

/// Everything a quote carries, for [`QuoteEvent::new`] to check.
///
/// A side with no order is `None`; how a feed marks that (a zero price, a blank field) is the
/// parser's to read, so a zero never stands for an absent side here.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QuoteFields {
    /// The row it came from.
    pub source: SourceRow,
    /// The series it belongs to.
    pub series: SeriesKey,
    /// The instrument identifier the row gives, if any; a checked attribute when the series is
    /// keyed by book.
    pub instrument: Option<InstrumentCode>,
    /// When the source distributed the row; the quote's original timestamp.
    pub distributed: DistributedAt,
    /// The source's sequence number, if the feed has one.
    pub sequence: Option<SourceSequence>,
    /// The best bid, if there is one.
    pub bid: Option<BookLevel>,
    /// The best offer, if there is one.
    pub offer: Option<BookLevel>,
}

/// A change of the best bid and offer of one book. Built only by [`QuoteEvent::new`], so it
/// agrees with its series key.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QuoteEvent(QuoteFields);

impl QuoteEvent {
    /// Checks a quote.
    ///
    /// # Errors
    /// [`EventError::KeyMismatch`] when the instrument identifier or a side's price unit differs
    /// from what the series key states.
    pub fn new(fields: QuoteFields) -> Result<Self, EventError> {
        let units = fields
            .bid
            .iter()
            .chain(fields.offer.iter())
            .map(|level| &level.price.unit);
        check_key(&fields.series, fields.instrument.as_ref(), None, units)?;
        Ok(Self(fields))
    }

    /// The quote's fields.
    #[must_use]
    pub const fn fields(&self) -> &QuoteFields {
        &self.0
    }

    /// Gives the fields back.
    #[must_use]
    pub fn into_fields(self) -> QuoteFields {
        self.0
    }

    /// The quote's place in the deterministic order: by distribution time.
    #[must_use]
    pub const fn ordering_key(&self) -> OrderingKey {
        OrderingKey {
            at: self.0.distributed.utc(),
            sequence: self.0.sequence,
            source: self.0.source,
        }
    }
}

/// What a trade report does to the trade its transaction id names.
///
/// The report says which it is (by the feed's flags); whether it applies to an earlier report is
/// decided later, by a lifecycle rule over the feed's reports in publication order, and a report
/// that cannot be matched stays as observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Lifecycle {
    /// A first report of a trade.
    New,
    /// Withdraws an earlier report with the same transaction id (`CANC`); in the source studied it
    /// repeats the withdrawn report's whole line.
    Cancel,
    /// A full new version of a report with the same transaction id (`AMND`), normally after a
    /// cancellation of it.
    Amend,
    /// The deferred full details of a report first published with details omitted, under the same
    /// transaction id.
    Supplement,
}

impl Lifecycle {
    /// The lifecycle as stored and shown.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Cancel => "cancel",
            Self::Amend => "amend",
            Self::Supplement => "supplement",
        }
    }
}

/// The MiFID II flags a trade report carries, as reported, without order or repeats.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TradeFlags(BTreeSet<FlagCode>);

impl TradeFlags {
    /// The set of these flags.
    pub fn new(flags: impl IntoIterator<Item = FlagCode>) -> Self {
        Self(flags.into_iter().collect())
    }

    /// Whether the flag `code` is set.
    #[must_use]
    pub fn contains(&self, code: &str) -> bool {
        self.0.iter().any(|flag| flag.as_str() == code)
    }

    /// The flags, in code order.
    pub fn iter(&self) -> impl Iterator<Item = &FlagCode> {
        self.0.iter()
    }

    /// Whether no flag is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// Everything a trade report carries, for [`TradeEvent::new`] to check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeFields {
    /// The row it came from.
    pub source: SourceRow,
    /// The series it belongs to.
    pub series: SeriesKey,
    /// The instrument identifier the row gives, if any.
    pub instrument: Option<InstrumentCode>,
    /// What the report does.
    pub lifecycle: Lifecycle,
    /// When the trade executed, if the row says.
    pub executed: Option<EventTime>,
    /// When the report was published, if the row says. An absent time stays unknown.
    pub published: Option<PublishedAt>,
    /// When the source distributed the row, if the row says.
    pub distributed: Option<DistributedAt>,
    /// The source's sequence number, if the feed has one.
    pub sequence: Option<SourceSequence>,
    /// The price, or why there is none.
    pub price: TradePrice,
    /// The quantity, if reported.
    pub quantity: Option<Quantity>,
    /// The notional, if reported.
    pub notional: Option<Notional>,
    /// The MIC of the venue of execution, if reported.
    pub execution_venue: Option<Mic>,
    /// The provider's transaction id, if reported.
    pub transaction_id: Option<TransactionId>,
    /// The flags, deferral flags included.
    pub flags: TradeFlags,
    /// The SHA-256 of the report's whole line as the source delivered it, apart from what a
    /// correction may change without being another report: the publication and distribution
    /// times, and the lifecycle flags (`CANC`, `AMND`), blanked. It covers fields this type does
    /// not hold, so two reports repeat each other's line only if their digests agree. The
    /// adapter that reads the line computes it; `None` when it has none, and then no line can be
    /// shown to repeat this one.
    pub line_digest: Option<Sha256>,
}

/// A published trade report. Built only by [`TradeEvent::new`], so every report has a time to be
/// ordered by, agrees with its series key and its flags, and every correction names a
/// transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TradeEvent {
    fields: TradeFields,
    /// Publication time, else execution time: fixed at construction.
    at: UtcNanos,
}

impl TradeEvent {
    /// Checks a report.
    ///
    /// # Errors
    /// [`EventError::NoTime`] without a publication or execution time;
    /// [`EventError::KeyMismatch`] when the instrument identifier, the MIC of execution or the
    /// price's unit differs from what the series key states; [`EventError::LifecycleFlags`] when
    /// the lifecycle contradicts the `CANC` or `AMND` flag; [`EventError::NoTransactionId`] for a
    /// cancellation, amendment or supplement without a transaction id.
    pub fn new(fields: TradeFields) -> Result<Self, EventError> {
        let at = match (fields.published, fields.executed) {
            (Some(published), _) => published.utc(),
            (None, Some(executed)) => executed.utc(),
            (None, None) => return Err(EventError::NoTime),
        };
        // A report without a price still states its currency, which must agree with the key.
        let units = Some(fields.price.unit());
        check_key(
            &fields.series,
            fields.instrument.as_ref(),
            fields.execution_venue.as_ref(),
            units,
        )?;
        let marks = (fields.flags.contains("CANC"), fields.flags.contains("AMND"));
        let expected = match fields.lifecycle {
            Lifecycle::New | Lifecycle::Supplement => (false, false),
            Lifecycle::Cancel => (true, false),
            Lifecycle::Amend => (false, true),
        };
        if marks != expected {
            return Err(EventError::LifecycleFlags(fields.lifecycle));
        }
        match fields.lifecycle {
            Lifecycle::New => {}
            Lifecycle::Cancel | Lifecycle::Amend | Lifecycle::Supplement => {
                if fields.transaction_id.is_none() {
                    return Err(EventError::NoTransactionId(fields.lifecycle));
                }
            }
        }
        Ok(Self { fields, at })
    }

    /// The report's fields.
    #[must_use]
    pub const fn fields(&self) -> &TradeFields {
        &self.fields
    }

    /// Gives the fields back.
    #[must_use]
    pub fn into_fields(self) -> TradeFields {
        self.fields
    }

    /// The report's place in the deterministic order: by publication time, or by execution time
    /// when the row has no publication time.
    #[must_use]
    pub const fn ordering_key(&self) -> OrderingKey {
        OrderingKey {
            at: self.at,
            sequence: self.fields.sequence,
            source: self.fields.source,
        }
    }
}

/// One event of either stream, as a file's parser produces and a store keeps it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A pre-trade row.
    Quote(QuoteEvent),
    /// A post-trade row.
    Trade(TradeEvent),
}

impl Event {
    /// The row it came from.
    #[must_use]
    pub const fn source(&self) -> SourceRow {
        match self {
            Self::Quote(quote) => quote.fields().source,
            Self::Trade(trade) => trade.fields().source,
        }
    }

    /// The line it was read from.
    #[must_use]
    pub const fn line(&self) -> LineNumber {
        self.source().line
    }

    /// The series it belongs to.
    #[must_use]
    pub const fn series(&self) -> &SeriesKey {
        match self {
            Self::Quote(quote) => &quote.fields().series,
            Self::Trade(trade) => &trade.fields().series,
        }
    }

    /// Its place in its stream's deterministic order.
    #[must_use]
    pub const fn ordering_key(&self) -> OrderingKey {
        match self {
            Self::Quote(quote) => quote.ordering_key(),
            Self::Trade(trade) => trade.ordering_key(),
        }
    }
}
