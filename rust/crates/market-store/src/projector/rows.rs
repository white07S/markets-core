//! Stored rows rebuilt into domain values through their validated constructors, and the series
//! keys they need. A row is read by position through [`Columns`]: a PostgreSQL row, or a row of
//! the archive laid out the same way, so both are rebuilt by the same rules.

use std::collections::BTreeMap;

use market_core::{
    BookLevel, Currency, Decimal, DistributedAt, EventTime, FeedId, FileVersionId, FlagCode, IdScheme,
    InstrumentCode, Lifecycle, LineNumber, Mic, MissingPrice, MissingPriceReason, Notation, Notional, Price,
    PriceUnit, PublishedAt, Quantity, QuoteEvent, QuoteFields, SeriesId, SeriesKey, Sha256, SourceRow,
    SourceSequence, SourceVenue, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId, UtcNanos,
    VenueBookId,
};
use market_engine::bars::{Range, TradeBar, TradeBarKey};
use market_engine::lifecycle::TradeStatus;
use postgres::{GenericClient, Row};

use super::ProjectError;

fn stored(what: &str) -> ProjectError {
    ProjectError::Stored(what.to_owned())
}

/// Stored columns read by position, each `None` when NULL.
pub(crate) trait Columns {
    /// A `bigint` column.
    fn int(&self, index: usize) -> Result<Option<i64>, ProjectError>;
    /// A text column.
    fn text(&self, index: usize) -> Result<Option<String>, ProjectError>;
    /// A `text[]` column.
    fn texts(&self, index: usize) -> Result<Option<Vec<String>>, ProjectError>;
    /// A `bytea` column.
    fn bytes(&self, index: usize) -> Result<Option<Vec<u8>>, ProjectError>;
    /// A `boolean` column.
    fn boolean(&self, index: usize) -> Result<Option<bool>, ProjectError>;
}

impl Columns for Row {
    fn int(&self, index: usize) -> Result<Option<i64>, ProjectError> {
        Ok(self.try_get(index)?)
    }

    fn text(&self, index: usize) -> Result<Option<String>, ProjectError> {
        Ok(self.try_get(index)?)
    }

    fn texts(&self, index: usize) -> Result<Option<Vec<String>>, ProjectError> {
        Ok(self.try_get(index)?)
    }

    fn bytes(&self, index: usize) -> Result<Option<Vec<u8>>, ProjectError> {
        Ok(self.try_get(index)?)
    }

    fn boolean(&self, index: usize) -> Result<Option<bool>, ProjectError> {
        Ok(self.try_get(index)?)
    }
}

/// A text column, `None` when NULL.
fn text(row: &impl Columns, index: usize) -> Result<Option<String>, ProjectError> {
    row.text(index)
}

/// A column that is never NULL.
fn required<T>(value: Option<T>, what: &str) -> Result<T, ProjectError> {
    value.ok_or_else(|| stored(what))
}

fn int(row: &impl Columns, index: usize, what: &str) -> Result<i64, ProjectError> {
    required(row.int(index)?, what)
}

pub(super) fn decimal(row: &impl Columns, index: usize) -> Result<Option<Decimal>, ProjectError> {
    text(row, index)?
        .map(|value| Decimal::parse(&value).map_err(|_| stored("numeric")))
        .transpose()
}

fn parsed<T, E>(
    value: Option<String>,
    parse: impl Fn(&str) -> Result<T, E>,
    what: &str,
) -> Result<Option<T>, ProjectError> {
    value
        .map(|value| parse(&value).map_err(|_| stored(what)))
        .transpose()
}

fn nanos(row: &impl Columns, index: usize) -> Result<Option<UtcNanos>, ProjectError> {
    Ok(row.int(index)?.map(UtcNanos::from_nanos))
}

pub(super) fn unit(text: &str) -> Result<PriceUnit, ProjectError> {
    match text {
        "book" => Ok(PriceUnit::BookUnit),
        "not_reported" => Ok(PriceUnit::NotReported),
        currency => Ok(PriceUnit::Currency(
            Currency::parse(currency).map_err(|_| stored("price unit"))?,
        )),
    }
}

pub(super) fn notation(row: &impl Columns, index: usize) -> Result<Option<Notation>, ProjectError> {
    parsed(text(row, index)?, Notation::from_code, "notation")
}

