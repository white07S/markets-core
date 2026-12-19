//! The projector on TimescaleDB, under the writer's grants: batches apply in order and advance Q
//! up to I and never past it; a batch that fails leaves Q and the tables as they were and a later
//! call resumes from it; orphan corrections are resolved when their original arrives, late rows
//! included; and replaying every batch from empty gives identical tables.
//!
//! The suite works in a database of its own (`markets_projector_test`) and drops it, and the four
//! roles the migration creates, at the end.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests compute times and digests on small inputs"
)]

mod common;

use std::collections::BTreeMap;
use std::error::Error;

use common::Scratch;
use market_core::{
    AvailableAt, BatchId, BookLevel, Currency, DistributedAt, Event, EventTime, FeedId, FileName,
    FileVersion, FileVersionId, FileVersionKey, FlagCode, IdScheme, KeyFields, Lifecycle, LineNumber, Mic,
    Notation, Price, PriceUnit, PublishedAt, Quantity, QuoteEvent, QuoteFields, ReceivedAt, SeriesKeyRule,
    Sha256, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use market_store::ledger::{self, Commit, Content, File, Opened, Row};
use market_store::projector::{self, ProjectError, Step};
use postgres::Client;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const DATABASE: &str = "markets_projector_test";
/// 2026-01-05T10:00Z.
const T0: i64 = 1_767_607_200_000_000_000;
const SECOND: i64 = 1_000_000_000;

fn feed() -> FeedId {
    FeedId::parse("example").unwrap()
}

/// Reserves an id for a file named `name` and builds its version.
fn version(client: &mut Client, name: &str) -> Result<FileVersion> {
    let mut digest = [0_u8; 32];
    for (index, byte) in name.bytes().enumerate() {
        digest[index % 32] ^= byte;
    }
    let key = FileVersionKey {
        feed: feed(),
        name: FileName::parse(name)?,
        sha256: Sha256::from_bytes(digest),
    };
    let Opened::Pending(id) = ledger::open(client, &key)? else {
        return Err(format!("{name} is committed").into());
    };
    Ok(FileVersion {
        id,
        key,
        received: ReceivedAt::new(UtcNanos::from_nanos(T0 + 3_600 * SECOND)),
        available: AvailableAt::observed(UtcNanos::from_nanos(T0 + 1_800 * SECOND)),
    })
}

fn source(id: FileVersionId, line: u32) -> SourceRow {
    SourceRow {
        file_version: id,
        line: LineNumber::new(line).unwrap(),
    }
}

/// One report of the instrument-keyed series, executed and published at second offsets from T0.
struct Report {
    line: u32,
    transaction: Option<&'static str>,
    lifecycle: Lifecycle,
    executed: i64,
    published: i64,
    price: &'static str,
    quantity: &'static str,
}

/// What a parser's digest covers here: everything but the times of publication and the
/// lifecycle mark, so a cancellation repeating its original has the original's digest.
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

fn trade(id: FileVersionId, report: &Report) -> Event {
    let key = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "QZ4417020139",
        mic: "ZXAA",
        currency: "EUR",
    };
    let flags = match report.lifecycle {
        Lifecycle::Cancel => vec![FlagCode::parse("CANC").unwrap()],
        Lifecycle::Amend => vec![FlagCode::parse("AMND").unwrap()],
        Lifecycle::New | Lifecycle::Supplement => Vec::new(),
    };
    Event::Trade(
        TradeEvent::new(TradeFields {
            source: source(id, report.line),
            series: SeriesKeyRule::InstrumentMicCurrency.key(&feed(), &key).unwrap(),
            instrument: None,
            lifecycle: report.lifecycle,
            executed: Some(EventTime::new(UtcNanos::from_nanos(
                T0 + report.executed * SECOND,
            ))),
            published: Some(PublishedAt::new(UtcNanos::from_nanos(
                T0 + report.published * SECOND,
            ))),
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
        .unwrap(),
    )
}

fn quote(id: FileVersionId, line: u32, at: i64, bid: &str, offer: Option<&str>) -> Event {
    let key = KeyFields {
        source_venue: "1",
        book: "42",
        scheme: IdScheme::Isin,
        instrument: "",
        mic: "",
        currency: "",
    };
    let level = |price: &str| BookLevel {
        price: Price {
            value: price.parse().unwrap(),
            notation: None,
            unit: PriceUnit::BookUnit,
        },
        size: Quantity::new("10".parse().unwrap()).unwrap(),
    };
    Event::Quote(
        QuoteEvent::new(QuoteFields {
            source: source(id, line),
            series: SeriesKeyRule::VenueBook.key(&feed(), &key).unwrap(),
            instrument: None,
            distributed: DistributedAt::new(UtcNanos::from_nanos(T0 + at * SECOND)),
            sequence: None,
            bid: Some(level(bid)),
            offer: offer.map(level),
        })
        .unwrap(),
    )
}

fn commit(client: &mut Client, version: &FileVersion, events: &[Event]) -> Result<BatchId> {
    let raw: Vec<String> = (1..=events.len()).map(|line| format!("row;{line}")).collect();
    let rows: Vec<Row<'_>> = events
        .iter()
        .zip(&raw)
        .map(|(event, raw)| Row { event, raw })
        .collect();
    let committed = ledger::commit(
        client,
        &File {
            version,
            header: &[],
            content: Content::Parsed {
                rows: &rows,
                rejections: &BTreeMap::new(),
            },
        },
    )?;
    match committed {
        Commit::Applied {
            batch: Some(batch), ..
        } => Ok(batch),
        other @ (Commit::Applied { .. } | Commit::AlreadyCommitted(_)) => {
            Err(format!("unexpected commit {other:?}").into())
        }
    }
}

fn report(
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

/// Four batches: trades with an orphan cancel and replace of T9; quotes; a cancel and replace of
/// T1; and, late, the original of T9 published before everything else.
fn ingest(writer: &mut Client) -> Result<Vec<FileVersion>> {
    let mut versions = Vec::new();
    let first = version(writer, "trades-1")?;
    let events = [
        report(1, Some("T1"), Lifecycle::New, (5, 6), "10", "100"),
        report(2, None, Lifecycle::New, (10, 11), "11", "50"),
        report(3, Some("T9"), Lifecycle::Cancel, (-30, 20), "20", "5"),
        report(4, Some("T9"), Lifecycle::Amend, (-30, 21), "21", "5"),
    ]
    .iter()
    .map(|r| trade(first.id, r))
    .collect::<Vec<_>>();
    commit(writer, &first, &events)?;
    versions.push(first);

    let second = version(writer, "quotes-1")?;
    let events = [
        quote(second.id, 1, 10, "9.9", Some("10.1")),
        quote(second.id, 2, 40, "9.95", None),
        quote(second.id, 3, 70, "10.0", Some("10.2")),
    ];
    commit(writer, &second, &events)?;
    versions.push(second);

    let third = version(writer, "trades-2")?;
    let events = [
        report(1, Some("T1"), Lifecycle::Cancel, (5, 120), "10", "100"),
        report(2, Some("T1"), Lifecycle::Amend, (5, 121), "10.5", "100"),
    ]
    .iter()
    .map(|r| trade(third.id, r))
    .collect::<Vec<_>>();
    commit(writer, &third, &events)?;
    versions.push(third);
    Ok(versions)
}

/// The original of T9, published before T0: older than the trade stream's seal, so it is kept in
/// `market.late_events`.
fn ingest_late_original(admin: &mut Client, writer: &mut Client) -> Result<FileVersion> {
    admin.execute(
        "INSERT INTO ingestion.seals VALUES ('example', 'trade', $1)",
        &[&T0],
    )?;
    let late = version(writer, "trades-late")?;
    let events = [trade(
        late.id,
        &report(1, Some("T9"), Lifecycle::New, (-30, -29), "20", "5"),
    )];
    commit(writer, &late, &events)?;
    Ok(late)
}

fn statuses(client: &mut Client, version: &FileVersion) -> Result<Vec<String>> {
    Ok(client
        .query(
            "SELECT status::text FROM market.trade_lifecycle WHERE file_version_id = $1 ORDER BY line",
            &[&version.id.get()],
        )?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

fn heads(client: &mut Client) -> Result<(Option<i64>, Option<i64>)> {
    let row = client.query_one("SELECT projected, ingested FROM ingestion.heads", &[])?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

fn check(client: &mut Client, sql: &str) -> Result {
    assert!(client.query_one(sql, &[])?.try_get::<_, bool>(0)?, "{sql}");
    Ok(())
}

const TABLES: [&str; 10] = [
    "market.trade_lifecycle",
    "serving_v2.latest_quote",
    "serving_v2.latest_trade",
    "serving_v2.quote_minute",
    "serving_v2.trade_minute",
    "serving_v2.series_minute",
    "serving_v2.feed_minute",
    "serving_v2.feed_day",
    "serving_v2.venue_day",
    "serving_v2.currency_day",
];

/// Every projected table as sorted text.
fn snapshot(client: &mut Client) -> Result<Vec<String>> {
    TABLES
        .iter()
        .map(|table| {
            Ok(client
                .query_one(
                    &format!(
                        "SELECT coalesce(string_agg(t::text, E'\\n' ORDER BY t::text), '') FROM {table} t"
                    ),
                    &[],
                )?
                .try_get(0)?)
        })
        .collect()
}

#[test]
fn projector() -> Result {
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let mut writer = scratch.writer()?;
    assert_eq!(projector::project_next(&mut writer)?, Step::UpToDate(None));
    let versions = ingest(&mut writer)?;

    // One batch: the orphan cancel and replace of T9 are kept and count nowhere.
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(BatchId::new(1)?)
    );
    assert_eq!(heads(&mut admin)?, (Some(1), Some(3)));
    assert_eq!(
        statuses(&mut admin, &versions[0])?,
        ["effective", "effective", "orphan", "orphan"]
    );
    check(
        &mut admin,
        "SELECT count(*) = 1 AND sum(reports) = 2 AND sum(price_quantity) = 1550
           FROM serving_v2.trade_minute",
    )?;

    // A failure inside a batch leaves Q and the tables as they were.
    admin.batch_execute(
        "CREATE FUNCTION public.refuse() RETURNS trigger LANGUAGE plpgsql
             AS $$ BEGIN RAISE EXCEPTION 'injected'; END $$;
         CREATE TRIGGER refuse BEFORE INSERT ON serving_v2.quote_minute
             FOR EACH ROW EXECUTE FUNCTION public.refuse();",
    )?;
    let before = snapshot(&mut admin)?;
    assert!(matches!(
        projector::project_next(&mut writer),
        Err(ProjectError::Database(_))
    ));
    assert_eq!(heads(&mut admin)?, (Some(1), Some(3)));
    assert_eq!(snapshot(&mut admin)?, before);
    admin.batch_execute("DROP TRIGGER refuse ON serving_v2.quote_minute; DROP FUNCTION public.refuse()")?;

    // A new session resumes from Q and stops at I.
    drop(writer);
    let mut writer = scratch.writer()?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(3)?));
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::UpToDate(Some(BatchId::new(3)?))
    );
    assert_eq!(statuses(&mut admin, &versions[2])?, ["cancellation", "effective"]);
    assert_eq!(
        statuses(&mut admin, &versions[0])?,
        ["cancelled", "effective", "orphan", "orphan"]
    );

    // The original of T9 arrives late: the orphans resolve, and 09:59 gets the amendment.
    let late = ingest_late_original(&mut admin, &mut writer)?;
    check(&mut admin, "SELECT count(*) = 1 FROM market.late_events")?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(4)?));
    assert_eq!(statuses(&mut admin, &late)?, ["cancelled"]);
    assert_eq!(
        statuses(&mut admin, &versions[0])?,
        ["cancelled", "effective", "cancellation", "effective"]
    );
    expected_tables(&mut admin)?;

    // Replaying every batch from empty gives the same tables.
    let projected = snapshot(&mut admin)?;
    admin.batch_execute(&format!(
        "TRUNCATE {}; UPDATE ingestion.heads SET projected = NULL",
        TABLES.join(", ")
    ))?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(4)?));
    assert_eq!(snapshot(&mut admin)?, projected);
    Ok(())
}

