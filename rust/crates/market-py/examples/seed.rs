//! Made-up data for the Python tests (`tests/`): a scratch database, migrated, with a feed of
//! four trade files and two quote files committed by the ledger and projected.
//!
//! ```text
//! seed create <database> <token>   prints the series ids: {"trades": .., "quotes": .., "mixed": .., "wide": ..}
//! seed drop <database> <token>     drops the database and the roles that create tagged with <token>
//! ```
//!
//! The server comes from `MARKETS_TEST_DATABASE_URL`, never from the command line, where a
//! password would show in process listings and in a failed command's message. `create` refuses
//! a server where the database or the `markets_*` roles exist, tags what it made with `token`
//! (a comment on the database and on each role), and when it fails after creating them it drops
//! them again. `drop` drops only what carries the token: pointed at another server, or at a
//! database another run made, it drops nothing and fails.
//!
//! Times are seconds after 2026-01-05T10:00Z:
//!
//! - `trades-1`, available at 100 (observed): T1 executed at 10, published at 11, 100 at 10;
//!   a trade without a transaction id executed at 20, published at 21, 50 at 11.
//! - `trades-2`, available at 200 (observed): T1 cancelled (published at 150) and amended to
//!   10.5 (published at 151).
//! - `trades-3`, available at 120 (estimated): a trade executed at 70, published at 71, 10 at 12.
//! - `quotes-1`, available 1 ns after 90 (observed): quotes of book 42 at 5 (9.9 / 10.1), 50
//!   (9.95 / 10.05) and 65 (10 / 10.2), each side 10, in the book's unit.
//! - `quotes-2`, available at 90 (observed): a quote of book 43 at 30, bid 9.9 EUR and offer
//!   10.1 USD, the bid monetary (`MONE`) and the offer a percentage (`PERC`) (series `mixed`).
//! - `trades-4`, available at 100 (observed): the instrument in USD (series `wide`), a trade
//!   executed at 10 for 10 and one executed at 200 for 21 integer digits, wider than the
//!   bindings' decimal columns hold.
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
const ROLES: [&str; 4] = [
    "markets_ingest",
    "markets_read",
    "markets_publish",
    "markets_evict",
];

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
    currency: &str,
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
        currency,
        notation: None,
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
            unit: PriceUnit::Currency(Currency::parse(currency)?),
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
/// A quote of the book-keyed series `book`, its sides in `units` (the book's own unit and no
/// notation when `None`; else each side's currency, the bid monetary and the offer a
/// percentage, so the two sides differ in both).
fn quote(
    (book, units): (&str, Option<(&str, &str)>),
    version: FileVersionId,
    line: u32,
    seconds: i64,
    (bid, offer): (&str, &str),
) -> Result<Event> {
    let key = KeyFields {
        source_venue: "1",
        book,
        scheme: IdScheme::Isin,
        instrument: "",
        mic: "",
        currency: "",
        notation: None,
    };
    let level = |price: &str, unit: Option<&str>, notation: Notation| -> Result<BookLevel> {
        Ok(BookLevel {
            price: Price {
                value: price.parse()?,
                notation: unit.map(|_| notation),
                unit: match unit {
                    Some(currency) => PriceUnit::Currency(Currency::parse(currency)?),
                    None => PriceUnit::BookUnit,
                },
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
        bid: Some(level(bid, units.map(|(bid, _)| bid), Notation::Monetary)?),
        offer: Some(level(offer, units.map(|(_, offer)| offer), Notation::Percentage)?),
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
        landed_on: None,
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

/// The data, in the migrated database `writer` is in.
fn fill(writer: &mut Client) -> Result<String> {
    market_store::migrate(writer)?;
    writer.batch_execute("SET ROLE markets_ingest")?;

    let observed = |seconds| AvailableAt::observed(at(seconds));
    commit(writer, "trades-1", observed(100), |id| {
        Ok(vec![
            trade(
                "EUR",
                id,
                1,
                (Some("T1"), Lifecycle::New),
                (10, 11),
                ("10", "100"),
            )?,
            trade("EUR", id, 2, (None, Lifecycle::New), (20, 21), ("11", "50"))?,
        ])
    })?;
    commit(writer, "trades-2", observed(200), |id| {
        Ok(vec![
            trade(
                "EUR",
                id,
                1,
                (Some("T1"), Lifecycle::Cancel),
                (10, 150),
                ("10", "100"),
            )?,
            trade(
                "EUR",
                id,
                2,
                (Some("T1"), Lifecycle::Amend),
                (10, 151),
                ("10.5", "100"),
            )?,
        ])
    })?;
    let estimated = AvailableAt {
        at: at(120),
        method: Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1),
    };
    commit(writer, "trades-3", estimated, |id| {
        Ok(vec![trade(
            "EUR",
            id,
            1,
            (None, Lifecycle::New),
            (70, 71),
            ("12", "10"),
        )?])
    })?;
    // One nanosecond after a whole second: a cutoff must keep its nanoseconds to admit it.
    let just_after = AvailableAt::observed(UtcNanos::from_nanos(at(90).nanos() + 1));
    commit(writer, "quotes-1", just_after, |id| {
        let book = ("42", None);
        Ok(vec![
            quote(book, id, 1, 5, ("9.9", "10.1"))?,
            quote(book, id, 2, 50, ("9.95", "10.05"))?,
            quote(book, id, 3, 65, ("10", "10.2"))?,
        ])
    })?;
    commit(writer, "quotes-2", observed(90), |id| {
        Ok(vec![quote(
            ("43", Some(("EUR", "USD"))),
            id,
            1,
            30,
            ("9.9", "10.1"),
        )?])
    })?;
    commit(writer, "trades-4", observed(100), |id| {
        Ok(vec![
            trade("USD", id, 1, (None, Lifecycle::New), (10, 11), ("10", "1"))?,
            trade(
                "USD",
                id,
                2,
                (None, Lifecycle::New),
                (200, 201),
                ("123456789012345678901", "1"),
            )?,
        ])
    })?;
    market_store::projector::project_pending(writer)?;

    let trades = series_where(writer, "instrument = 'QZ4417020139' AND currency = 'EUR'")?;
    let wide = series_where(writer, "instrument = 'QZ4417020139' AND currency = 'USD'")?;
    let quotes = series_where(writer, "book_id = '42'")?;
    let mixed = series_where(writer, "book_id = '43'")?;
    Ok(format!(
        "{{\"trades\": {trades}, \"quotes\": {quotes}, \"mixed\": {mixed}, \"wide\": {wide}}}"
    ))
}

/// The comment that marks what one `create` made.
fn tag(token: &str) -> String {
    format!("market-py seed {token}")
}

/// Drops `database` and the roles, without checking whose they are: for `create`'s own failure,
/// when it made them in this run.
fn drop_created(admin: &mut Client, database: &str) -> Result {
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {database} WITH (FORCE)"))?;
    admin.batch_execute(&format!("DROP ROLE IF EXISTS {}", ROLES.join(", ")))?;
    Ok(())
}

/// Creates `database` and fills it, tagged with `token`; refuses when it or the roles exist,
/// and on a failure after creating them, drops what it created.
fn create(server: &Config, database: &str, token: &str) -> Result {
    let mut admin = server.connect(NoTls)?;
    let roles: i64 = admin
        .query_one(
            "SELECT count(*) FROM pg_roles WHERE rolname = ANY($1)",
            &[&ROLES.as_slice()],
        )?
        .try_get(0)?;
    if roles > 0 {
        return Err("the markets_* roles exist on this server; seed needs a server without them".into());
    }
    // Refused, and nothing else done, when the database exists.
    admin.batch_execute(&format!("CREATE DATABASE {database}"))?;
    let tagged = |admin: &mut Client| -> Result {
        // The token is checked to be hexadecimal: it can be quoted as it is.
        admin.batch_execute(&format!("COMMENT ON DATABASE {database} IS '{}'", tag(token)))?;
        for role in ROLES {
            admin.batch_execute(&format!("COMMENT ON ROLE {role} IS '{}'", tag(token)))?;
        }
        Ok(())
    };
    let mut config = server.clone();
    config.dbname(database);
    let filled = config
        .connect(NoTls)
        .map_err(Box::<dyn Error>::from)
        .and_then(|mut writer| fill(&mut writer))
        .and_then(|series| tagged(&mut admin).map(|()| series));
    match filled {
        Ok(series) => {
            println!("{series}");
            Ok(())
        }
        Err(error) => {
            if let Err(cleanup) = drop_created(&mut admin, database) {
                eprintln!("could not drop what seed created: {cleanup}");
            }
            Err(error)
        }
    }
}

/// Drops `database` and the roles when each carries `token`'s tag; drops nothing when the
/// database exists without it.
fn drop(server: &Config, database: &str, token: &str) -> Result {
    let mut admin = server.connect(NoTls)?;
    let tag = tag(token);
    let database_tag: Option<Option<String>> = admin
        .query_opt(
            "SELECT shobj_description(oid, 'pg_database') FROM pg_database WHERE datname = $1",
            &[&database],
        )?
        .map(|row| row.try_get(0))
        .transpose()?;
    match database_tag {
        Some(found) if found.as_deref() != Some(tag.as_str()) => {
            return Err(format!("{database} was not made by this run; nothing dropped").into());
        }
        Some(_) => admin.batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))?,
        None => {}
    }
    let mut foreign = Vec::new();
    for role in ROLES {
        let role_tag: Option<Option<String>> = admin
            .query_opt(
                "SELECT shobj_description(oid, 'pg_authid') FROM pg_roles WHERE rolname = $1",
                &[&role],
            )?
            .map(|row| row.try_get(0))
            .transpose()?;
        match role_tag {
            Some(found) if found.as_deref() == Some(tag.as_str()) => {
                admin.batch_execute(&format!("DROP ROLE {role}"))?;
            }
            Some(_) => foreign.push(role),
            None => {}
        }
    }
    if foreign.is_empty() {
        Ok(())
    } else {
        Err(format!("roles not made by this run, left: {}", foreign.join(", ")).into())
    }
}

fn main() -> Result {
    let args: Vec<String> = std::env::args().collect();
    let [_, action, database, token] = args.as_slice() else {
        return Err("usage: seed create|drop <database> <token>, with MARKETS_TEST_DATABASE_URL set".into());
    };
    if !database.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
        return Err("the database name is lowercase letters and underscores".into());
    }
    if token.len() < 16 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("the token is at least 16 hexadecimal digits".into());
    }
    // The parser's message is not shown: it can quote the URL, which may hold a password.
    let server: Config = std::env::var("MARKETS_TEST_DATABASE_URL")
        .map_err(|_| "MARKETS_TEST_DATABASE_URL is not set")?
        .parse()
        .map_err(|_| "MARKETS_TEST_DATABASE_URL is not a PostgreSQL URL")?;
    match action.as_str() {
        "create" => create(&server, database, token),
        "drop" => drop(&server, database, token),
        _ => Err(format!("unknown action {action}: create or drop").into()),
    }
}
