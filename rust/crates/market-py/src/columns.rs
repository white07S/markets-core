//! Answers as Arrow columns. Times are `timestamp[ns, UTC]`; exact numbers are
//! `decimal128(38, 18)`, never floats: a value that does not fit exactly is refused, never
//! rounded. Codes (status, lifecycle, unit, notation) are the store's.

use std::collections::HashMap;
use std::sync::Arc;

use arrow_array::builder::{ListBuilder, StringBuilder};
use arrow_array::{
    ArrayRef, Decimal128Array, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt64Array,
};
use arrow_schema::{ArrowError, Field, Schema, SchemaRef};
use market_core::{Availability, AvailableAt, BookLevel, Decimal, TradePrice, UtcNanos};
use market_engine::bars::Range;
use market_query::{QuoteBarRow, QuoteRow, Read, Revision, TradeBarRow, TradeRow};

/// What an answer is as of, as the schema's metadata.
pub(crate) type Metadata = HashMap<String, String>;

/// Digits after the point of every exact column.
pub(crate) const SCALE: i8 = 18;
/// Digits of every exact column.
const PRECISION: u8 = 38;
/// The first magnitude a `decimal128(38, _)` cannot hold.
const LIMIT: u128 = 100_000_000_000_000_000_000_000_000_000_000_000_000;

/// Why an answer could not be made into columns.
#[derive(Debug)]
pub(crate) enum ColumnError {
    /// An exact value does not fit `decimal128(38, 18)`.
    Decimal(Decimal),
    /// Arrow refused the columns: a defect of this module.
    Arrow(ArrowError),
}

impl std::fmt::Display for ColumnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Decimal(value) => write!(
                f,
                "{value} does not fit decimal128({PRECISION}, {SCALE}) exactly; it is not rounded"
            ),
            Self::Arrow(error) => write!(f, "arrow: {error}"),
        }
    }
}

impl std::error::Error for ColumnError {}

impl From<ArrowError> for ColumnError {
    fn from(error: ArrowError) -> Self {
        Self::Arrow(error)
    }
}

/// `value` as a `decimal128(38, 18)` integer, exactly.
fn exact(value: Decimal) -> Result<i128, ColumnError> {
    let normal = value.normalized();
    SCALE
        .unsigned_abs()
        .checked_sub(normal.scale())
        .and_then(|shift| 10_i128.checked_pow(u32::from(shift)))
        .and_then(|factor| normal.mantissa().checked_mul(factor))
        .filter(|scaled| scaled.unsigned_abs() < LIMIT)
        .ok_or(ColumnError::Decimal(value))
}

/// What an answer is as of, kept in the schema's metadata: `revision.batch` and
/// `revision.reviews` (absent when nothing was visible) and `read` (`serving` or `events`).
pub(crate) fn metadata(revision: Option<Revision>, read: Read) -> Metadata {
    let mut metadata = HashMap::new();
    if let Some(revision) = revision {
        metadata.insert("revision.batch".to_owned(), revision.batch.get().to_string());
        metadata.insert("revision.reviews".to_owned(), revision.reviews.to_string());
    }
    let read = match read {
        Read::Serving => "serving",
        Read::Events => "events",
    };
    metadata.insert("read".to_owned(), read.to_owned());
    metadata
}

/// Columns being built, each with its field.
#[derive(Default)]
struct Columns {
    fields: Vec<Field>,
    arrays: Vec<ArrayRef>,
}

impl Columns {
    fn push(&mut self, name: &str, nullable: bool, array: ArrayRef) {
        self.fields
            .push(Field::new(name, array.data_type().clone(), nullable));
        self.arrays.push(array);
    }

    fn int(&mut self, name: &str, values: impl Iterator<Item = i64>) {
        self.push(name, false, Arc::new(Int64Array::from_iter_values(values)));
    }

    fn count(&mut self, name: &str, values: impl Iterator<Item = Option<u64>>, nullable: bool) {
        self.push(name, nullable, Arc::new(values.collect::<UInt64Array>()));
    }

