//! A file's bytes into quote or trade events, with every row it refuses counted and explained.
//!
//! The Python parser (`python/src/markets_core/ingest.py`) is the reference: the same headings,
//! the same line numbers, the same rows kept and skipped on the files it reads cleanly. Where
//! this parser differs it is stricter, and says so per row instead of storing a gap:
//!
//! - a value that is not a plain decimal, a valid code or a valid time refuses its row, where
//!   Python stores the value as missing and counts it;
//! - a report without a publication time keeps it unknown (`published: None`), where Python
//!   places it at the file's minute and flags it as estimated;
//! - the notional is the one the row reports, never price × quantity;
//! - a row needs a series key (declared per feed), and a quote side with a price needs a size; a
//!   report priced in percent of nominal without a currency is keyed without one, as Python
//!   stores it;
//! - flags are a set (code order, no repeats), where Python keeps them as delivered.

use std::collections::BTreeMap;
use std::fmt;

use market_core::{
    BookLevel, CodeError, Currency, Decimal, DecimalError, DistributedAt, Event, EventError, EventTime,
    FeedId, FileVersionId, FlagCode, IdScheme, InstrumentCode, KeyFields, Lifecycle, LineNumber, Mic,
    MissingPrice, MissingPriceReason, Notation, Notional, Price, PriceError, PriceUnit, PublishedAt,
    Quantity, QuoteEvent, QuoteFields, SeriesKey, SeriesKeyError, SeriesKeyRule, Sha256, SourceRow,
    TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use sha2::Digest;

use crate::layout::{Column, Columns, HeaderError, Kind};
use crate::text;

/// What the parser needs to know about a feed: its id, what it publishes, and how its rows are
/// keyed into series.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Feed {
    /// The feed's id.
    pub id: FeedId,
    /// Pre-trade or post-trade.
    pub kind: Kind,
    /// The series key the feed declares.
    pub key: SeriesKeyRule,
}

/// Why a row was refused. The row stays in the original file; nothing of it is stored as an
/// event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RowError {
    /// The instrument identifier is blank (Python: "no ISIN: line skipped").
    NoInstrument,
    /// A field the row needs is blank.
    Blank(Column),
    /// A time that is not an RFC 3339 timestamp with an offset, or is outside the range of
    /// nanoseconds since 1970 in an `i64`.
    Time(Column),
    /// A number that is not a plain decimal of at most 28 digits.
    Number(Column, DecimalError),
    /// A code that is not valid (an ISIN check digit, a MIC, a currency, a flag, an id).
    Code(Column, CodeError),
    /// A notation or missing-price code that is not known, or a negative quantity.
    Price(Column, PriceError),
    /// An instrument identifier type other than blank, `ISIN` or `UPI`.
    UnknownScheme(String),
    /// A quote side has a price but no size.
    NoSize(Column),
    /// A trade has both a price and a reason for having none.
    PriceAndMissingReason,
    /// The row's series key cannot be built: a key field is blank or invalid.
    SeriesKey(SeriesKeyError),
    /// The event contradicts itself (key, lifecycle flags, missing transaction id or times).
    Event(EventError),
}

impl RowError {
    /// A short stable name of the kind of problem, without the row's values, for counting.
    #[must_use]
    pub fn kind(&self) -> String {
        match self {
            Self::NoInstrument => "no instrument identifier".to_owned(),
            Self::Blank(column) => format!("{column}: blank"),
            Self::Time(column) => format!("{column}: not a time"),
            Self::Number(column, _) => format!("{column}: not a number"),
            Self::Code(column, _) => format!("{column}: invalid code"),
            Self::Price(column, _) => format!("{column}: refused"),
            Self::UnknownScheme(_) => "instrument identifier type: unknown".to_owned(),
            Self::NoSize(column) => format!("{column}: price without a size"),
            Self::PriceAndMissingReason => "price: both a price and a missing-price reason".to_owned(),
            Self::SeriesKey(SeriesKeyError::Blank(part)) => format!("series key: {part} blank"),
            Self::SeriesKey(SeriesKeyError::Invalid(part, _)) => format!("series key: {part} invalid"),
            Self::Event(error) => format!("event: {error}"),
        }
    }
}