fn source(row: &impl Columns, file_version: usize, line: usize) -> Result<SourceRow, ProjectError> {
    let line = u32::try_from(int(row, line, "line")?).map_err(|_| stored("line"))?;
    Ok(SourceRow {
        file_version: FileVersionId::new(int(row, file_version, "file version")?)?,
        line: LineNumber::new(line).map_err(|_| stored("line"))?,
    })
}

fn sequence(row: &impl Columns, index: usize) -> Result<Option<SourceSequence>, ProjectError> {
    parsed(
        text(row, index)?,
        |v| v.parse::<u64>().map(SourceSequence::new),
        "source sequence",
    )
}

fn instrument(
    row: &impl Columns,
    scheme: usize,
    code: usize,
) -> Result<Option<InstrumentCode>, ProjectError> {
    match (text(row, scheme)?.as_deref(), text(row, code)?) {
        (None, None) => Ok(None),
        (Some(scheme), Some(code)) => {
            let scheme = match scheme {
                "isin" => IdScheme::Isin,
                "upi" => IdScheme::Upi,
                _ => return Err(stored("instrument scheme")),
            };
            Ok(Some(
                InstrumentCode::parse(scheme, &code).map_err(|_| stored("instrument"))?,
            ))
        }
        (Some(_), None) | (None, Some(_)) => Err(stored("instrument")),
    }
}

/// Series keys by id, read once per projection.
#[derive(Debug, Default)]
pub(crate) struct SeriesKeys(BTreeMap<i64, SeriesKey>);

impl SeriesKeys {
    /// Reads the keys of `ids` not read yet.
    pub(crate) fn load(
        &mut self,
        client: &mut impl GenericClient,
        ids: impl IntoIterator<Item = i64>,
    ) -> Result<(), ProjectError> {
        let missing: Vec<i64> = ids.into_iter().filter(|id| !self.0.contains_key(id)).collect();
        if missing.is_empty() {
            return Ok(());
        }
        let rows = client.query(
            "SELECT series_id, feed_id::text, source_venue::text, book_id::text, scheme::text,
                    instrument::text, mic::text, currency::text
               FROM ref.event_series WHERE series_id = ANY($1::bigint[])",
            &[&missing],
        )?;
        for row in rows {
            let feed = FeedId::parse(&row.try_get::<_, String>(1)?).map_err(|_| stored("feed"))?;
            let key = match (text(&row, 2)?, text(&row, 3)?) {
                (Some(venue), Some(book)) => SeriesKey::VenueBook {
                    feed,
                    source_venue: SourceVenue::parse(&venue).map_err(|_| stored("source venue"))?,
                    book: VenueBookId::parse(&book).map_err(|_| stored("book"))?,
                },
                (None, None) => SeriesKey::InstrumentMicCurrency {
                    feed,
                    instrument: instrument(&row, 4, 5)?.ok_or_else(|| stored("series instrument"))?,
                    mic: parsed(text(&row, 6)?, Mic::parse, "series MIC")?
                        .ok_or_else(|| stored("series MIC"))?,
                    currency: parsed(text(&row, 7)?, Currency::parse, "series currency")?
                        .ok_or_else(|| stored("series currency"))?,
                },
                (Some(_), None) | (None, Some(_)) => return Err(stored("series key")),
            };
            self.0.insert(row.try_get(0)?, key);
        }
        Ok(())
    }

    fn get(&self, id: i64) -> Result<SeriesKey, ProjectError> {
        self.0.get(&id).cloned().ok_or_else(|| stored("series"))
    }
}

/// The columns of a trade row, aliased `t`, in the order [`trade`] reads them. A report stored
/// without a digest has the one backfilled for it (`market.line_digests`, see
/// [`crate::digests`]), if any. The raw line is read only for a report stored without a digest,
/// the one case that may need it.
pub(crate) const TRADE: &str = "t.file_version_id, t.line::bigint, t.series_id, t.received_ns,
    t.source_sequence::text, t.scheme::text, t.instrument::text, t.distributed_ns, t.published_ns,
    t.executed_ns, t.execution_mic::text, t.lifecycle::text, t.transaction_id::text, t.flags,
    t.price::text, t.price_unit::text, t.notation::text, t.missing_price::text, t.quantity::text,
    t.notional::text, t.notional_currency::text,
    coalesce(t.line_digest, (SELECT d.line_digest FROM market.line_digests d
                              WHERE d.file_version_id = t.file_version_id AND d.line = t.line)),
    CASE WHEN t.line_digest IS NULL THEN t.raw_line END";

