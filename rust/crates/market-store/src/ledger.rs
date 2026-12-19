//! The batch ledger: commits one parsed file version at a time, with its events, and advances
//! the ingestion head **I**.
//!
//! ```text
//! open(key) ─▶ parse with the id ─▶ commit(file)
//!                                    ├─ series ids, committed on their own
//!                                    ├─ binary COPY into a session staging table
//!                                    └─ under the heads row lock: claim the version, next batch,
//!                                       route by the seals, ranges, errors, work item, head I
//! ```
//!
//! **Exactly once.** A version is identified by its [`FileVersionKey`]. [`commit`] claims the
//! key under the writer lock, in the transaction that writes its events and batch, so a version
//! is committed whole or not at all, and once. A retry after any failure, including a commit
//! whose reply was lost, answers [`Commit::AlreadyCommitted`] if the first attempt was applied.
//!
//! **Ids.** [`open`] answers the committed id of a key, or reserves a fresh id from the store's
//! sequence for the parser to stamp on every event. Each call may reserve another id; an unused
//! id is a harmless gap. Only ids from [`open`] may be committed.
//!
//! **Batches.** Batch numbers are contiguous and in commit order: the next number is taken under
//! the lock on `ingestion.heads`, in the transaction that advances `ingested`. An aborted
//! transaction advances nothing. A refused (quarantined) file records its version and reason
//! without a batch.
//!
//! **Originals.** The commit that claims a version also records it as pending upload
//! (`ingestion.original_uploads`, with the landing day), so every version's original gets a
//! second copy ([`crate::originals`]), a quarantined one's too.
//!
//! **Series.** The series of a file's rows are created in a short transaction of their own,
//! committed before the one that waits for the heads row. A commit that opens a chunk of an
//! event table takes a SHARE ROW EXCLUSIVE lock on the tables its keys reference
//! (`ref.event_series` among them); a writer that had inserted series and then waited for the
//! heads row would hold a lock that conflicts, while the writer holding the heads row waited for
//! it. A commit that fails afterwards leaves its new series behind, unused; a retry finds them.
//!
//! **Names.** The same transaction queues every ISIN of the file's rows for naming
//! (`ingestion.name_queue`, see [`crate::names`]), whatever the series key; an ISIN queued
//! before stays as it is.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use market_core::{
    Availability, BatchId, BookLevel, Decimal, Event, FileVersion, FileVersionId, FileVersionKey, IdError,
    IdScheme, InstrumentCode, LineNumber, Notation, SeriesKey, TradeFields, TradePrice,
};
use market_ingest::FileDate;
use postgres::binary_copy::BinaryCopyInWriter;
use postgres::types::{ToSql, Type};
use postgres::{Client, GenericClient, Transaction};

use crate::numeric::Numeric;

/// What the ledger knows of a file version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// Not committed: parse it with this freshly reserved id.
    Pending(FileVersionId),
    /// Committed under this id; nothing to do.
    Committed(FileVersionId),
}

/// One event row as stored: the event and the raw text of its line, kept for inspection until
/// rows can be read back from the originals.
#[derive(Debug, Clone, Copy)]
pub struct Row<'a> {
    /// The event.
    pub event: &'a Event,
    /// The line as delivered, without its line break.
    pub raw: &'a str,
}

/// What became of a file version's bytes.
#[derive(Debug, Clone, Copy)]
pub enum Content<'a> {
    /// The file was read: its events in line order, and how many rows were refused per reason.
    Parsed {
        /// The events.
        rows: &'a [Row<'a>],
        /// Refused rows per reason.
        rejections: &'a BTreeMap<String, usize>,
    },
    /// The whole file was refused for this reason; it is recorded without a batch.
    Refused {
        /// Why.
        reason: &'a str,
    },
}

/// A file version to commit.
#[derive(Debug, Clone, Copy)]
pub struct File<'a> {
    /// The version, with the id [`open`] gave it.
    pub version: &'a FileVersion,
    /// The landing area's day folder its original is kept in (`<feed>/<day>/<name>`), recorded
    /// for its upload ([`crate::originals`]); `None` when the caller keeps no original there.
    pub landed_on: Option<FileDate>,
    /// The header's fields as delivered (empty when the file has none).
    pub header: &'a [String],
    /// Its events or why it was refused.
    pub content: Content<'a>,
}