impl fmt::Display for RowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoInstrument => f.write_str("the instrument identifier is blank"),
            Self::Blank(column) => write!(f, "the {column} is blank"),
            Self::Time(column) => write!(f, "the {column} is not an RFC 3339 time in range"),
            Self::Number(column, error) => write!(f, "the {column} is not a number: {error}"),
            Self::Code(column, error) => write!(f, "the {column} is not valid: {error}"),
            Self::Price(column, error) => write!(f, "the {column} is refused: {error}"),
            Self::UnknownScheme(text) => write!(f, "unknown instrument identifier type {text:?}"),
            Self::NoSize(column) => write!(f, "the {column} has a price but no size"),
            Self::PriceAndMissingReason => {
                f.write_str("the trade has both a price and a missing-price reason")
            }
            Self::SeriesKey(error) => write!(f, "no series: {error}"),
            Self::Event(error) => write!(f, "refused: {error}"),
        }
    }
}

impl std::error::Error for RowError {}

/// A refused row: its line and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    /// The line, numbered as the events' lines are.
    pub line: LineNumber,
    /// Why.
    pub reason: RowError,
}

/// Why a whole file was refused. Its layout or encoding is not one this parser reads, so it is
/// quarantined with this reason; no row of it is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileError {
    /// The bytes are not UTF-8 (a leading byte-order mark is allowed).
    NotUtf8,
    /// No header line, or a blank one.
    NoHeader,
    /// The header does not give the columns the feed needs, or gives one twice.
    Header(HeaderError),
    /// More lines than a line number can count.
    TooManyLines,
    /// The file name is not a minute file of the feed's kind.
    Name(String),
}

impl fmt::Display for FileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotUtf8 => f.write_str("not UTF-8"),
            Self::NoHeader => f.write_str("empty, no header line"),
            Self::Header(error) => write!(f, "header: {error}"),
            Self::TooManyLines => f.write_str("more lines than a line number can count"),
            Self::Name(name) => write!(f, "not a minute file of this feed: {name:?}"),
        }
    }
}

impl std::error::Error for FileError {}

/// A parsed file: its header, the events read, and the rows refused.
///
/// Every non-empty line after the header is either an event or a rejection, once; an empty line
/// is neither but still takes its line number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFile {
    /// The header's fields as delivered.
    pub header: Vec<String>,
    /// The events, in line order.
    pub events: Vec<Event>,
    /// The refused rows, in line order.
    pub rejections: Vec<Rejection>,
}

impl ParsedFile {
    /// How many rows were refused, per kind of problem ([`RowError::kind`]).
    #[must_use]
    pub fn rejection_counts(&self) -> BTreeMap<String, usize> {
        let mut counts = BTreeMap::new();
        for rejection in &self.rejections {
            let count: &mut usize = counts.entry(rejection.reason.kind()).or_default();
            *count = count.saturating_add(1);
        }
        counts
    }
}

/// Parses the bytes of one file version of `feed`.
///
/// # Errors
/// A [`FileError`] when the file as a whole cannot be read: not UTF-8, no header, or a header
/// without the columns the feed needs. A row that cannot be read is a [`Rejection`], not an
/// error.
pub fn parse(feed: &Feed, version: FileVersionId, bytes: &[u8]) -> Result<ParsedFile, FileError> {
    let lines = lines(bytes)?;
    let mut reader = text::FieldReader::new();
    let mut rows = lines.iter();
    let header = match rows.next() {
        Some(first) if !first.trim().is_empty() => reader.fields(first),
        Some(_) | None => return Err(FileError::NoHeader),
    };
    let columns = Columns::map(&header, feed.kind, feed.key).map_err(FileError::Header)?;
    let mut parsed = ParsedFile {
        header,
        events: Vec::new(),
        rejections: Vec::new(),
    };
    for (index, raw) in rows.enumerate() {
        let line = u32::try_from(index)
            .ok()
            .and_then(|index| index.checked_add(1))
            .and_then(|number| LineNumber::new(number).ok())
            .ok_or(FileError::TooManyLines)?;
        if raw.is_empty() {
            continue;
        }
        let row = Row {
            feed,
            columns: &columns,
            fields: reader.fields(raw),
            source: SourceRow {
                file_version: version,
                line,
            },
        };
        match row.event() {
            Ok(event) => parsed.events.push(event),
            Err(reason) => parsed.rejections.push(Rejection { line, reason }),
        }
    }
    Ok(parsed)
}

