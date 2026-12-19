//! Fixtures shared by the suites: made-up reports and quotes of one feed, and a scratch database.
#![allow(dead_code, reason = "not every test binary uses every fixture")]

use std::{env, error::Error};

use market_core::{
    BookLevel, Currency, DistributedAt, EventTime, FeedId, FileVersionId, FlagCode, IdScheme, KeyFields,
    Lifecycle, LineNumber, Mic, Notation, Price, PriceUnit, PublishedAt, Quantity, QuoteEvent, QuoteFields,
    SeriesKeyRule, Sha256, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId,
    UtcNanos,
};
use postgres::{Client, Config, NoTls};

pub(crate) mod lake;
pub(crate) mod memory;

pub(crate) type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

/// 2026-01-05T10:00Z, a minute (and hour) boundary.
pub(crate) const T0: i64 = 1_767_607_200_000_000_000;
pub(crate) const SECOND: i64 = 1_000_000_000;
pub(crate) const MINUTE: i64 = 60 * SECOND;

pub(crate) fn at(seconds: i64) -> UtcNanos {
    UtcNanos::from_nanos(T0 + seconds * SECOND)
}

pub(crate) fn feed() -> FeedId {
    FeedId::parse("example").unwrap()
}

/// One report of the instrument-keyed series, executed and published at second offsets from T0.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Report {
    pub(crate) line: u32,
    pub(crate) transaction: Option<&'static str>,
    pub(crate) lifecycle: Lifecycle,
    pub(crate) executed: i64,
    pub(crate) published: i64,
    pub(crate) price: &'static str,
    pub(crate) quantity: &'static str,
}

pub(crate) fn report(
    line: u32,
    transaction: Option<&'static str>,
    lifecycle: Lifecycle,
    (executed, published): (i64, i64),
    price: &'static str,
    quantity: &'static str,
) -> Report {
    Report {
        line,
        transaction,
        lifecycle,
        executed,
        published,
        price,
        quantity,
    }
}

/// What a parser's digest covers here: everything but the publication time and the lifecycle
/// mark, so a cancellation repeating its original has the original's digest.
fn line_digest(report: &Report) -> Sha256 {
    let mut digest = [0_u8; 32];
    let text = format!(
        "{:?}|{}|{}|{}",
        report.transaction, report.executed, report.price, report.quantity
    );
    for (index, byte) in text.bytes().enumerate() {
        digest[index % 32] = digest[index % 32].wrapping_mul(31).wrapping_add(byte);
    }
    Sha256::from_bytes(digest)
}

fn source(version: FileVersionId, line: u32) -> SourceRow {
    SourceRow {
        file_version: version,
        line: LineNumber::new(line).unwrap(),
    }
}

pub(crate) fn trade(version: FileVersionId, report: &Report) -> TradeEvent {
    let key = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "QZ4417020139",
        mic: "ZXAA",
        currency: "EUR",
        notation: None,
    };
    let flags = match report.lifecycle {
        Lifecycle::Cancel => vec![FlagCode::parse("CANC").unwrap()],
        Lifecycle::Amend => vec![FlagCode::parse("AMND").unwrap()],
        Lifecycle::New | Lifecycle::Supplement => Vec::new(),
    };
    TradeEvent::new(TradeFields {
        source: source(version, report.line),
        series: SeriesKeyRule::InstrumentMicCurrency.key(&feed(), &key).unwrap(),
        instrument: None,
        lifecycle: report.lifecycle,
        executed: Some(EventTime::new(at(report.executed))),
        published: Some(PublishedAt::new(at(report.published))),
        distributed: None,
        sequence: None,
        price: TradePrice::Reported(Price {
            value: report.price.parse().unwrap(),
            notation: Some(Notation::Monetary),
            unit: PriceUnit::Currency(Currency::parse("EUR").unwrap()),
        }),
        quantity: Some(Quantity::new(report.quantity.parse().unwrap()).unwrap()),
        notional: None,
        execution_venue: Some(Mic::parse("ZXAA").unwrap()),
        transaction_id: report.transaction.map(|id| TransactionId::parse(id).unwrap()),
        flags: TradeFlags::new(flags),
        line_digest: Some(line_digest(report)),
    })
    .unwrap()
}