    fn time(&mut self, name: &str, values: impl Iterator<Item = Option<UtcNanos>>, nullable: bool) {
        let array: TimestampNanosecondArray = values.map(|at| at.map(UtcNanos::nanos)).collect();
        self.push(name, nullable, Arc::new(array.with_timezone("UTC")));
    }

    fn text<'a>(&mut self, name: &str, values: impl Iterator<Item = Option<&'a str>>, nullable: bool) {
        self.push(name, nullable, Arc::new(values.collect::<StringArray>()));
    }

    fn exact(
        &mut self,
        name: &str,
        values: impl Iterator<Item = Option<Decimal>>,
    ) -> Result<(), ColumnError> {
        let values = values
            .map(|value| value.map(exact).transpose())
            .collect::<Result<Vec<_>, _>>()?;
        let array = Decimal128Array::from(values).with_precision_and_scale(PRECISION, SCALE)?;
        self.push(name, true, Arc::new(array));
        Ok(())
    }

    /// The batch. Two columns of one name are refused: pyarrow could not tell them apart.
    fn finish(self, metadata: Metadata) -> Result<RecordBatch, ColumnError> {
        let mut names = std::collections::BTreeSet::new();
        if let Some(twice) = self.fields.iter().find(|field| !names.insert(field.name())) {
            return Err(ColumnError::Arrow(ArrowError::SchemaError(format!(
                "the column {} is named twice",
                twice.name()
            ))));
        }
        let schema: SchemaRef = Arc::new(Schema::new_with_metadata(self.fields, metadata));
        Ok(RecordBatch::try_new(schema, self.arrays)?)
    }
}

/// How an availability is known: `observed`, or the estimating rule as `name/version`.
fn method(available: AvailableAt) -> String {
    match available.method {
        Availability::Observed => "observed".to_owned(),
        Availability::Estimated(rule) => format!("{}/{}", rule.name(), rule.version()),
    }
}

/// The columns every row of the store carries: series, batch, availability, source.
fn row_columns<'a>(
    columns: &mut Columns,
    rows: impl Iterator<Item = (i64, i64, AvailableAt, i64, u32)> + Clone + 'a,
) {
    columns.int("series", rows.clone().map(|row| row.0));
    columns.int("batch", rows.clone().map(|row| row.1));
    columns.time("available_at", rows.clone().map(|row| Some(row.2.at)), false);
    let methods: Vec<String> = rows.clone().map(|row| method(row.2)).collect();
    columns.text("available_by", methods.iter().map(|m| Some(m.as_str())), false);
    columns.int("file_version", rows.clone().map(|row| row.3));
    columns.int("line", rows.map(|row| i64::from(row.4)));
}