/// What a commit did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Commit {
    /// It committed the version, as this batch (`None` for a refused file), with this many rows
    /// routed to `market.late_events`.
    Applied {
        /// The batch, which is now the ingestion head.
        batch: Option<BatchId>,
        /// Rows older than their stream's sealed cutoff.
        late: u64,
    },
    /// The version was already committed, under this id; nothing changed.
    AlreadyCommitted(FileVersionId),
}

/// Why a row cannot be stored. Checked before anything is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowProblem {
    /// Its source row names another file version.
    OtherVersion,
    /// Its series belongs to another feed.
    OtherFeed,
    /// Its line does not follow the previous row's: lines must be unique and ascending.
    LineOrder,
    /// The raw line contains a NUL character, which PostgreSQL text cannot hold.
    NulInRawLine,
}

/// Why a commit or an open failed.
#[derive(Debug)]
pub enum LedgerError {
    /// PostgreSQL refused an operation or the connection failed. The outcome of a commit may be
    /// unknown: retry it, which is safe.
    Database(postgres::Error),
    /// A row of the file cannot be stored; nothing was written.
    Row {
        /// The row's line.
        line: LineNumber,
        /// What is wrong with it.
        problem: RowProblem,
    },
    /// A count does not fit the store's integers.
    TooLarge,
    /// An id read from the store is outside its domain.
    Id(IdError),
    /// A series the commit wrote could not be read back.
    SeriesNotFound,
}

impl From<postgres::Error> for LedgerError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl From<IdError> for LedgerError {
    fn from(error: IdError) -> Self {
        Self::Id(error)
    }
}

impl fmt::Display for LedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "batch ledger: {error}"),
            Self::Row { line, problem } => write!(f, "line {}: {problem:?}", line.get()),
            Self::TooLarge => f.write_str("a count does not fit a bigint"),
            Self::Id(error) => error.fmt(f),
            Self::SeriesNotFound => f.write_str("a series written by this commit was not found"),
        }
    }
}

impl std::error::Error for LedgerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Row { .. } | Self::TooLarge | Self::SeriesNotFound => None,
        }
    }
}

/// The committed id of `key`, or a freshly reserved one to parse the file with.
///
/// # Errors
/// [`LedgerError::Database`] when the store cannot be read.
pub fn open(client: &mut impl GenericClient, key: &FileVersionKey) -> Result<Opened, LedgerError> {
    if let Some(id) = committed(client, key)? {
        return Ok(Opened::Committed(id));
    }
    let id: i64 = client
        .query_one(
            "SELECT nextval(pg_get_serial_sequence('ingestion.file_versions', 'file_version_id'))",
            &[],
        )?
        .try_get(0)?;
    Ok(Opened::Pending(FileVersionId::new(id)?))
}

/// Commits `file` once, in one transaction of its own on `client`, durably before it returns.
///
/// # Errors
/// [`LedgerError::Row`] before anything is written when a row cannot be stored;
/// [`LedgerError::Database`] when PostgreSQL refuses or the connection fails, after which the
/// outcome may be unknown and a retry with the same file is safe.
pub fn commit(client: &mut Client, file: &File<'_>) -> Result<Commit, LedgerError> {
    let version = file.version;
    if let Content::Parsed { rows, .. } = file.content {
        check_rows(version, rows)?;
    }
    // The series first, in a transaction of their own (see the module's **Series**).
    let series = {
        let mut tx = client.transaction()?;
        // Skip the work for a version committed already; the claim below decides.
        if let Some(id) = committed(&mut tx, &version.key)? {
            return Ok(Commit::AlreadyCommitted(id));
        }
        let series = match file.content {
            Content::Parsed { rows, .. } => {
                queue_names(&mut tx, rows)?;
                series_ids(&mut tx, rows)?
            }
            Content::Refused { .. } => BTreeMap::new(),
        };
        tx.commit()?;
        series
    };
    let mut tx = client.transaction()?;
    tx.batch_execute("SET LOCAL synchronous_commit = on")?;
    if let Content::Parsed { rows, .. } = file.content {
        stage(&mut tx, rows, &series)?;
    }
    // The writer lock: one claim, one batch number and one head update at a time.
    let head: Option<i64> = tx
        .query_one("SELECT ingested FROM ingestion.heads FOR UPDATE", &[])?
        .try_get(0)?;
    if let Some(id) = committed(&mut tx, &version.key)? {
        return Ok(Commit::AlreadyCommitted(id));
    }
    insert_version(&mut tx, file)?;
    let id = version.id.get();
    let result = match file.content {
        Content::Refused { reason } => {
            tx.execute(
                "INSERT INTO ingestion.processing_errors (file_version_id, reason, occurrences)
                 VALUES ($1, $2, 1)",
                &[&id, &reason],
            )?;
            Commit::Applied { batch: None, late: 0 }
        }
        Content::Parsed { rows, rejections } => {
            let batch = BatchId::new(head.unwrap_or(0).checked_add(1).ok_or(LedgerError::TooLarge)?)?;
            let late = write_batch(&mut tx, file, batch, rows, rejections)?;
            Commit::Applied {
                batch: Some(batch),
                late,
            }
        }
    };
    tx.commit()?;
    Ok(result)
}