/// The lines of a file as [`parse`] numbers them: the header is line 0, and an event's
/// [`LineNumber`] is its index here. Each line is as delivered, without its line break.
///
/// # Errors
/// [`FileError::NotUtf8`] when the bytes are not UTF-8 (a leading byte-order mark is allowed).
pub fn lines(bytes: &[u8]) -> Result<Vec<&str>, FileError> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    let text = std::str::from_utf8(bytes).map_err(|_| FileError::NotUtf8)?;
    Ok(text::lines(text))
}

/// The line digest of a stored post-trade line, read with its file's header, exactly as
/// [`parse`] takes it of a new report (`TradeFields::line_digest`). For reports stored before
/// digests were kept. `None` when the header is not a post-trade layout this parser reads.
#[must_use]
pub fn trade_line_digest(header: &[String], raw: &str) -> Option<Sha256> {
    let columns = Columns::map(header, Kind::PostTrade, SeriesKeyRule::InstrumentMicCurrency)
        .or_else(|_| Columns::map(header, Kind::PostTrade, SeriesKeyRule::VenueBook))
        .ok()?;
    Some(line_digest(&columns, &text::FieldReader::new().fields(raw)))
}

/// The digest of a whole line for telling whether one report repeats another: every field as
/// delivered, in its place, except the publication and distribution times (empty) and the
/// lifecycle flags `CANC` and `AMND` (blanked in the flags field). Each field is length-prefixed,
/// so field boundaries count, and trailing empty fields are dropped, so a short row and the same
/// row padded agree.
fn line_digest(columns: &Columns, fields: &[String]) -> Sha256 {
    let times = [Column::Published, Column::Distributed].map(|column| columns.index(column));
    let flags = columns.index(Column::Flags);
    let mut kept: Vec<String> = fields
        .iter()
        .enumerate()
        .map(|(index, field)| {
            if times.contains(&Some(index)) {
                String::new()
            } else if flags == Some(index) {
                field
                    .split(',')
                    .map(|flag| if matches!(flag, "CANC" | "AMND") { "" } else { flag })
                    .collect::<Vec<_>>()
                    .join(",")
            } else {
                field.clone()
            }
        })
        .collect();
    while kept.last().is_some_and(String::is_empty) {
        kept.pop();
    }
    let mut hasher = sha2::Sha256::new();
    for field in &kept {
        hasher.update(u64::try_from(field.len()).unwrap_or(u64::MAX).to_be_bytes());
        hasher.update(field.as_bytes());
    }
    Sha256::from_bytes(hasher.finalize().into())
}

/// One data row being read.
struct Row<'a> {
    feed: &'a Feed,
    columns: &'a Columns,
    fields: Vec<String>,
    source: SourceRow,
}

