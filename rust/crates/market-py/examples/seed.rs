//! Made-up data for the Python tests (`tests/`): a scratch database, migrated, with a feed of
//! three trade files and one quote file committed by the ledger and projected.
//!
//! ```text
//! seed create <server url> <database>   prints {"trades": <series id>, "quotes": <series id>}
//! seed drop <server url> <database>     drops the database and the roles the migration made
//! ```
//!
//! Times are seconds after 2026-01-05T10:00Z:
//!
//! - `trades-1`, available at 100 (observed): T1 executed at 10, published at 11, 100 at 10;
//!   a trade without a transaction id executed at 20, published at 21, 50 at 11.
//! - `trades-2`, available at 200 (observed): T1 cancelled (published at 150) and amended to
//!   10.5 (published at 151).
//! - `trades-3`, available at 120 (estimated): a trade executed at 70, published at 71, 10 at 12.
//! - `quotes-1`, available at 90 (observed): quotes of a book at 5 (9.9 / 10.1), 50
//!   (9.95 / 10.05) and 65 (10 / 10.2), each side 10.
#![allow(
    clippy::arithmetic_side_effects,
    reason = "made-up times computed from small constants"
)]

use std::collections::BTreeMap;
use std::error::Error;

use market_core::{
    Availability, AvailableAt, BookLevel, Currency, DistributedAt, EstimateRule, Event, EventTime, FeedId,
    FileName, FileVersion, FileVersionId, FileVersionKey, FlagCode, IdScheme, KeyFields, Lifecycle,
    LineNumber, Mic, Notation, Price, PriceUnit, PublishedAt, Quantity, QuoteEvent, QuoteFields, ReceivedAt,
    SeriesKeyRule, Sha256, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId,
    UtcNanos,
};
use market_store::ledger::{self, Commit, Content, File, Opened, Row};
use postgres::{Client, Config, NoTls};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// 2026-01-05T10:00Z.
const T0: i64 = 1_767_607_200_000_000_000;
const SECOND: i64 = 1_000_000_000;

/// The roles the migration creates; dropped with the database.
const ROLES: &str = "markets_ingest, markets_read, markets_publish, markets_evict";

fn at(seconds: i64) -> UtcNanos {
    UtcNanos::from_nanos(T0 + seconds * SECOND)
}

fn feed() -> Result<FeedId> {
    Ok(FeedId::parse("example")?)
}

fn source(version: FileVersionId, line: u32) -> Result<SourceRow> {
    Ok(SourceRow {
        file_version: version,
        line: LineNumber::new(line)?,
    })
}

/// A trade of the instrument-keyed series.
fn trade(
    version: FileVersionId,
    line: u32,
    (transaction, lifecycle): (Option<&str>, Lifecycle),
    (executed, published): (i64, i64),
    (price, quantity): (&str, &str),
) -> Result<Event> {
    let key = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "QZ4417020139",
        mic: "ZXAA",
        currency: "EUR",
    };
    let flags = match lifecycle {
        Lifecycle::Cancel => vec![FlagCode::parse("CANC")?],
        Lifecycle::Amend => vec![FlagCode::parse("AMND")?],
        Lifecycle::New | Lifecycle::Supplement => Vec::new(),
    };
    // A cancellation repeats its original's line, so the digest leaves out the publication
    // time and the lifecycle mark.
    let mut digest = [0_u8; 32];
    for (index, byte) in format!("{transaction:?}|{executed}|{price}|{quantity}")
        .bytes()
        .enumerate()
    {
        if let Some(slot) = digest.get_mut(index % 32) {
            *slot = slot.wrapping_mul(31).wrapping_add(byte);
        }
    }
    Ok(Event::Trade(TradeEvent::new(TradeFields {
        source: source(version, line)?,
        series: SeriesKeyRule::InstrumentMicCurrency.key(&feed()?, &key)?,
        instrument: None,
        lifecycle,
        executed: Some(EventTime::new(at(executed))),
        published: Some(PublishedAt::new(at(published))),
        distributed: None,
        sequence: None,
        price: TradePrice::Reported(Price {
            value: price.parse()?,
            notation: Some(Notation::Monetary),
            unit: PriceUnit::Currency(Currency::parse("EUR")?),
        }),
        quantity: Some(Quantity::new(quantity.parse()?)?),
        notional: None,
        execution_venue: Some(Mic::parse("ZXAA")?),
        transaction_id: transaction.map(TransactionId::parse).transpose()?,
        flags: TradeFlags::new(flags),
        line_digest: Some(Sha256::from_bytes(digest)),
    })?))
}

/// A quote of the book-keyed series.
fn quote(version: FileVersionId, line: u32, seconds: i64, bid: &str, offer: &str) -> Result<Event> {
    let key = KeyFields {
        source_venue: "1",
        book: "42",
        scheme: IdScheme::Isin,
        instrument: "",
        mic: "",
        currency: "",
    };
    let level = |price: &str| -> Result<BookLevel> {
        Ok(BookLevel {
            price: Price {
                value: price.parse()?,
                notation: None,
                unit: PriceUnit::BookUnit,
            },
            size: Quantity::new("10".parse()?)?,
        })
    };
    Ok(Event::Quote(QuoteEvent::new(QuoteFields {
        source: source(version, line)?,
        series: SeriesKeyRule::VenueBook.key(&feed()?, &key)?,
        instrument: None,
        distributed: DistributedAt::new(at(seconds)),
        sequence: None,
        bid: Some(level(bid)?),
        offer: Some(level(offer)?),
    })?))
}