fn committed(
    client: &mut impl GenericClient,
    key: &FileVersionKey,
) -> Result<Option<FileVersionId>, LedgerError> {
    let row = client.query_opt(
        "SELECT file_version_id FROM ingestion.file_versions
          WHERE feed_id = $1::text AND logical_name = $2::text AND sha256 = $3",
        &[
            &key.feed.as_str(),
            &key.name.as_str(),
            &key.sha256.as_bytes().as_slice(),
        ],
    )?;
    Ok(row
        .map(|row| row.try_get(0))
        .transpose()?
        .map(FileVersionId::new)
        .transpose()?)
}

fn check_rows(version: &FileVersion, rows: &[Row<'_>]) -> Result<(), LedgerError> {
    let mut previous: Option<LineNumber> = None;
    for row in rows {
        let source = row.event.source();
        let fail = |problem| LedgerError::Row {
            line: source.line,
            problem,
        };
        if source.file_version != version.id {
            return Err(fail(RowProblem::OtherVersion));
        }
        if row.event.series().feed() != &version.key.feed {
            return Err(fail(RowProblem::OtherFeed));
        }
        if previous.is_some_and(|line| line >= source.line) {
            return Err(fail(RowProblem::LineOrder));
        }
        if row.raw.contains('\0') {
            return Err(fail(RowProblem::NulInRawLine));
        }
        previous = Some(source.line);
    }
    Ok(())
}

fn count(value: usize) -> Result<i64, LedgerError> {
    i64::try_from(value).map_err(|_| LedgerError::TooLarge)
}

const fn scheme(code: &InstrumentCode) -> &'static str {
    match code.scheme() {
        IdScheme::Isin => "isin",
        IdScheme::Upi => "upi",
    }
}

/// The series id of every distinct key of `rows`, creating the new ones. Keys are inserted in
/// their sorted order, so concurrent writers wait on each other's new keys without deadlock.
/// Queues the rows' ISINs for naming, in order, so concurrent writers take their keys alike.
fn queue_names(tx: &mut Transaction<'_>, rows: &[Row<'_>]) -> Result<(), LedgerError> {
    let isins: BTreeSet<&str> = rows
        .iter()
        .filter_map(|row| match row.event {
            Event::Quote(quote) => quote.fields().instrument.as_ref(),
            Event::Trade(report) => report.fields().instrument.as_ref(),
        })
        .filter_map(|code| match code {
            InstrumentCode::Isin(isin) => Some(isin.as_str()),
            InstrumentCode::Upi(_) => None,
        })
        .collect();
    if !isins.is_empty() {
        tx.execute(
            "INSERT INTO ingestion.name_queue (isin)
             SELECT isin FROM unnest($1::text[]) AS isin WHERE ref.isin_is_valid(isin) ORDER BY isin COLLATE \"C\"
             ON CONFLICT (isin) DO NOTHING",
            &[&Vec::from_iter(isins)],
        )?;
    }
    Ok(())
}