impl Row<'_> {
    fn get(&self, column: Column) -> &str {
        self.columns.get(&self.fields, column)
    }

    fn event(&self) -> Result<Event, RowError> {
        if self.get(Column::Instrument).trim().is_empty() {
            return Err(RowError::NoInstrument);
        }
        match self.feed.kind {
            Kind::PreTrade => self.quote().map(Event::Quote),
            Kind::PostTrade => self.trade().map(Event::Trade),
        }
    }

    fn scheme(&self) -> Result<IdScheme, RowError> {
        match self.get(Column::InstrumentScheme) {
            "" | "ISIN" => Ok(IdScheme::Isin),
            "UPI" => Ok(IdScheme::Upi),
            other => Err(RowError::UnknownScheme(other.to_owned())),
        }
    }

    fn series(&self, scheme: IdScheme, notation: Option<Notation>) -> Result<SeriesKey, RowError> {
        let fields = KeyFields {
            source_venue: self.get(Column::SourceVenue),
            book: self.get(Column::Book),
            scheme,
            instrument: self.get(Column::Instrument),
            mic: self.get(Column::Venue),
            currency: self.get(Column::Currency),
            notation,
        };
        self.feed
            .key
            .key(&self.feed.id, &fields)
            .map_err(RowError::SeriesKey)
    }

    fn instrument(&self, scheme: IdScheme) -> Result<InstrumentCode, RowError> {
        InstrumentCode::parse(scheme, self.get(Column::Instrument))
            .map_err(|error| RowError::Code(Column::Instrument, error))
    }

    /// A time field: `None` when empty.
    fn time(&self, column: Column) -> Result<Option<UtcNanos>, RowError> {
        let text = self.get(column);
        if text.is_empty() {
            return Ok(None);
        }
        time(text).map(Some).ok_or(RowError::Time(column))
    }

    /// A number field: `None` when empty.
    fn number(&self, column: Column) -> Result<Option<Decimal>, RowError> {
        let text = self.get(column);
        if text.is_empty() {
            return Ok(None);
        }
        Decimal::parse(text)
            .map(Some)
            .map_err(|error| RowError::Number(column, error))
    }

    fn quantity(&self, column: Column) -> Result<Option<Quantity>, RowError> {
        self.number(column)?
            .map(|value| Quantity::new(value).map_err(|error| RowError::Price(column, error)))
            .transpose()
    }

    /// A code field: `None` when blank.
    fn code<T>(
        &self,
        column: Column,
        parse: impl FnOnce(&str) -> Result<T, CodeError>,
    ) -> Result<Option<T>, RowError> {
        let text = self.get(column);
        if text.is_empty() {
            return Ok(None);
        }
        parse(text)
            .map(Some)
            .map_err(|error| RowError::Code(column, error))
    }

    fn quote(&self) -> Result<QuoteEvent, RowError> {
        let distributed = self
            .time(Column::Distributed)?
            .ok_or(RowError::Blank(Column::Distributed))?;
        let instrument = self.instrument(IdScheme::Isin)?;
        let series = self.series(IdScheme::Isin, None)?;
        // Every value is read, so a malformed one refuses the row even on a side with no order.
        let bid = (self.number(Column::Bid)?, self.quantity(Column::BidSize)?);
        let offer = (self.number(Column::Offer)?, self.quantity(Column::OfferSize)?);
        let fields = QuoteFields {
            source: self.source,
            series,
            instrument: Some(instrument),
            distributed: DistributedAt::new(distributed),
            sequence: None,
            bid: side(bid, Column::Bid)?,
            offer: side(offer, Column::Offer)?,
        };
        QuoteEvent::new(fields).map_err(RowError::Event)
    }

    fn trade(&self) -> Result<TradeEvent, RowError> {
        let scheme = self.scheme()?;
        let instrument = self.instrument(scheme)?;
        let executed = self.time(Column::Executed)?.map(EventTime::new);
        let published = self.time(Column::Published)?.map(PublishedAt::new);
        let distributed = self.time(Column::Distributed)?.map(DistributedAt::new);
        let currency = self.code(Column::Currency, Currency::parse)?;
        let notation = match self.get(Column::Notation) {
            "" => None,
            code => {
                Some(Notation::from_code(code).map_err(|error| RowError::Price(Column::Notation, error))?)
            }
        };
        let price = match (self.number(Column::Price)?, self.get(Column::MissingPrice)) {
            (Some(value), "") => TradePrice::Reported(Price {
                value,
                notation,
                unit: currency.map_or(PriceUnit::NotReported, PriceUnit::Currency),
            }),
            (Some(_), _) => return Err(RowError::PriceAndMissingReason),
            (None, reason) => TradePrice::Missing(MissingPrice {
                reason: match reason {
                    "" => None,
                    code => Some(
                        MissingPriceReason::from_code(code)
                            .map_err(|error| RowError::Price(Column::MissingPrice, error))?,
                    ),
                },
                notation,
                unit: currency.map_or(PriceUnit::NotReported, PriceUnit::Currency),
            }),
        };
        let notional = match self.number(Column::Notional)? {
            Some(value) => Some(Notional {
                value,
                currency: self.code(Column::NotionalCurrency, Currency::parse)?,
            }),
            None => None,
        };
        let flags = self
            .get(Column::Flags)
            .split(',')
            .filter(|flag| !flag.is_empty())
            .map(|flag| FlagCode::parse(flag).map_err(|error| RowError::Code(Column::Flags, error)))
            .collect::<Result<Vec<_>, _>>()?;
        let flags = TradeFlags::new(flags);
        // A row with both flags is refused by `TradeEvent::new` as a cancellation that also
        // amends.
        let lifecycle = if flags.contains("CANC") {
            Lifecycle::Cancel
        } else if flags.contains("AMND") {
            Lifecycle::Amend
        } else {
            Lifecycle::New
        };
        let fields = TradeFields {
            source: self.source,
            series: self.series(scheme, notation)?,
            instrument: Some(instrument),
            lifecycle,
            executed,
            published,
            distributed,
            sequence: None,
            price,
            quantity: self.quantity(Column::Quantity)?,
            notional,
            execution_venue: self.code(Column::Venue, Mic::parse)?,
            transaction_id: self.code(Column::TransactionId, TransactionId::parse)?,
            flags,
            line_digest: Some(line_digest(self.columns, &self.fields)),
        };
        TradeEvent::new(fields).map_err(RowError::Event)
    }
}