/// The header of the trade row's file, aliased `f`, after [`TRADE`] and its status columns:
/// read, like the raw line, only for a report stored without a digest.
pub(crate) const HEADER: &str = "CASE WHEN t.line_digest IS NULL THEN f.header END";

/// A stored trade report with what the projector needs beside it.
#[derive(Debug)]
pub(crate) struct StoredTrade {
    pub(crate) event: TradeEvent,
    pub(crate) series: SeriesId,
    pub(crate) received: i64,
    /// Whether it is kept in `market.late_events`.
    pub(crate) late: bool,
    pub(crate) available: UtcNanos,
    /// Its stored status, for a report projected before.
    pub(crate) status: Option<TradeStatus>,
}

/// The stored line digest of a trade row, or its backfilled one, or for a report stored before
/// digests were kept and not backfilled, the one the parser takes of its raw line read with its
/// file's header. `None` only when the header
/// is not a layout the parser reads, and then the report repeats no line.
fn line_digest(row: &impl Columns) -> Result<Option<Sha256>, ProjectError> {
    if let Some(bytes) = row.bytes(21)? {
        let bytes = <[u8; 32]>::try_from(bytes).map_err(|_| stored("line digest"))?;
        return Ok(Some(Sha256::from_bytes(bytes)));
    }
    let raw = required(row.text(22)?, "raw line")?;
    let header = required(row.texts(26)?, "file header")?;
    Ok(market_ingest::trade_line_digest(&header, &raw))
}

/// A trade row: [`TRADE`], then `late`, `available_ns`, the stored status (or NULL) and the
/// file's header.
pub(crate) fn trade(row: &impl Columns, keys: &SeriesKeys) -> Result<StoredTrade, ProjectError> {
    let series = int(row, 2, "series")?;
    let lifecycle = match text(row, 11)?.as_deref() {
        Some("new") => Lifecycle::New,
        Some("cancel") => Lifecycle::Cancel,
        Some("amend") => Lifecycle::Amend,
        Some("supplement") => Lifecycle::Supplement,
        Some(_) | None => return Err(stored("lifecycle")),
    };
    let flags = required(row.texts(13)?, "flags")?;
    let flags = flags
        .iter()
        .map(|flag| FlagCode::parse(flag).map_err(|_| stored("flag")))
        .collect::<Result<Vec<_>, _>>()?;
    let price_unit = text(row, 15)?.map(|value| unit(&value)).transpose()?;
    let notation = notation(row, 16)?;
    let price = match (decimal(row, 14)?, price_unit) {
        (Some(value), Some(unit)) => TradePrice::Reported(Price {
            value,
            notation,
            unit,
        }),
        (None, Some(unit)) => TradePrice::Missing(MissingPrice {
            reason: parsed(text(row, 17)?, MissingPriceReason::from_code, "missing price")?,
            notation,
            unit,
        }),
        (Some(_) | None, None) => return Err(stored("price unit")),
    };
    let notional = decimal(row, 19)?
        .map(|value| -> Result<Notional, ProjectError> {
            Ok(Notional {
                value,
                currency: parsed(text(row, 20)?, Currency::parse, "notional currency")?,
            })
        })
        .transpose()?;
    let event = TradeEvent::new(TradeFields {
        source: source(row, 0, 1)?,
        series: keys.get(series)?,
        instrument: instrument(row, 5, 6)?,
        lifecycle,
        executed: nanos(row, 9)?.map(EventTime::new),
        published: nanos(row, 8)?.map(PublishedAt::new),
        distributed: nanos(row, 7)?.map(DistributedAt::new),
        sequence: sequence(row, 4)?,
        price,
        quantity: decimal(row, 18)?
            .map(|value| Quantity::new(value).map_err(|_| stored("quantity")))
            .transpose()?,
        notional,
        execution_venue: parsed(text(row, 10)?, Mic::parse, "execution MIC")?,
        transaction_id: parsed(text(row, 12)?, TransactionId::parse, "transaction id")?,
        flags: TradeFlags::new(flags),
        line_digest: line_digest(row)?,
    })
    .map_err(|_| stored("trade report"))?;
    Ok(StoredTrade {
        event,
        series: SeriesId::new(series)?,
        received: int(row, 3, "receipt time")?,
        late: required(row.boolean(23)?, "late")?,
        available: UtcNanos::from_nanos(int(row, 24, "availability")?),
        status: parsed(
            text(row, 25)?,
            |code| TradeStatus::from_code(code).ok_or(()),
            "trade status",
        )?,
    })
}