fn series_ids<'r>(
    tx: &mut Transaction<'_>,
    rows: &[Row<'r>],
) -> Result<BTreeMap<&'r SeriesKey, i64>, LedgerError> {
    let mut ids: BTreeMap<&SeriesKey, i64> = rows.iter().map(|row| (row.event.series(), 0)).collect();
    let Some(&first) = ids.keys().next() else {
        return Ok(ids);
    };
    let mut columns: [Vec<Option<&str>>; 6] = Default::default();
    for key in ids.keys() {
        let values = match key {
            SeriesKey::VenueBook {
                source_venue, book, ..
            } => [
                Some(source_venue.as_str()),
                Some(book.as_str()),
                None,
                None,
                None,
                None,
            ],
            SeriesKey::InstrumentMicCurrency {
                instrument,
                mic,
                currency,
                ..
            } => [
                None,
                None,
                Some(scheme(instrument)),
                Some(instrument.as_str()),
                Some(mic.as_str()),
                currency.as_ref().map(|currency| currency.as_str()),
            ],
        };
        for (column, value) in columns.iter_mut().zip(values) {
            column.push(value);
        }
    }
    let [venue, book, schemes, instrument, mic, currency] = &columns;
    let feed = first.feed().as_str();
    let args: [&(dyn ToSql + Sync); 7] = [&feed, venue, book, schemes, instrument, mic, currency];
    let keys = "unnest($2::text[], $3::text[], $4::text[], $5::text[], $6::text[], $7::text[])
                WITH ORDINALITY AS k(venue, book, scheme, instrument, mic, currency, n)";
    tx.execute(
        &format!(
            "INSERT INTO ref.event_series (feed_id, source_venue, book_id, scheme, instrument, mic, currency)
             SELECT $1::text, venue, book, scheme::market.id_scheme, instrument, mic, currency
               FROM {keys} ORDER BY n
             ON CONFLICT DO NOTHING"
        ),
        &args,
    )?;
    // Two joins, so each uses the unique index (a NULL never equals a NULL). The currency, absent
    // from a key priced in percent of nominal, is the index's last column: the equal prefix
    // before it narrows the scan to the instrument's lines on the MIC.
    let found = tx.query(
        &format!(
            "WITH k AS (SELECT * FROM {keys})
             SELECT k.n, e.series_id FROM k JOIN ref.event_series e
                 ON e.feed_id = $1::text AND e.source_venue = k.venue AND e.book_id = k.book
             UNION ALL
             SELECT k.n, e.series_id FROM k JOIN ref.event_series e
                 ON e.feed_id = $1::text AND k.venue IS NULL
                AND e.source_venue IS NULL AND e.book_id IS NULL
                AND e.scheme = k.scheme::market.id_scheme AND e.instrument = k.instrument
                AND e.mic = k.mic AND e.currency IS NOT DISTINCT FROM k.currency"
        ),
        &args,
    )?;
    let mut by_ordinal = BTreeMap::new();
    for row in found {
        by_ordinal.insert(row.try_get::<_, i64>(0)?, row.try_get::<_, i64>(1)?);
    }
    for (ordinal, id) in (1_i64..).zip(ids.values_mut()) {
        *id = *by_ordinal.get(&ordinal).ok_or(LedgerError::SeriesNotFound)?;
    }
    Ok(ids)
}

const STAGING: &str = "CREATE TEMP TABLE IF NOT EXISTS ledger_staging (
    line bigint NOT NULL,
    raw_line text NOT NULL,
    stream text NOT NULL,
    series_id bigint NOT NULL,
    event_ns bigint NOT NULL,
    source_sequence numeric,
    scheme text,
    instrument text,
    distributed_ns bigint,
    bid numeric, bid_unit text, bid_notation text, bid_size numeric,
    offer numeric, offer_unit text, offer_notation text, offer_size numeric,
    published_ns bigint,
    executed_ns bigint,
    execution_mic text,
    lifecycle text,
    transaction_id text,
    flags text[],
    price numeric, price_unit text, notation text, missing_price text,
    quantity numeric,
    notional numeric, notional_currency text,
    line_digest bytea,
    late boolean NOT NULL DEFAULT false
) ON COMMIT DELETE ROWS";