/// Trade reports, one row each.
pub(crate) fn trades(rows: &[TradeRow], metadata: Metadata) -> Result<RecordBatch, ColumnError> {
    let mut columns = Columns::default();
    let fields = || rows.iter().map(|row| row.report.fields());
    row_columns(
        &mut columns,
        rows.iter().map(|row| {
            let source = row.report.fields().source;
            (
                row.series.get(),
                row.batch.get(),
                row.available,
                source.file_version.get(),
                source.line.get(),
            )
        }),
    );
    columns.text("status", rows.iter().map(|row| Some(row.status.code())), false);
    columns.text("lifecycle", fields().map(|f| Some(f.lifecycle.code())), false);
    columns.time(
        "executed_at",
        fields().map(|f| f.executed.map(|at| at.utc())),
        true,
    );
    columns.time(
        "published_at",
        fields().map(|f| f.published.map(|at| at.utc())),
        true,
    );
    columns.time(
        "distributed_at",
        fields().map(|f| f.distributed.map(|at| at.utc())),
        true,
    );
    columns.count("sequence", fields().map(|f| f.sequence.map(|s| s.get())), true);
    columns.exact(
        "price",
        fields().map(|f| match &f.price {
            TradePrice::Reported(price) => Some(price.value),
            TradePrice::Missing(_) => None,
        }),
    )?;
    columns.text(
        "missing_price",
        fields().map(|f| match &f.price {
            TradePrice::Reported(_) => None,
            TradePrice::Missing(missing) => missing.reason.map(|reason| reason.code()),
        }),
        true,
    );
    columns.text("price_unit", fields().map(|f| Some(f.price.unit().code())), false);
    columns.text(
        "notation",
        fields().map(|f| f.price.notation().map(|n| n.code())),
        true,
    );
    columns.exact("quantity", fields().map(|f| f.quantity.map(|q| q.value())))?;
    columns.exact("notional", fields().map(|f| f.notional.as_ref().map(|n| n.value)))?;
    columns.text(
        "notional_currency",
        fields().map(|f| {
            f.notional
                .as_ref()
                .and_then(|n| n.currency.as_ref())
                .map(|c| c.as_str())
        }),
        true,
    );
    columns.text(
        "execution_venue",
        fields().map(|f| f.execution_venue.as_ref().map(|m| m.as_str())),
        true,
    );
    columns.text(
        "transaction_id",
        fields().map(|f| f.transaction_id.as_ref().map(|t| t.as_str())),
        true,
    );
    let mut flags = ListBuilder::new(StringBuilder::new());
    for fields in fields() {
        for flag in fields.flags.iter() {
            flags.values().append_value(flag.as_str());
        }
        flags.append(true);
    }
    let flags = flags.finish();
    columns.push("flags", false, Arc::new(flags));
    columns.text(
        "instrument",
        fields().map(|f| f.instrument.as_ref().map(|i| i.as_str())),
        true,
    );
    columns.finish(metadata)
}

/// A book side's price, size, unit and notation: each side carries its own unit, which a quote
/// of a book may give differently for its bid and its offer.
fn level_columns<'a>(
    columns: &mut Columns,
    side: &str,
    levels: impl Iterator<Item = Option<&'a BookLevel>> + Clone,
) -> Result<(), ColumnError> {
    columns.exact(
        &format!("{side}_price"),
        levels.clone().map(|l| l.map(|l| l.price.value)),
    )?;
    columns.exact(
        &format!("{side}_size"),
        levels.clone().map(|l| l.map(|l| l.size.value())),
    )?;
    columns.text(
        &format!("{side}_unit"),
        levels.clone().map(|l| l.map(|l| l.price.unit.code())),
        true,
    );
    columns.text(
        &format!("{side}_notation"),
        levels.map(|l| l.and_then(|l| l.price.notation).map(|n| n.code())),
        true,
    );
    Ok(())
}

/// Quotes, one row each.
pub(crate) fn quotes(rows: &[QuoteRow], metadata: Metadata) -> Result<RecordBatch, ColumnError> {
    let mut columns = Columns::default();
    let fields = || rows.iter().map(|row| row.quote.fields());
    row_columns(
        &mut columns,
        rows.iter().map(|row| {
            let source = row.quote.fields().source;
            (
                row.series.get(),
                row.batch.get(),
                row.available,
                source.file_version.get(),
                source.line.get(),
            )
        }),
    );
    columns.time(
        "distributed_at",
        fields().map(|f| Some(f.distributed.utc())),
        false,
    );
    columns.count("sequence", fields().map(|f| f.sequence.map(|s| s.get())), true);
    level_columns(&mut columns, "bid", fields().map(|f| f.bid.as_ref()))?;
    level_columns(&mut columns, "offer", fields().map(|f| f.offer.as_ref()))?;
    columns.text(
        "instrument",
        fields().map(|f| f.instrument.as_ref().map(|i| i.as_str())),
        true,
    );
    columns.finish(metadata)
}