/// One side of a quote: no order when the price is absent or zero (the feeds' mark for an empty
/// side), whatever the size says; otherwise the price in the book's own unit and its size.
fn side(
    (price, size): (Option<Decimal>, Option<Quantity>),
    column: Column,
) -> Result<Option<BookLevel>, RowError> {
    match price {
        None => Ok(None),
        Some(value) if value.is_zero() => Ok(None),
        Some(value) => {
            let size = size.ok_or(RowError::NoSize(column))?;
            Ok(Some(BookLevel {
                price: Price {
                    value,
                    notation: None,
                    unit: PriceUnit::BookUnit,
                },
                size,
            }))
        }
    }
}

/// An RFC 3339 time, `YYYY-MM-DDTHH:MM:SS`, an optional fraction of one to nine digits, and `Z`
/// or an offset `±HH:MM` of at most `23:59`, as nanoseconds since 1970.
///
/// The shape is checked here and the calendar arithmetic left to `jiff`. A leap second (`:60`)
/// is refused: `jiff` would read it as `:59`, which turns one valid instant into another and
/// can make two rows' times equal.
fn time(text: &str) -> Option<UtcNanos> {
    let (stamp, offset) = match text.strip_suffix('Z') {
        Some(stamp) => (stamp, None),
        None => {
            let at = text.len().checked_sub(6)?;
            (text.get(..at)?, Some(text.get(at..)?))
        }
    };
    let (whole, fraction) = match stamp.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (stamp, None),
    };
    let shaped = |text: &str, shape: &str| {
        text.len() == shape.len()
            && text.bytes().zip(shape.bytes()).all(|(b, s)| match s {
                b'd' => b.is_ascii_digit(),
                b'+' => b == b'+' || b == b'-',
                other => b == other,
            })
    };
    let fraction_ok =
        fraction.is_none_or(|f| (1..=9).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()));
    if !shaped(whole, "dddd-dd-ddTdd:dd:dd")
        || !fraction_ok
        || offset.is_some_and(|offset| !shaped(offset, "+dd:dd") || !offset_in_range(offset))
        || whole.get(17..) == Some("60")
    {
        return None;
    }
    let at: jiff::Timestamp = text.parse().ok()?;
    i64::try_from(at.as_nanosecond()).ok().map(UtcNanos::from_nanos)
}

/// Whether an offset `±HH:MM`, already of that shape, is within RFC 3339's `±23:59`. `jiff`
/// accepts up to `±25:59`, which would move a time into a neighbouring day.
fn offset_in_range(offset: &str) -> bool {
    let (hours, minutes) = (offset.get(1..3), offset.get(4..6));
    hours.is_some_and(|h| h <= "23") && minutes.is_some_and(|m| m <= "59")
}