const COPY: &str = "COPY pg_temp.ledger_staging (line, raw_line, stream, series_id, event_ns,
    source_sequence, scheme, instrument, distributed_ns,
    bid, bid_unit, bid_notation, bid_size, offer, offer_unit, offer_notation, offer_size,
    published_ns, executed_ns, execution_mic, lifecycle, transaction_id, flags,
    price, price_unit, notation, missing_price, quantity, notional, notional_currency, line_digest)
    FROM STDIN (FORMAT binary)";

const COLUMNS: [Type; 31] = [
    Type::INT8,
    Type::TEXT,
    Type::TEXT,
    Type::INT8,
    Type::INT8,
    Type::NUMERIC,
    Type::TEXT,
    Type::TEXT,
    Type::INT8,
    Type::NUMERIC,
    Type::TEXT,
    Type::TEXT,
    Type::NUMERIC,
    Type::NUMERIC,
    Type::TEXT,
    Type::TEXT,
    Type::NUMERIC,
    Type::INT8,
    Type::INT8,
    Type::TEXT,
    Type::TEXT,
    Type::TEXT,
    Type::TEXT_ARRAY,
    Type::NUMERIC,
    Type::TEXT,
    Type::TEXT,
    Type::TEXT,
    Type::NUMERIC,
    Type::NUMERIC,
    Type::TEXT,
    Type::BYTEA,
];

/// One side of a quote: price, unit, notation, size.
pub(crate) type Side<'a> = (
    Option<Numeric>,
    Option<&'a str>,
    Option<&'static str>,
    Option<Numeric>,
);

pub(crate) fn side(level: Option<&BookLevel>) -> Side<'_> {
    level.map_or((None, None, None, None), |level| {
        (
            Some(Numeric(level.price.value)),
            Some(level.price.unit.code()),
            level.price.notation.map(Notation::code),
            Some(Numeric(level.size.value())),
        )
    })
}

/// The stream-specific columns of a trade report.
#[derive(Default)]
pub(crate) struct Trade<'a> {
    pub(crate) published: Option<i64>,
    pub(crate) executed: Option<i64>,
    pub(crate) mic: Option<&'a str>,
    pub(crate) lifecycle: Option<&'static str>,
    pub(crate) transaction: Option<&'a str>,
    pub(crate) flags: Option<Vec<&'a str>>,
    pub(crate) price: Option<Numeric>,
    pub(crate) unit: Option<&'a str>,
    pub(crate) notation: Option<&'static str>,
    pub(crate) missing: Option<&'static str>,
    pub(crate) quantity: Option<Numeric>,
    pub(crate) notional: Option<Numeric>,
    pub(crate) notional_currency: Option<&'a str>,
    pub(crate) line_digest: Option<&'a [u8]>,
}

pub(crate) fn trade(fields: &TradeFields) -> Trade<'_> {
    // A report without a price keeps its unit, its notation and its reason, if it gives one.
    let (price, unit, notation, missing) = match &fields.price {
        TradePrice::Reported(price) => (
            Some(Numeric(price.value)),
            Some(price.unit.code()),
            price.notation.map(Notation::code),
            None,
        ),
        TradePrice::Missing(missing) => (
            None,
            Some(missing.unit.code()),
            missing.notation.map(Notation::code),
            missing.reason.map(|reason| reason.code()),
        ),
    };
    Trade {
        published: fields.published.map(|at| at.utc().nanos()),
        executed: fields.executed.map(|at| at.utc().nanos()),
        mic: fields.execution_venue.as_ref().map(|mic| mic.as_str()),
        lifecycle: Some(fields.lifecycle.code()),
        transaction: fields.transaction_id.as_ref().map(|id| id.as_str()),
        flags: Some(fields.flags.iter().map(|flag| flag.as_str()).collect()),
        price,
        unit,
        notation,
        missing,
        quantity: fields.quantity.map(|quantity| Numeric(quantity.value())),
        notional: fields.notional.as_ref().map(|notional| Numeric(notional.value)),
        notional_currency: fields
            .notional
            .as_ref()
            .and_then(|notional| notional.currency.as_ref())
            .map(|currency| currency.as_str()),
        line_digest: fields
            .line_digest
            .as_ref()
            .map(|digest| digest.as_bytes().as_slice()),
    }
}