/// Reserves a version of the file `name`, available at `available`.
fn version(writer: &mut Client, name: &str, available: AvailableAt) -> Result<FileVersion> {
    let mut digest = [7_u8; 32];
    for (index, byte) in name.bytes().enumerate() {
        if let Some(slot) = digest.get_mut(index % 32) {
            *slot ^= byte;
        }
    }
    let key = FileVersionKey {
        feed: feed()?,
        name: FileName::parse(name)?,
        sha256: Sha256::from_bytes(digest),
    };
    let Opened::Pending(id) = ledger::open(writer, &key)? else {
        return Err(format!("{name} is committed already").into());
    };
    Ok(FileVersion {
        id,
        key,
        received: ReceivedAt::new(at(3_600)),
        available,
    })
}

/// Commits the events `make` gives for a new version of `name`.
fn commit(
    writer: &mut Client,
    name: &str,
    available: AvailableAt,
    make: impl Fn(FileVersionId) -> Result<Vec<Event>>,
) -> Result {
    let version = version(writer, name, available)?;
    let events = make(version.id)?;
    let raw: Vec<String> = (1..=events.len()).map(|line| format!("row;{line}")).collect();
    let rows: Vec<Row<'_>> = events
        .iter()
        .zip(&raw)
        .map(|(event, raw)| Row { event, raw })
        .collect();
    let file = File {
        version: &version,
        header: &[],
        content: Content::Parsed {
            rows: &rows,
            rejections: &BTreeMap::new(),
        },
    };
    match ledger::commit(writer, &file)? {
        Commit::Applied { batch: Some(_), .. } => Ok(()),
        other @ (Commit::Applied { .. } | Commit::AlreadyCommitted(_)) => {
            Err(format!("unexpected commit of {name}: {other:?}").into())
        }
    }
}

fn series_where(client: &mut Client, condition: &str) -> Result<i64> {
    Ok(client
        .query_one(
            &format!("SELECT series_id FROM ref.event_series WHERE {condition}"),
            &[],
        )?
        .try_get(0)?)
}

fn create(server: &Config, database: &str) -> Result {
    let mut admin = server.connect(NoTls)?;
    admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
    let mut config = server.clone();
    config.dbname(database);
    let mut writer = config.connect(NoTls)?;
    market_store::migrate(&mut writer)?;
    writer.batch_execute("SET ROLE markets_ingest")?;

    let observed = |seconds| AvailableAt::observed(at(seconds));
    commit(&mut writer, "trades-1", observed(100), |id| {
        Ok(vec![
            trade(id, 1, (Some("T1"), Lifecycle::New), (10, 11), ("10", "100"))?,
            trade(id, 2, (None, Lifecycle::New), (20, 21), ("11", "50"))?,
        ])
    })?;
    commit(&mut writer, "trades-2", observed(200), |id| {
        Ok(vec![
            trade(id, 1, (Some("T1"), Lifecycle::Cancel), (10, 150), ("10", "100"))?,
            trade(id, 2, (Some("T1"), Lifecycle::Amend), (10, 151), ("10.5", "100"))?,
        ])
    })?;
    let estimated = AvailableAt {
        at: at(120),
        method: Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1),
    };
    commit(&mut writer, "trades-3", estimated, |id| {
        Ok(vec![trade(
            id,
            1,
            (None, Lifecycle::New),
            (70, 71),
            ("12", "10"),
        )?])
    })?;
    commit(&mut writer, "quotes-1", observed(90), |id| {
        Ok(vec![
            quote(id, 1, 5, "9.9", "10.1")?,
            quote(id, 2, 50, "9.95", "10.05")?,
            quote(id, 3, 65, "10", "10.2")?,
        ])
    })?;
    market_store::projector::project_pending(&mut writer)?;

    let trades = series_where(&mut writer, "instrument = 'QZ4417020139'")?;
    let quotes = series_where(&mut writer, "book_id = '42'")?;
    println!("{{\"trades\": {trades}, \"quotes\": {quotes}}}");
    Ok(())
}

fn drop(server: &Config, database: &str) -> Result {
    let mut admin = server.connect(NoTls)?;
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))?;
    admin.batch_execute(&format!("DROP ROLE IF EXISTS {ROLES}"))?;
    Ok(())
}

fn main() -> Result {
    let args: Vec<String> = std::env::args().collect();
    let [_, action, url, database] = args.as_slice() else {
        return Err("usage: seed create|drop <server url> <database>".into());
    };
    if !database.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
        return Err("the database name is lowercase letters and underscores".into());
    }
    let server: Config = url.parse()?;
    match action.as_str() {
        "create" => create(&server, database),
        "drop" => drop(&server, database),
        _ => Err(format!("unknown action {action}: create or drop").into()),
    }
}