/// The columns of a quote row, aliased `t`, in the order [`quote`] reads them.
pub(crate) const QUOTE: &str = "t.file_version_id, t.line::bigint, t.series_id, t.source_sequence::text,
    t.scheme::text, t.instrument::text, t.distributed_ns,
    t.bid::text, t.bid_unit::text, t.bid_notation::text, t.bid_size::text,
    t.offer::text, t.offer_unit::text, t.offer_notation::text, t.offer_size::text";

fn level(row: &impl Columns, first: usize) -> Result<Option<BookLevel>, ProjectError> {
    let price = decimal(row, first)?;
    let unit_text = text(row, first.saturating_add(1))?;
    let notation = notation(row, first.saturating_add(2))?;
    let size = decimal(row, first.saturating_add(3))?;
    match (price, unit_text, size) {
        (None, None, None) => Ok(None),
        (Some(value), Some(unit_text), Some(size)) => Ok(Some(BookLevel {
            price: Price {
                value,
                notation,
                unit: unit(&unit_text)?,
            },
            size: Quantity::new(size).map_err(|_| stored("size"))?,
        })),
        _ => Err(stored("book level")),
    }
}

/// A quote row: [`QUOTE`].
pub(crate) fn quote(row: &impl Columns, keys: &SeriesKeys) -> Result<(SeriesId, QuoteEvent), ProjectError> {
    let series = int(row, 2, "series")?;
    let distributed = nanos(row, 6)?.ok_or_else(|| stored("distribution time"))?;
    let event = QuoteEvent::new(QuoteFields {
        source: source(row, 0, 1)?,
        series: keys.get(series)?,
        instrument: instrument(row, 4, 5)?,
        distributed: DistributedAt::new(distributed),
        sequence: sequence(row, 3)?,
        bid: level(row, 7)?,
        offer: level(row, 11)?,
    })
    .map_err(|_| stored("quote"))?;
    Ok((SeriesId::new(series)?, event))
}

/// The columns of a trade bar, aliased `m`, in the order [`trade_bar`] reads them.
pub(crate) const TRADE_BAR: &str = "m.series_id, m.unit::text, m.notation::text, m.execution_mic::text,
    m.first_ns, m.last_ns, m.reports, m.priced_first_ns, m.priced_last_ns,
    m.open::text, m.high::text, m.low::text, m.close::text,
    m.quantity::text, m.priced_quantity::text, m.price_quantity::text, m.cash_turnover::text,
    m.last_available_ns";

/// A stored trade minute: [`TRADE_BAR`].
pub(crate) fn trade_bar(row: &Row) -> Result<(SeriesId, TradeBarKey, TradeBar), ProjectError> {
    let key = TradeBarKey {
        unit: unit(&text(row, 1)?.ok_or_else(|| stored("bar unit"))?)?,
        notation: notation(row, 2)?,
        venue: parsed(text(row, 3)?, Mic::parse, "bar MIC")?,
    };
    let prices = match (
        nanos(row, 7)?,
        nanos(row, 8)?,
        decimal(row, 9)?,
        decimal(row, 10)?,
        decimal(row, 11)?,
        decimal(row, 12)?,
    ) {
        (Some(first), Some(last), Some(open), Some(high), Some(low), Some(close)) => Some(Range {
            first,
            last,
            open,
            high,
            low,
            close,
        }),
        (None, None, None, None, None, None) => None,
        _ => return Err(stored("bar prices")),
    };
    let bar = TradeBar {
        first: nanos(row, 4)?.ok_or_else(|| stored("bar time"))?,
        last: nanos(row, 5)?.ok_or_else(|| stored("bar time"))?,
        reports: u64::try_from(row.try_get::<_, i64>(6)?).map_err(|_| stored("reports"))?,
        prices,
        quantity: decimal(row, 13)?,
        priced_quantity: decimal(row, 14)?,
        price_quantity: decimal(row, 15)?,
        cash_turnover: decimal(row, 16)?,
        last_available: nanos(row, 17)?.ok_or_else(|| stored("bar availability"))?,
    };
    Ok((SeriesId::new(row.try_get(0)?)?, key, bar))
}