/// A report's price as text.
pub(crate) fn price(row: &market_query::TradeRow) -> String {
    match &row.report.fields().price {
        TradePrice::Reported(price) => price.value.to_string(),
        TradePrice::Missing(_) => "missing".to_owned(),
    }
}

/// A quote of the book-keyed series, distributed `seconds` after T0.
pub(crate) fn quote(version: FileVersionId, line: u32, seconds: i64, bid: &str, offer: &str) -> QuoteEvent {
    let key = KeyFields {
        source_venue: "1",
        book: "42",
        scheme: IdScheme::Isin,
        instrument: "",
        mic: "",
        currency: "",
        notation: None,
    };
    let level = |price: &str| BookLevel {
        price: Price {
            value: price.parse().unwrap(),
            notation: None,
            unit: PriceUnit::BookUnit,
        },
        size: Quantity::new("10".parse().unwrap()).unwrap(),
    };
    QuoteEvent::new(QuoteFields {
        source: source(version, line),
        series: SeriesKeyRule::VenueBook.key(&feed(), &key).unwrap(),
        instrument: None,
        distributed: DistributedAt::new(at(seconds)),
        sequence: None,
        bid: Some(level(bid)),
        offer: Some(level(offer)),
    })
    .unwrap()
}

/// The roles the migration creates; a scratch database drops them with itself.
const ROLES: [&str; 4] = [
    "markets_ingest",
    "markets_read",
    "markets_publish",
    "markets_evict",
];

fn config() -> Result<Option<Config>> {
    let url = match env::var("MARKETS_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url,
        Ok(_) => return Err("MARKETS_TEST_DATABASE_URL is empty".into()),
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping TimescaleDB tests: MARKETS_TEST_DATABASE_URL is unset");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(url.parse()?))
}

/// A migrated database of its own, dropped with the roles the migration created when the value
/// is.
pub(crate) struct Scratch {
    server: Client,
    config: Config,
    database: &'static str,
}

impl Scratch {
    /// Creates and migrates `database`; `None` without a test database URL. Refuses a cluster
    /// where the markets_* roles exist, and a database of that name that exists already.
    pub(crate) fn create(database: &'static str) -> Result<Option<Self>> {
        let Some(server_config) = config()? else {
            return Ok(None);
        };
        let mut server = server_config.connect(NoTls)?;
        let taken: i64 = server
            .query_one(
                "SELECT count(*) FROM pg_roles WHERE rolname = ANY($1)",
                &[&ROLES.as_slice()],
            )?
            .get(0);
        if taken > 0 {
            return Err(
                "a scratch database creates the markets_* roles; run it on a cluster without them".into(),
            );
        }
        server.batch_execute(&format!("CREATE DATABASE {database}"))?;
        let mut config = server_config;
        config.dbname(database);
        let scratch = Self {
            server,
            config,
            database,
        };
        market_store::migrate(&mut scratch.admin()?)?;
        Ok(Some(scratch))
    }

    /// A superuser session in the scratch database.
    pub(crate) fn admin(&self) -> Result<Client> {
        Ok(self.config.connect(NoTls)?)
    }

    /// A session with `role` only.
    pub(crate) fn session(&self, role: &str) -> Result<Client> {
        let mut client = self.admin()?;
        client.batch_execute(&format!("SET ROLE {role}"))?;
        Ok(client)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let database = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.database);
        let roles = format!("DROP ROLE IF EXISTS {}", ROLES.join(", "));
        for cleanup in [database, roles] {
            if let Err(error) = self.server.batch_execute(&cleanup) {
                eprintln!("could not clean up the scratch database: {cleanup}: {error}");
            }
        }
    }
}