/// Binary COPY of `rows` into the session's staging table, emptied at every commit.
fn stage(
    tx: &mut Transaction<'_>,
    rows: &[Row<'_>],
    series: &BTreeMap<&SeriesKey, i64>,
) -> Result<(), LedgerError> {
    tx.batch_execute(STAGING)?;
    let mut writer = BinaryCopyInWriter::new(tx.copy_in(COPY)?, &COLUMNS);
    for row in rows {
        let event = row.event;
        let line = i64::from(event.line().get());
        let series_id = *series.get(event.series()).ok_or(LedgerError::SeriesNotFound)?;
        let at = event.ordering_key().at.nanos();
        let (stream, sequence, instrument, distributed, bid, offer, report) = match event {
            Event::Quote(quote) => {
                let fields = quote.fields();
                (
                    "quote",
                    fields.sequence,
                    fields.instrument.as_ref(),
                    Some(fields.distributed.utc().nanos()),
                    side(fields.bid.as_ref()),
                    side(fields.offer.as_ref()),
                    Trade::default(),
                )
            }
            Event::Trade(report) => {
                let fields = report.fields();
                (
                    "trade",
                    fields.sequence,
                    fields.instrument.as_ref(),
                    fields.distributed.map(|at| at.utc().nanos()),
                    side(None),
                    side(None),
                    trade(fields),
                )
            }
        };
        let sequence = sequence
            .map(|value| Decimal::from_parts(i128::from(value.get()), 0).map(Numeric))
            .transpose()
            .map_err(|_| LedgerError::TooLarge)?;
        let scheme = instrument.map(scheme);
        let instrument = instrument.map(InstrumentCode::as_str);
        writer.write(&[
            &line,
            &row.raw,
            &stream,
            &series_id,
            &at,
            &sequence,
            &scheme,
            &instrument,
            &distributed,
            &bid.0,
            &bid.1,
            &bid.2,
            &bid.3,
            &offer.0,
            &offer.1,
            &offer.2,
            &offer.3,
            &report.published,
            &report.executed,
            &report.mic,
            &report.lifecycle,
            &report.transaction,
            &report.flags,
            &report.price,
            &report.unit,
            &report.notation,
            &report.missing,
            &report.quantity,
            &report.notional,
            &report.notional_currency,
            &report.line_digest,
        ])?;
    }
    writer.finish()?;
    Ok(())
}

fn insert_version(tx: &mut Transaction<'_>, file: &File<'_>) -> Result<(), LedgerError> {
    let version = file.version;
    let (availability, rule, rule_version) = match version.available.method {
        Availability::Observed => ("observed", None, None),
        Availability::Estimated(rule) => ("estimated", Some(rule.name()), Some(i32::from(rule.version()))),
    };
    tx.execute(
        "INSERT INTO ingestion.file_versions (file_version_id, feed_id, logical_name, sha256, header,
             received_ns, available_ns, availability, rule_name, rule_version)
         OVERRIDING SYSTEM VALUE
         VALUES ($1, $2::text, $3::text, $4, $5, $6, $7, $8, $9, $10)",
        &[
            &version.id.get(),
            &version.key.feed.as_str(),
            &version.key.name.as_str(),
            &version.key.sha256.as_bytes().as_slice(),
            &file.header,
            &version.received.utc().nanos(),
            &version.available.at.nanos(),
            &availability,
            &rule,
            &rule_version,
        ],
    )?;
    tx.execute(
        "INSERT INTO ingestion.original_uploads (file_version_id, landed_on) VALUES ($1, $2::text::date)",
        &[&version.id.get(), &file.landed_on.map(|day| day.to_string())],
    )?;
    Ok(())
}