/// A bar's open, high, low and close, named after `prices`, and the times of its first and last
/// price, named after `times`.
fn range_columns<'a>(
    columns: &mut Columns,
    (prices, times): (&str, &str),
    ranges: impl Iterator<Item = Option<&'a Range>> + Clone,
) -> Result<(), ColumnError> {
    for (name, pick) in [
        ("open", (|r: &Range| r.open) as fn(&Range) -> Decimal),
        ("high", |r| r.high),
        ("low", |r| r.low),
        ("close", |r| r.close),
    ] {
        columns.exact(&format!("{prices}{name}"), ranges.clone().map(|r| r.map(pick)))?;
    }
    columns.time(
        &format!("{times}first_at"),
        ranges.clone().map(|r| r.map(|r| r.first)),
        true,
    );
    columns.time(
        &format!("{times}last_at"),
        ranges.map(|r| r.map(|r| r.last)),
        true,
    );
    Ok(())
}

/// Trade bars, one row per series, start and key. VWAP is `price_quantity / priced_quantity`.
pub(crate) fn trade_bars(rows: &[TradeBarRow], metadata: Metadata) -> Result<RecordBatch, ColumnError> {
    let mut columns = Columns::default();
    let bars = || rows.iter().map(|row| &row.bar);
    columns.int("series", rows.iter().map(|row| row.series.get()));
    columns.time("start", rows.iter().map(|row| Some(row.start)), false);
    columns.text(
        "price_unit",
        rows.iter().map(|row| Some(row.key.unit.code())),
        false,
    );
    columns.text(
        "notation",
        rows.iter().map(|row| row.key.notation.map(|n| n.code())),
        true,
    );
    columns.text(
        "venue",
        rows.iter().map(|row| row.key.venue.as_ref().map(|m| m.as_str())),
        true,
    );
    columns.time("first_at", bars().map(|b| Some(b.first)), false);
    columns.time("last_at", bars().map(|b| Some(b.last)), false);
    columns.count("reports", bars().map(|b| Some(b.reports)), false);
    range_columns(&mut columns, ("", "priced_"), bars().map(|b| b.prices.as_ref()))?;
    columns.exact("quantity", bars().map(|b| b.quantity))?;
    columns.exact("priced_quantity", bars().map(|b| b.priced_quantity))?;
    columns.exact("price_quantity", bars().map(|b| b.price_quantity))?;
    columns.exact("cash_turnover", bars().map(|b| b.cash_turnover))?;
    columns.time("last_available_at", bars().map(|b| Some(b.last_available)), false);
    columns.finish(metadata)
}

/// Quote minute bars, one row per series, minute and key.
pub(crate) fn quote_bars(rows: &[QuoteBarRow], metadata: Metadata) -> Result<RecordBatch, ColumnError> {
    let mut columns = Columns::default();
    let bars = || rows.iter().map(|row| &row.bar);
    columns.int("series", rows.iter().map(|row| row.series.get()));
    columns.time("start", rows.iter().map(|row| Some(row.start)), false);
    columns.text(
        "price_unit",
        rows.iter().map(|row| row.key.unit.as_ref().map(|u| u.code())),
        true,
    );
    columns.text(
        "notation",
        rows.iter().map(|row| row.key.notation.map(|n| n.code())),
        true,
    );
    columns.time("first_at", bars().map(|b| Some(b.first)), false);
    columns.time("last_at", bars().map(|b| Some(b.last)), false);
    columns.count("updates", bars().map(|b| Some(b.updates)), false);
    range_columns(&mut columns, ("mid_", "mid_"), bars().map(|b| b.mids.as_ref()))?;
    level_columns(&mut columns, "bid", bars().map(|b| b.bid.as_ref()))?;
    level_columns(&mut columns, "offer", bars().map(|b| b.offer.as_ref()))?;
    columns.exact("spread_time", bars().map(|b| b.spread_time))?;
    columns.int("valid_ns", bars().map(|b| b.valid_ns));
    columns.finish(metadata)
}