/// What the four batches give, worked out by hand.
fn expected_tables(admin: &mut Client) -> Result {
    // 10:00: T1 as amended (10.5 × 100) and the plain report (11 × 50); 09:59: T9 as amended.
    check(
        admin,
        "SELECT array_agg(reports ORDER BY minute) = '{1,2}'
            AND array_agg(price_quantity ORDER BY minute) = '{105,1600.0}'
            AND array_agg(open ORDER BY minute) = '{21,10.5}'
            AND array_agg(close ORDER BY minute) = '{21,11}'
            AND bool_and(cash_turnover = price_quantity AND unit = 'EUR' AND execution_mic = 'ZXAA')
           FROM serving_v2.trade_minute",
    )?;
    // The latest effective report by publication: T1's amendment.
    check(
        admin,
        "SELECT count(*) = 1 AND bool_and(lifecycle = 'amend' AND price = 10.5 AND status = 'effective')
           FROM serving_v2.latest_trade",
    )?;
    check(
        admin,
        "SELECT count(*) = 1 AND bool_and(reports = 3 AND series_count = 1 AND price_quantity = 1705.0
                AND mic = 'ZXAA' AND unit = 'EUR' AND notation = 'MONE' AND NOT pending)
           FROM serving_v2.venue_day",
    )?;
    check(
        admin,
        "SELECT count(*) = 1 AND bool_and(reports = 3 AND currency = 'EUR' AND quantity = 155)
           FROM serving_v2.currency_day",
    )?;
    // As published: every report and quote, by publication minute (T9's original in 09:59).
    check(
        admin,
        "SELECT count(*) = 1 AND bool_and(reports = 7 AND quotes = 3 AND series_count = 2)
           FROM serving_v2.feed_day",
    )?;
    check(
        admin,
        "SELECT array_agg(reports ORDER BY minute) = '{1,4,0,2}'
            AND array_agg(quotes ORDER BY minute) = '{0,2,1,0}'
            AND array_agg(series_count ORDER BY minute) = '{1,2,1,1}'
           FROM serving_v2.feed_minute",
    )?;
    // Quotes: 10:00 holds a two-sided quote for 30 s (spread 0.2) and a bid only; 10:01 a
    // two-sided quote for the 50 s left.
    check(
        admin,
        "SELECT array_agg(updates ORDER BY minute) = '{2,1}'
            AND array_agg(valid_ns ORDER BY minute) = '{30000000000,50000000000}'
            AND array_agg(spread_time_sum ORDER BY minute) = '{6000000000.0,10000000000.0}'
            AND array_agg(open ORDER BY minute) = '{10.00,10.10}'
           FROM serving_v2.quote_minute",
    )?;
    check(
        admin,
        "SELECT count(*) = 1 AND bool_and(status = 'two_sided' AND bid = 10.0 AND offer = 10.2
                AND distributed_ns = 1767607270000000000)
           FROM serving_v2.latest_quote",
    )?;
    Ok(())
}