/// Everything of a parsed file after its version: the batch, the routed events, lineage of
/// ranges and errors, the projection work item and the head. Returns the late rows.
fn write_batch(
    tx: &mut Transaction<'_>,
    file: &File<'_>,
    batch: BatchId,
    rows: &[Row<'_>],
    rejections: &BTreeMap<String, usize>,
) -> Result<u64, LedgerError> {
    let version = file.version;
    let feed = version.key.feed.as_str();
    let (id, batch_id) = (version.id.get(), batch.get());
    let received = version.received.utc().nanos();
    // A row older than its stream's sealed cutoff goes to late_events, by receipt.
    let late = tx.execute(
        "UPDATE pg_temp.ledger_staging s SET late = true FROM ingestion.seals c
          WHERE c.feed_id = $1::text AND c.stream::text = s.stream AND s.event_ns < c.sealed_before_ns",
        &[&feed],
    )?;
    let mut rejected: i64 = 0;
    let (mut reasons, mut counts) = (Vec::new(), Vec::new());
    for (reason, &n) in rejections {
        if n > 0 {
            let n = count(n)?;
            rejected = rejected.checked_add(n).ok_or(LedgerError::TooLarge)?;
            reasons.push(reason.as_str());
            counts.push(n);
        }
    }
    tx.execute(
        "INSERT INTO ingestion.batches (batch_id, file_version_id, committed_ns, accepted, rejected, late)
         VALUES ($1, $2, (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000, $3, $4, $5)",
        &[
            &batch_id,
            &id,
            &count(rows.len())?,
            &rejected,
            &i64::try_from(late).map_err(|_| LedgerError::TooLarge)?,
        ],
    )?;
    let args: [&(dyn ToSql + Sync); 4] = [&batch_id, &feed, &id, &received];
    let common = "$1::bigint, $2::text, series_id, $3::bigint, line, raw_line, source_sequence,
                  scheme::market.id_scheme, instrument, $4::bigint, distributed_ns";
    let quote = "bid, bid_unit, bid_notation::market.notation, bid_size,
                 offer, offer_unit, offer_notation::market.notation, offer_size";
    let trade = "published_ns, executed_ns, execution_mic, lifecycle::market.lifecycle, transaction_id,
                 flags, price, price_unit, notation::market.notation,
                 missing_price::market.missing_price, quantity, notional, notional_currency, line_digest";
    let event_columns = "chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line,
                         source_sequence, scheme, instrument, received_ns, distributed_ns";
    let quote_columns =
        "bid, bid_unit, bid_notation, bid_size, offer, offer_unit, offer_notation, offer_size";
    let trade_columns = "published_ns, executed_ns, execution_mic, lifecycle, transaction_id, flags,
                         price, price_unit, notation, missing_price, quantity, notional, notional_currency, line_digest";
    tx.execute(
        &format!(
            "INSERT INTO market.quote_events ({event_columns}, {quote_columns})
             SELECT market.floor_micros(event_ns), {common}, {quote}
               FROM pg_temp.ledger_staging WHERE stream = 'quote' AND NOT late"
        ),
        &args,
    )?;
    tx.execute(
        &format!(
            "INSERT INTO market.trade_reports ({event_columns}, {trade_columns})
             SELECT market.floor_micros(event_ns), {common}, {trade}
               FROM pg_temp.ledger_staging WHERE stream = 'trade' AND NOT late"
        ),
        &args,
    )?;
    if late > 0 {
        tx.execute(
            &format!(
                "INSERT INTO market.late_events ({event_columns}, {quote_columns}, {trade_columns}, stream)
                 SELECT market.floor_micros($4), {common}, {quote}, {trade}, stream::market.stream
                   FROM pg_temp.ledger_staging WHERE late"
            ),
            &args,
        )?;
    }
    tx.execute(
        "INSERT INTO ingestion.affected_ranges (batch_id, series_id, stream, first_ns, last_ns)
         SELECT $1, series_id, stream::market.stream, min(event_ns), max(event_ns)
           FROM pg_temp.ledger_staging GROUP BY series_id, stream",
        &[&batch_id],
    )?;
    tx.execute(
        "INSERT INTO ingestion.processing_errors (file_version_id, reason, occurrences)
         SELECT $1, reason, n FROM unnest($2::text[], $3::bigint[]) AS e(reason, n)",
        &[&id, &reasons, &counts],
    )?;
    tx.execute(
        "INSERT INTO ingestion.projection_work (batch_id) VALUES ($1)",
        &[&batch_id],
    )?;
    tx.execute("UPDATE ingestion.heads SET ingested = $1", &[&batch_id])?;
    Ok(late)
}
