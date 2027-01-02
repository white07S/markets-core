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
use std::sync::{Mutex, MutexGuard, PoisonError};

use common::Scratch;
use market_core::{
    AvailableAt, BatchId, BookLevel, Currency, Decimal, DistributedAt, Event, EventTime, FeedId, FileName,
    FileVersion, FileVersionId, FileVersionKey, FlagCode, IdScheme, KeyFields, Lifecycle, LineNumber, Mic,
    Notation, Price, PriceUnit, PublishedAt, Quantity, QuoteEvent, QuoteFields, ReceivedAt, SeriesKeyRule,
    Sha256, SourceRow, TradeEvent, TradeFields, TradeFlags, TradePrice, TransactionId, UtcNanos,
};
use market_core::{MissingPrice, MissingPriceReason};
use market_engine::knowledge::Revision;
use market_ingest::{Feed, Kind, parse};
use market_store::digests::{self, Backfilled};
use market_store::ledger::{self, Commit, Content, File, Opened, Row};
use market_store::projector::{self, ProjectError, Step};
use market_store::recent::Snapshot;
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
    version_of(client, name, 0)
}

/// As [`version`], for the version `salt` of a logical file: other bytes, another digest.
fn version_of(client: &mut Client, name: &str, salt: u8) -> Result<FileVersion> {
    version_in(client, &feed(), name, salt)
}

/// As [`version_of`], in `feed`.
fn version_in(client: &mut Client, feed: &FeedId, name: &str, salt: u8) -> Result<FileVersion> {
    let mut digest = [salt; 32];
    for (index, byte) in name.bytes().enumerate() {
        digest[index % 32] ^= byte;
    }
    let key = FileVersionKey {
        feed: feed.clone(),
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
        notation: None,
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
            landed_on: None,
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

fn revision(batch: i64, reviews: u64) -> Revision {
    Revision {
        batch: BatchId::new(batch).unwrap(),
        reviews,
    }
}

fn check(client: &mut Client, sql: &str) -> Result {
    assert!(client.query_one(sql, &[])?.try_get::<_, bool>(0)?, "{sql}");
    Ok(())
}

const TABLES: [&str; 12] = [
    "market.trade_lifecycle",
    "market.uncounted_versions",
    "market.quote_rejections",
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

/// The day rows the projector keeps by deltas equal the sums of their minute rows: a feed's
/// day, and its venue and currency breakdowns, with their counts of bars behind each sum.
fn days_match_their_minutes(client: &mut Client) -> Result {
    let same = |stored: &str, summed: &str| {
        format!(
            "SELECT NOT EXISTS (({stored}) EXCEPT ({summed})) AND NOT EXISTS (({summed}) EXCEPT ({stored}))"
        )
    };
    check(
        client,
        &same(
            "SELECT feed_id::text, day, quotes, reports, series_count, last_available_ns FROM serving_v2.feed_day",
            "SELECT feed_id::text, (minute AT TIME ZONE 'UTC')::date, sum(quotes)::bigint, sum(reports)::bigint,
                    count(DISTINCT series_id), max(last_available_ns)
               FROM serving_v2.series_minute GROUP BY 1, 2",
        ),
    )?;
    let sums = |m: &str| {
        format!(
            "sum({m}.reports)::bigint, count(DISTINCT {m}.series_id), max({m}.last_available_ns),
             trim_scale(sum({m}.quantity)), count({m}.quantity), trim_scale(sum({m}.priced_quantity)),
             count({m}.priced_quantity), trim_scale(sum({m}.price_quantity)), count({m}.price_quantity),
             trim_scale(sum({m}.cash_turnover)), count({m}.cash_turnover)"
        )
    };
    let stored = "reports, series_count, last_available_ns, trim_scale(quantity), quantity_bars,
                  trim_scale(priced_quantity), priced_quantity_bars, trim_scale(price_quantity),
                  price_quantity_bars, trim_scale(cash_turnover), cash_turnover_bars";
    check(
        client,
        &same(
            &format!("SELECT feed_id::text, day, mic::text, unit::text, notation, {stored} FROM serving_v2.venue_day"),
            &format!(
                "SELECT e.feed_id::text, (m.minute AT TIME ZONE 'UTC')::date, m.execution_mic::text, m.unit::text,
                        m.notation, {}
                   FROM serving_v2.trade_minute m JOIN ref.event_series e ON e.series_id = m.series_id
                  WHERE m.execution_mic IS NOT NULL GROUP BY 1, 2, 3, 4, 5",
                sums("m")
            ),
        ),
    )?;
    check(
        client,
        &same(
            &format!(
                "SELECT feed_id::text, day, currency::text, notation, {stored} FROM serving_v2.currency_day"
            ),
            &format!(
                "SELECT e.feed_id::text, (m.minute AT TIME ZONE 'UTC')::date, m.unit::text, m.notation, {}
                   FROM serving_v2.trade_minute m JOIN ref.event_series e ON e.series_id = m.series_id
                  WHERE m.unit ~ '^[A-Z]{{3}}$' GROUP BY 1, 2, 3, 4",
                sums("m")
            ),
        ),
    )
}

/// One scratch database, and so one set of the cluster-wide roles, at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Truncates every projected table, projects again from empty and compares.
fn replay_matches(admin: &mut Client, writer: &mut Client, head: i64) -> Result {
    days_match_their_minutes(admin)?;
    let projected = snapshot(admin)?;
    admin.batch_execute(&format!(
        "TRUNCATE {}; UPDATE ingestion.heads SET projected = NULL, applied = 0",
        TABLES.join(", ")
    ))?;
    assert_eq!(projector::project_pending(writer)?, Some(BatchId::new(head)?));
    assert_eq!(snapshot(admin)?, projected);
    Ok(())
}

#[test]
fn projector() -> Result {
    let _serial = serial();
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
        Step::Projected(revision(1, 0))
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
        Step::UpToDate(Some(revision(3, 0)))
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
    days_match_their_minutes(&mut admin)?;

    // Replaying every batch from empty gives the same tables.
    let projected = snapshot(&mut admin)?;
    admin.batch_execute(&format!(
        "TRUNCATE {}; UPDATE ingestion.heads SET projected = NULL, applied = 0",
        TABLES.join(", ")
    ))?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(4)?));
    assert_eq!(snapshot(&mut admin)?, projected);

    unpriced_latest_trades(&mut admin, &mut writer)?;
    Ok(())
}

/// One report of `quantity` and one quote with a bid of `bid` at 10:05, in a version of
/// `trades-3`.
fn replaced_file(writer: &mut Client, salt: u8, quantity: &'static str, bid: &str) -> Result<FileVersion> {
    let version = version_of(writer, "trades-3", salt)?;
    let events = [
        trade(
            version.id,
            &report(1, None, Lifecycle::New, (300, 300), "12", quantity),
        ),
        quote(version.id, 2, 300, bid, Some("11.5")),
    ];
    commit(writer, &version, &events)?;
    Ok(version)
}

const MINUTE_10_05: &str = "market.floor_micros(1767607500000000000)";

/// What 10:05 shows: reports and quantity in trade bars, quote updates, the feed minute's counts,
/// and the latest quote's bid.
fn counted(admin: &mut Client, quantity: i64, bid: &str) -> Result {
    let minute = MINUTE_10_05;
    check(
        admin,
        &format!(
            "SELECT (SELECT sum(reports) = 1 AND sum(quantity) = {quantity}
                       FROM serving_v2.trade_minute WHERE minute = {minute})
                AND (SELECT sum(updates) = 1 FROM serving_v2.quote_minute WHERE minute = {minute})
                AND (SELECT reports = 1 AND quotes = 1 FROM serving_v2.feed_minute
                      WHERE feed_id = 'example' AND minute = {minute})
                AND (SELECT bid = {bid} FROM serving_v2.latest_quote)"
        ),
    )
}

fn review(writer: &mut Client, previous: &FileVersion, replacement: &FileVersion) -> Result {
    writer.execute(
        "INSERT INTO ingestion.replacements (feed_id, logical_name, previous_id, replacement_id, reviewed_ns)
         VALUES ('example', 'trades-3', $1, $2, 0)",
        &[&previous.id.get(), &replacement.id.get()],
    )?;
    Ok(())
}

/// One version of a logical file counts at any time: a later version is held until a review
/// names it the replacement, and the review counts at once, without waiting for another batch.
/// A replay applies it at the same batch.
#[test]
fn one_version_of_a_file_counts_through_its_review() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let first = replaced_file(&mut writer, 1, "100", "11")?;
    let second = replaced_file(&mut writer, 2, "150", "11.25")?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(2)?));
    counted(&mut admin, 100, "11")?;
    assert_eq!(statuses(&mut admin, &second)?, ["held"]);

    review(&mut writer, &first, &second)?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Reviewed(revision(2, 1))
    );
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::UpToDate(Some(revision(2, 1)))
    );
    counted(&mut admin, 150, "11.25")?;
    assert_eq!(statuses(&mut admin, &first)?, ["replaced"]);
    assert_eq!(statuses(&mut admin, &second)?, ["effective"]);
    check(
        &mut admin,
        "SELECT reports = 1 AND quotes = 1 FROM serving_v2.feed_day WHERE feed_id = 'example'",
    )?;
    replay_matches(&mut admin, &mut writer, 2)
}

/// A version of logical file `name`: a quote at 10:05 and, with `quantity`, a report of it.
fn version_with(
    writer: &mut Client,
    name: &str,
    salt: u8,
    quantity: Option<&'static str>,
) -> Result<FileVersion> {
    let version = version_of(writer, name, salt)?;
    let mut events = vec![quote(version.id, 1, 300, "11", Some("11.5"))];
    if let Some(quantity) = quantity {
        events.push(trade(
            version.id,
            &report(2, None, Lifecycle::New, (300, 300), "12", quantity),
        ));
    }
    commit(writer, &version, &events)?;
    Ok(version)
}

fn review_of(writer: &mut Client, name: &str, previous: &FileVersion, replacement: &FileVersion) -> Result {
    writer.execute(
        "INSERT INTO ingestion.replacements (feed_id, logical_name, previous_id, replacement_id, reviewed_ns)
         VALUES ('example', $1::text, $2, $3, 0)",
        &[&name, &previous.id.get(), &replacement.id.get()],
    )?;
    Ok(())
}

/// Two reviews that count from the same batch, recorded in the opposite order of their version
/// ids and projected one at a time, replay to the same tables: they are applied in the order
/// they were recorded. (With sums kept at the scale they reached, the order showed: 3.50 − 1.50
/// is 2.00, while 1.50 taken out first leaves nothing and 2 added then is 2.)
#[test]
fn reviews_replay_in_the_order_they_were_recorded() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let a1 = version_with(&mut writer, "file-a", 1, Some("1.50"))?;
    let b1 = version_with(&mut writer, "file-b", 1, None)?;
    let a2 = version_with(&mut writer, "file-a", 2, None)?;
    let b2 = version_with(&mut writer, "file-b", 2, Some("2"))?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(4)?));
    review_of(&mut writer, "file-b", &b1, &b2)?;
    projector::project_pending(&mut writer)?;
    review_of(&mut writer, "file-a", &a1, &a2)?;
    projector::project_pending(&mut writer)?;
    check(
        &mut admin,
        "SELECT count(*) = 1 AND bool_and(quantity::text = '2') FROM serving_v2.venue_day",
    )?;
    replay_matches(&mut admin, &mut writer, 4)
}

/// The day breakdowns as sorted text.
fn breakdowns(client: &mut Client) -> Result<Vec<String>> {
    ["serving_v2.venue_day", "serving_v2.currency_day"]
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

/// A store projected under schema 7, upgraded by migration 8, holds the day breakdowns that
/// projecting its batches again from empty writes: the batch that last recomputed a day on every
/// group row of that day, and sums without the scale the old projector kept.
#[test]
fn breakdowns_upgraded_by_migration_8_match_a_replay() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::empty(DATABASE)? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let history: [(i32, &str); 6] = [
        (
            2,
            concat!(
                include_str!("../migrations/002_ledger.sql"),
                include_str!("../migrations/002_events.sql"),
                include_str!("../migrations/002_serving.sql"),
                include_str!("../migrations/002_roles.sql"),
            ),
        ),
        (3, include_str!("../migrations/003_ledger_writer.sql")),
        (4, include_str!("../migrations/004_projector.sql")),
        (5, include_str!("../migrations/005_schema_version_read.sql")),
        (6, include_str!("../migrations/006_query.sql")),
        (7, include_str!("../migrations/007_releases.sql")),
    ];
    admin.batch_execute(
        "CREATE SCHEMA ingestion;
         CREATE TABLE ingestion.schema_version (
             version integer PRIMARY KEY,
             checksum bytea NOT NULL CHECK (octet_length(checksum) = 32)
         );",
    )?;
    for (version, sql) in history {
        admin.batch_execute(sql)?;
        admin.execute(
            "INSERT INTO ingestion.schema_version VALUES ($1, sha256($2))",
            &[&version, &sql.as_bytes()],
        )?;
    }
    // Batch 1: 1.50 at 10 EUR on ZXAA. Batch 2: 2 at 20 USD on ZXBB, the same day.
    stand_in_upload_records(&mut admin)?;
    let mut writer = scratch.writer()?;
    let first = version(&mut writer, "upgrade-1")?;
    commit(
        &mut writer,
        &first,
        &[trade(
            first.id,
            &report(1, None, Lifecycle::New, (5, 6), "10", "1.50"),
        )],
    )?;
    let second = version(&mut writer, "upgrade-2")?;
    let mut fields = match trade(second.id, &report(1, None, Lifecycle::New, (7, 8), "20", "2")) {
        Event::Trade(trade) => trade.into_fields(),
        Event::Quote(_) => return Err("a trade fixture built a quote".into()),
    };
    fields.series = SeriesKeyRule::InstrumentMicCurrency.key(
        &feed(),
        &KeyFields {
            source_venue: "",
            book: "",
            scheme: IdScheme::Isin,
            instrument: "US0378331005",
            mic: "ZXBB",
            currency: "USD",
            notation: None,
        },
    )?;
    fields.price = TradePrice::Reported(Price {
        value: "20".parse()?,
        notation: Some(Notation::Monetary),
        unit: PriceUnit::Currency(Currency::parse("USD")?),
    });
    fields.execution_venue = Some(Mic::parse("ZXBB")?);
    commit(&mut writer, &second, &[Event::Trade(TradeEvent::new(fields)?)])?;
    // What the projector of schema 7 left: bars of each batch, and every breakdown of the day
    // summed again by batch 2, at the scale of its bars.
    let available = T0 + 1_800 * SECOND;
    admin.execute(
        "INSERT INTO serving_v2.trade_minute (minute, series_id, unit, notation, batch_id, first_ns, last_ns,
             open, high, low, close, execution_mic, reports, priced_first_ns, priced_last_ns, quantity,
             priced_quantity, price_quantity, cash_turnover, last_available_ns)
         SELECT '2026-01-05 10:00Z', e.series_id, b.unit, 'MONE', b.batch, b.at, b.at, b.price, b.price, b.price,
                b.price, b.mic, 1, b.at, b.at, b.quantity, b.quantity, b.amount, b.amount, $1
           FROM (VALUES ('ZXAA', 'EUR', 1, $2::bigint, 10::numeric, 1.50::numeric, 15.00::numeric),
                        ('ZXBB', 'USD', 2, $3::bigint, 20::numeric, 2::numeric, 40::numeric))
                AS b(mic, unit, batch, at, price, quantity, amount)
           JOIN ref.event_series e ON e.mic = b.mic",
        &[&available, &(T0 + 5 * SECOND), &(T0 + 7 * SECOND)],
    )?;
    for (table, column) in [("venue_day", "mic"), ("currency_day", "currency")] {
        admin.execute(
            &format!(
                "INSERT INTO serving_v2.{table} (feed_id, batch_id, last_available_ns, pending, quotes, reports,
                     series_count, day, unit, notation, quantity, priced_quantity, price_quantity, cash_turnover,
                     {column})
                 SELECT 'example', 2, $1, false, 0, 1, 1, '2026-01-05', b.unit, 'MONE', b.quantity, b.quantity,
                        b.amount, b.amount, CASE WHEN '{column}' = 'mic' THEN b.mic ELSE b.unit END
                   FROM (VALUES ('ZXAA', 'EUR', 1.50::numeric, 15.00::numeric),
                                ('ZXBB', 'USD', 2::numeric, 40::numeric)) AS b(mic, unit, quantity, amount)"
            ),
            &[&available],
        )?;
    }
    admin.execute("UPDATE ingestion.heads SET projected = 2", &[])?;
    drop_upload_records(&mut admin)?;
    market_store::migrate(&mut admin)?;
    let upgraded = breakdowns(&mut admin)?;
    admin.batch_execute(&format!(
        "TRUNCATE {}; UPDATE ingestion.heads SET projected = NULL, applied = 0",
        TABLES.join(", ")
    ))?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(2)?));
    assert_eq!(breakdowns(&mut admin)?, upgraded);
    days_match_their_minutes(&mut admin)
}

/// A store at schema 10 with one review applied by the projector and one recorded after it,
/// upgraded by migration 11: the projector's revision counts the review it applied.
#[test]
fn migration_11_counts_the_reviews_applied() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::empty(DATABASE)? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let history: [(i32, &str); 9] = [
        (
            2,
            concat!(
                include_str!("../migrations/002_ledger.sql"),
                include_str!("../migrations/002_events.sql"),
                include_str!("../migrations/002_serving.sql"),
                include_str!("../migrations/002_roles.sql"),
            ),
        ),
        (3, include_str!("../migrations/003_ledger_writer.sql")),
        (4, include_str!("../migrations/004_projector.sql")),
        (5, include_str!("../migrations/005_schema_version_read.sql")),
        (6, include_str!("../migrations/006_query.sql")),
        (7, include_str!("../migrations/007_releases.sql")),
        (8, include_str!("../migrations/008_projector_increments.sql")),
        (9, include_str!("../migrations/009_eviction.sql")),
        (10, include_str!("../migrations/010_eviction_preconditions.sql")),
    ];
    admin.batch_execute(
        "CREATE SCHEMA ingestion;
         CREATE TABLE ingestion.schema_version (
             version integer PRIMARY KEY,
             checksum bytea NOT NULL CHECK (octet_length(checksum) = 32)
         );",
    )?;
    for (version, sql) in history {
        admin.batch_execute(sql)?;
        admin.execute(
            "INSERT INTO ingestion.schema_version VALUES ($1, sha256($2))",
            &[&version, &sql.as_bytes()],
        )?;
    }
    stand_in_upload_records(&mut admin)?;
    let mut writer = scratch.writer()?;
    let a = replaced_file(&mut writer, 1, "100", "11")?;
    let b = replaced_file(&mut writer, 2, "150", "11.25")?;
    let c = replaced_file(&mut writer, 3, "175", "11.5")?;
    review(&mut writer, &a, &b)?;
    // As the projector under schema 10 left it: the first review applied, the second not yet.
    admin.execute(
        "INSERT INTO market.uncounted_versions VALUES ($1, 'replaced', 3)",
        &[&a.id.get()],
    )?;
    review(&mut writer, &b, &c)?;
    drop_upload_records(&mut admin)?;
    market_store::migrate(&mut admin)?;
    check(
        &mut admin,
        "SELECT reviewed = 2 AND applied = 1 FROM ingestion.heads",
    )?;
    use postgres::error::SqlState;
    let refused = admin
        .execute("UPDATE ingestion.heads SET applied = 3", &[])
        .err()
        .and_then(|error| error.code().cloned());
    assert_eq!(refused, Some(SqlState::CHECK_VIOLATION));
    Ok(())
}

/// This build's ledger records each version's upload (store migration 13) and queues the ISINs
/// it takes in for naming (migration 14, with the reference schema's ISIN check), for which a
/// store at an older schema has no table: stand-ins serve while the fixtures are committed.
fn stand_in_upload_records(admin: &mut Client) -> Result {
    admin.batch_execute(
        "CREATE TABLE ingestion.original_uploads (file_version_id bigint, landed_on date);
         GRANT INSERT ON ingestion.original_uploads TO markets_ingest;
         CREATE TABLE ingestion.name_queue (isin text PRIMARY KEY);
         GRANT INSERT ON ingestion.name_queue TO markets_ingest;
         CREATE FUNCTION ref.isin_is_valid(text) RETURNS boolean LANGUAGE sql IMMUTABLE RETURN true;",
    )?;
    Ok(())
}

/// Drops the stand-ins before the store is migrated, as a ledger of that schema would have left
/// the store: migration 13 then records every version as pending upload, and migration 14
/// queues the ISINs taken in.
fn drop_upload_records(admin: &mut Client) -> Result {
    admin.batch_execute(
        "DROP TABLE ingestion.original_uploads;
         DROP TABLE ingestion.name_queue;
         DROP FUNCTION ref.isin_is_valid(text);",
    )?;
    Ok(())
}

/// Whether `review` was refused as breaking the file's one chain of reviews: by the review
/// trigger, or by the key that lets a version be replaced once.
fn breaks_the_chain(review: Result) -> bool {
    use postgres::error::SqlState;
    review.is_err_and(|error| {
        error.downcast_ref::<postgres::Error>().is_some_and(|error| {
            error.code() == Some(&SqlState::CHECK_VIOLATION)
                || error.code() == Some(&SqlState::UNIQUE_VIOLATION)
        })
    })
}

/// Reviews form one chain per logical file from its first version: a review of a version that
/// does not count yet (B → C before A → B) is refused, as is naming the first version a
/// replacement, so two versions of a file never count at once. In order, the chain is accepted
/// and its last version counts.
#[test]
fn reviews_extend_one_chain_per_file() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let a = replaced_file(&mut writer, 1, "100", "11")?;
    let b = replaced_file(&mut writer, 2, "150", "11.25")?;
    let c = replaced_file(&mut writer, 3, "175", "11.5")?;
    projector::project_pending(&mut writer)?;
    assert!(breaks_the_chain(review(&mut writer, &b, &c)));
    assert!(breaks_the_chain(review(&mut writer, &b, &a)));
    check(
        &mut admin,
        "SELECT (SELECT count(*) = 0 FROM ingestion.replacements)
            AND (SELECT reviewed = 0 FROM ingestion.heads)",
    )?;
    // A review of a version that does not count is never applied: nothing changed.
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::UpToDate(Some(revision(3, 0)))
    );
    counted(&mut admin, 100, "11")?;
    review(&mut writer, &a, &b)?;
    assert!(breaks_the_chain(review(&mut writer, &a, &c)));
    assert!(breaks_the_chain(review(&mut writer, &c, &a)));
    review(&mut writer, &b, &c)?;
    check(
        &mut admin,
        "SELECT (SELECT array_agg(sequence ORDER BY sequence) = '{1,2}' FROM ingestion.replacements)
            AND (SELECT reviewed = 2 FROM ingestion.heads)",
    )?;
    projector::project_pending(&mut writer)?;
    counted(&mut admin, 175, "11.5")?;
    days_match_their_minutes(&mut admin)
}

/// A review of one feed's files is applied under that feed, also when the next batch is
/// another feed's.
#[test]
fn a_review_applies_under_its_own_feed() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let first = replaced_file(&mut writer, 1, "100", "11")?;
    let second = replaced_file(&mut writer, 2, "150", "11.25")?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(2)?));
    review(&mut writer, &first, &second)?;
    let other = FeedId::parse("other-post")?;
    let version = version_in(&mut writer, &other, "trades-1", 0)?;
    let mut fields = match trade(
        version.id,
        &report(1, None, Lifecycle::New, (400, 400), "12", "7"),
    ) {
        Event::Trade(trade) => trade.into_fields(),
        Event::Quote(_) => return Err("a trade fixture built a quote".into()),
    };
    fields.series = SeriesKeyRule::InstrumentMicCurrency.key(
        &other,
        &KeyFields {
            source_venue: "",
            book: "",
            scheme: IdScheme::Isin,
            instrument: "QZ4417020139",
            mic: "ZXAA",
            currency: "EUR",
            notation: None,
        },
    )?;
    commit(&mut writer, &version, &[Event::Trade(TradeEvent::new(fields)?)])?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(3)?));
    counted(&mut admin, 150, "11.25")?;
    check(
        &mut admin,
        "SELECT reports = 1 AND quotes = 0 FROM serving_v2.feed_day WHERE feed_id = 'other-post'",
    )?;
    replay_matches(&mut admin, &mut writer, 3)
}

const UK_HEADER: &str = "distributionTime;sourceVenue;instrumentId;transactionIdentificationCode;mifidPrice;mifidQuantity;tradingDateAndTime;instrumentIdentificationCodeType;instrumentIdentificationCode;priceNotation;priceCurrency;notionalAmount;notionalCurrency;venueOfExecution;publicationDateAndTime;transactionToBeCleared;measurementUnit;quantityInMeasurementUnit;type;mifidFlags";

/// A report of `id` in the full UK post-trade layout, published at second `second` past 10:03.
fn uk_line(id: &str, second: u32, cleared: &str, flags: &str) -> String {
    let at = format!("2026-01-05T10:03:{second:02}.000000100Z");
    format!(
        "{at};;;{id};7.5;10;2026-01-05T09:59:00.000000000Z;ISIN;ZZ0000000065;MONE;GBP;;;XOFF;{at};{cleared};;;;{flags}"
    )
}

/// Parses `lines` under the UK header and commits them, raw lines and header included.
fn commit_parsed(writer: &mut Client, name: &str, lines: &[String]) -> Result<FileVersion> {
    let feed = Feed {
        id: FeedId::parse("echo-post")?,
        kind: Kind::PostTrade,
        key: SeriesKeyRule::InstrumentMicCurrency,
    };
    let version = version_in(writer, &feed.id, name, 0)?;
    let text = std::iter::once(UK_HEADER.to_owned())
        .chain(lines.iter().cloned())
        .collect::<Vec<_>>()
        .join("\n");
    let parsed = parse(&feed, version.id, text.as_bytes())?;
    assert!(parsed.rejections.is_empty(), "{:?}", parsed.rejections);
    let header: Vec<String> = UK_HEADER.split(';').map(str::to_owned).collect();
    let rows: Vec<Row<'_>> = parsed
        .events
        .iter()
        .zip(lines)
        .map(|(event, raw)| Row { event, raw })
        .collect();
    ledger::commit(
        writer,
        &File {
            version: &version,
            landed_on: None,
            header: &header,
            content: Content::Parsed {
                rows: &rows,
                rejections: &BTreeMap::new(),
            },
        },
    )?;
    Ok(version)
}

/// A report stored before trade lines had digests (migration 3) is matched on its whole line
/// all the same: the projector rebuilds its digest from the raw line and the file's header.
#[test]
fn reports_stored_without_a_digest_are_matched_on_the_whole_line() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let originals = commit_parsed(
        &mut writer,
        "post-1",
        &[uk_line("E-1", 0, "0", ",,,,,,"), uk_line("E-2", 1, "0", ",,,,,,")],
    )?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(1)?));
    // As if committed under migration 3.
    admin.batch_execute("UPDATE market.trade_reports SET line_digest = NULL")?;
    // E-1 is cancelled exactly; E-2's cancellation differs in transactionToBeCleared.
    let cancels = commit_parsed(
        &mut writer,
        "post-2",
        &[
            uk_line("E-1", 30, "0", "CANC,,,,,,"),
            uk_line("E-2", 31, "1", "CANC,,,,,,"),
        ],
    )?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(2)?));
    assert_eq!(statuses(&mut admin, &originals)?, ["cancelled", "effective"]);
    assert_eq!(statuses(&mut admin, &cancels)?, ["cancellation", "unresolved"]);
    Ok(())
}

/// The backfill records, for each report stored without a digest, the digest the parser took of
/// its line, once; the projector then matches it without its raw line.
#[test]
fn backfilled_digests_match_without_raw_lines() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let originals = commit_parsed(
        &mut writer,
        "post-1",
        &[uk_line("E-1", 0, "0", ",,,,,,"), uk_line("E-2", 1, "0", ",,,,,,")],
    )?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(1)?));
    admin.batch_execute(
        "CREATE TABLE public.parsed AS SELECT file_version_id, line, line_digest FROM market.trade_reports;
         UPDATE market.trade_reports SET line_digest = NULL",
    )?;
    assert_eq!(
        digests::backfill(&mut writer)?,
        Backfilled {
            versions: 1,
            written: 2,
            left: 0
        }
    );
    assert_eq!(digests::backfill(&mut writer)?, Backfilled::default());
    check(
        &mut admin,
        "SELECT count(*) = 2 AND bool_and(d.line_digest = p.line_digest)
           FROM market.line_digests d JOIN public.parsed p USING (file_version_id, line)",
    )?;
    // As if raw lines were no longer kept: a digest taken of this line would match nothing.
    admin.batch_execute("UPDATE market.trade_reports SET raw_line = ''")?;
    let cancels = commit_parsed(
        &mut writer,
        "post-2",
        &[
            uk_line("E-1", 30, "0", "CANC,,,,,,"),
            uk_line("E-2", 31, "1", "CANC,,,,,,"),
        ],
    )?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(2)?));
    assert_eq!(statuses(&mut admin, &originals)?, ["cancelled", "effective"]);
    assert_eq!(statuses(&mut admin, &cancels)?, ["cancellation", "unresolved"]);
    Ok(())
}

/// Commits a version of `trades-3` refused as a whole: recorded, without a batch.
fn refused_file(writer: &mut Client, salt: u8) -> Result<FileVersion> {
    let version = version_of(writer, "trades-3", salt)?;
    ledger::commit(
        writer,
        &File {
            version: &version,
            landed_on: None,
            header: &[],
            content: Content::Refused { reason: "unreadable" },
        },
    )?;
    Ok(version)
}

/// Nothing of `trades-3` counts at 10:05.
fn nothing_counted(admin: &mut Client) -> Result {
    let minute = MINUTE_10_05;
    check(
        admin,
        &format!(
            "SELECT NOT EXISTS (SELECT 1 FROM serving_v2.trade_minute WHERE minute = {minute})
                AND NOT EXISTS (SELECT 1 FROM serving_v2.quote_minute WHERE minute = {minute})
                AND NOT EXISTS (SELECT 1 FROM serving_v2.series_minute WHERE minute = {minute})
                AND NOT EXISTS (SELECT 1 FROM serving_v2.feed_day)
                AND NOT EXISTS (SELECT 1 FROM serving_v2.latest_quote)
                AND NOT EXISTS (SELECT 1 FROM serving_v2.latest_trade)"
        ),
    )
}

/// A review whose replacement was refused withdraws the previous version and releases nothing:
/// the file counts nothing. A later review of the refused version releases its replacement, and
/// a replay gives the same tables.
#[test]
fn a_review_to_a_refused_version_withdraws_the_previous_one() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let first = replaced_file(&mut writer, 1, "100", "11")?;
    let refused = refused_file(&mut writer, 2)?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(1)?));
    counted(&mut admin, 100, "11")?;

    review(&mut writer, &first, &refused)?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Reviewed(revision(1, 1))
    );
    assert_eq!(statuses(&mut admin, &first)?, ["replaced"]);
    nothing_counted(&mut admin)?;

    let third = replaced_file(&mut writer, 3, "175", "11.5")?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(revision(2, 1))
    );
    assert_eq!(statuses(&mut admin, &third)?, ["held"]);
    nothing_counted(&mut admin)?;

    review(&mut writer, &refused, &third)?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Reviewed(revision(2, 2))
    );
    counted(&mut admin, 175, "11.5")?;
    replay_matches(&mut admin, &mut writer, 2)
}

/// The serving tables' revision is Q and the reviews applied: a review recorded while I is ahead
/// of Q counts from I, and moves the revision with that batch, not before. Readers see it in the
/// heads beside the reviews recorded.
#[test]
fn the_serving_revision_moves_with_batches_and_reviews() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let first = replaced_file(&mut writer, 1, "100", "11")?;
    let second = replaced_file(&mut writer, 2, "150", "11.25")?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(revision(1, 0))
    );
    review(&mut writer, &first, &second)?;
    let mut reader = scratch.admin()?;
    reader.batch_execute("SET ROLE markets_read")?;
    let serving = |reader: &mut Client| -> Result<(Option<Revision>, u64)> {
        let mut snapshot = Snapshot::open(reader)?;
        let heads = snapshot.heads()?;
        snapshot.close()?;
        Ok((heads.serving(), heads.reviewed))
    };
    assert_eq!(serving(&mut reader)?, (Some(revision(1, 0)), 1));
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(revision(2, 1))
    );
    assert_eq!(serving(&mut reader)?, (Some(revision(2, 1)), 1));
    counted(&mut admin, 150, "11.25")?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::UpToDate(Some(revision(2, 1)))
    );
    replay_matches(&mut admin, &mut writer, 2)
}

/// A quote whose spread needs more than 28 digits is recorded as rejected and left out of the
/// quote bars, and the projection goes on. It still counts as published and is the latest quote.
#[test]
fn a_quote_too_wide_to_measure_is_recorded_not_a_stop() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    let wide = version(&mut writer, "quotes-wide")?;
    let events = [
        quote(wide.id, 1, 10, "9.9", Some("10.1")),
        quote(wide.id, 2, 20, "0.000000000000000000000000001", Some("100")),
    ];
    commit(&mut writer, &wide, &events)?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(revision(1, 0))
    );
    check(
        &mut admin,
        &format!(
            "SELECT (SELECT count(*) = 1 AND bool_and(line = 2 AND batch_id = 1)
                       FROM market.quote_rejections WHERE file_version_id = {})
                AND (SELECT updates = 1 AND valid_ns = 50000000000 FROM serving_v2.quote_minute)
                AND (SELECT quotes = 2 FROM serving_v2.series_minute)
                AND (SELECT line = 2 AND status = 'two_sided' FROM serving_v2.latest_quote)",
            wide.id.get()
        ),
    )?;
    replay_matches(&mut admin, &mut writer, 1)
}

/// The columnstore status of the quote minute chunk that holds `at` (seconds after T0): 1 when it
/// is compressed and untouched since, with bit 8 when rows were written or decompressed into it.
fn quote_chunk_status(admin: &mut Client, at: i64) -> Result<i32> {
    Ok(admin
        .query_one(
            "SELECT c.status FROM _timescaledb_catalog.chunk c
               JOIN timescaledb_information.chunks i
                 ON c.relid = format('%I.%I', i.chunk_schema, i.chunk_name)::regclass
              WHERE i.hypertable_schema = 'serving_v2' AND i.hypertable_name = 'quote_minute'
                AND to_timestamp($1::double precision) >= i.range_start
                AND to_timestamp($1::double precision) < i.range_end",
            &[&((T0 / SECOND + at) as f64)],
        )?
        .try_get(0)?)
}

/// Days whose minute chunks are in the columnstore: a batch of a later day leaves them as they
/// are; a batch that changes a compressed day and a later one decompresses nothing of the
/// compressed day between them; and its late row is projected into the compressed day, whatever
/// TimescaleDB's limit on the rows one statement may decompress (set here to 1 for the writer's
/// session, below the two minute rows of the series' segment that the late row decompresses).
#[test]
fn compressed_days_are_left_alone_and_take_a_late_row() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    const DAY: i64 = 86_400;
    let first = version(&mut writer, "quotes-day-1")?;
    commit(
        &mut writer,
        &first,
        &[
            quote(first.id, 1, 10, "9.9", Some("10.1")),
            quote(first.id, 2, 70, "9.9", Some("10.1")),
        ],
    )?;
    let second = version(&mut writer, "quotes-day-2")?;
    commit(
        &mut writer,
        &second,
        &[quote(second.id, 1, DAY + 10, "9.8", Some("10.2"))],
    )?;
    assert_eq!(projector::project_pending(&mut writer)?, Some(BatchId::new(2)?));
    admin.batch_execute(
        "SELECT public.compress_chunk(c) FROM public.show_chunks('serving_v2.quote_minute') c",
    )?;
    assert_eq!(quote_chunk_status(&mut admin, 10)?, 1);
    assert_eq!(quote_chunk_status(&mut admin, DAY + 10)?, 1);
    writer.batch_execute("SET timescaledb.max_tuples_decompressed_per_dml_transaction = 1")?;

    let third = version(&mut writer, "quotes-day-3")?;
    commit(
        &mut writer,
        &third,
        &[quote(third.id, 1, 2 * DAY + 10, "9.6", Some("10.4"))],
    )?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(revision(3, 0))
    );
    for day in [0, DAY] {
        assert_eq!(
            quote_chunk_status(&mut admin, day + 10)?,
            1,
            "a batch of a later day decompressed a compressed day"
        );
    }

    let late = version(&mut writer, "quotes-day-1-and-3")?;
    commit(
        &mut writer,
        &late,
        &[
            quote(late.id, 1, 30, "9.7", Some("10.3")),
            quote(late.id, 2, 2 * DAY + 20, "9.5", Some("10.5")),
        ],
    )?;
    assert_eq!(
        projector::project_next(&mut writer)?,
        Step::Projected(revision(4, 0))
    );
    assert_eq!(
        quote_chunk_status(&mut admin, DAY + 10)?,
        1,
        "a batch of two days decompressed the day between them"
    );
    check(
        &mut admin,
        "SELECT count(*) = 4
                AND bool_and(updates = 2 AND batch_id = 4)
                    FILTER (WHERE minute IN ('2026-01-05 10:00:00+00', '2026-01-07 10:00:00+00'))
                AND bool_and(updates = 1 AND batch_id = 1)
                    FILTER (WHERE minute = '2026-01-05 10:01:00+00')
                AND bool_and(updates = 1 AND batch_id = 2)
                    FILTER (WHERE minute = '2026-01-06 10:00:00+00')
           FROM serving_v2.quote_minute",
    )?;
    replay_matches(&mut admin, &mut writer, 4)
}

/// Locks the chunks of the trade reports and the trade minutes that hold `at` (seconds after T0)
/// against every reader, until `tx` ends.
fn lock_trade_chunks(tx: &mut postgres::Transaction<'_>, at: i64) -> Result {
    let chunks = tx.query(
        "SELECT format('%I.%I', chunk_schema, chunk_name) FROM timescaledb_information.chunks
          WHERE hypertable_name IN ('trade_reports', 'trade_minute')
            AND to_timestamp($1::double precision) >= range_start
            AND to_timestamp($1::double precision) < range_end",
        &[&((T0 / SECOND + at) as f64)],
    )?;
    assert_eq!(chunks.len(), 2, "a chunk of each table holds the day");
    for chunk in &chunks {
        let name: String = chunk.try_get(0)?;
        tx.batch_execute(&format!("LOCK TABLE {name} IN ACCESS EXCLUSIVE MODE"))?;
    }
    Ok(())
}

/// A batch reads the trade reports and trade minutes of the days its own reports, their chains and
/// its series' latest trades are on, and of no other day kept: with the other days' chunks locked, it is
/// applied without waiting. Otherwise each batch would read every day kept, and take longer each
/// day until it ran into the statement timeout.
#[test]
fn a_batch_reads_only_the_days_of_its_reports() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut writer) = (scratch.admin()?, scratch.writer()?);
    const DAY: i64 = 86_400;
    let new = |line, id, at| report(line, Some(id), Lifecycle::New, (at, at + 1), "10", "100");
    let batches = [
        ("day-1", vec![new(1, "T1", 5), new(2, "T2", 90)]),
        ("day-2", vec![new(1, "T3", DAY + 5)]),
        ("day-3", vec![new(1, "T4", 2 * DAY + 5)]),
        (
            "day-3-cancels-day-1",
            vec![
                report(1, Some("T1"), Lifecycle::Cancel, (5, 2 * DAY + 60), "10", "100"),
                new(2, "T5", 2 * DAY + 61),
            ],
        ),
    ];
    let mut versions = Vec::new();
    for (name, reports) in &batches {
        let version = version(&mut writer, name)?;
        let events: Vec<_> = reports.iter().map(|r| trade(version.id, r)).collect();
        commit(&mut writer, &version, &events)?;
        versions.push(version);
    }
    for _ in 0..2 {
        projector::project_next(&mut writer)?;
    }
    writer.batch_execute("SET lock_timeout = '2s'")?;
    for (batch, locked) in [(3, &[0, DAY][..]), (4, &[DAY])] {
        let mut tx = admin.transaction()?;
        for &day in locked {
            lock_trade_chunks(&mut tx, day + 5)?;
        }
        assert_eq!(
            projector::project_next(&mut writer)?,
            Step::Projected(revision(batch, 0))
        );
        tx.rollback()?;
    }
    let (first, last) = (versions.first().unwrap(), versions.last().unwrap());
    assert_eq!(statuses(&mut admin, first)?, ["cancelled", "effective"]);
    assert_eq!(statuses(&mut admin, last)?, ["cancellation", "effective"]);
    check(
        &mut admin,
        &format!(
            "SELECT count(*) = 1 AND bool_and(transaction_id = 'T5' AND batch_id = 4 AND file_version_id = {})
               FROM serving_v2.latest_trade",
            last.id.get()
        ),
    )?;
    replay_matches(&mut admin, &mut writer, 4)
}

/// A report without a price, with a reason and then without one, can be a series' latest trade:
/// it keeps its currency and notation there as in the events.
fn unpriced_latest_trades(admin: &mut Client, writer: &mut Client) -> Result {
    for (batch, (name, reason)) in [
        ("unpriced-1", Some(MissingPriceReason::Pending)),
        ("unpriced-2", None),
    ]
    .into_iter()
    .enumerate()
    {
        let version = version(writer, name)?;
        let second = 200 + i64::try_from(batch)?;
        let mut fields = match trade(
            version.id,
            &report(1, None, Lifecycle::New, (second, second), "1", "5"),
        ) {
            Event::Trade(trade) => trade.into_fields(),
            Event::Quote(_) => return Err("a trade fixture built a quote".into()),
        };
        fields.series = SeriesKeyRule::InstrumentMicCurrency.key(
            &feed(),
            &KeyFields {
                source_venue: "",
                book: "",
                scheme: IdScheme::Isin,
                instrument: "US0378331005",
                mic: "ZXAA",
                currency: "EUR",
                notation: None,
            },
        )?;
        fields.price = TradePrice::Missing(MissingPrice {
            reason,
            notation: Some(Notation::Monetary),
            unit: PriceUnit::Currency(Currency::parse("EUR")?),
        });
        commit(writer, &version, &[Event::Trade(TradeEvent::new(fields)?)])?;
        let head = i64::try_from(batch)? + 5;
        assert_eq!(projector::project_pending(writer)?, Some(BatchId::new(head)?));
        let expected = reason.map_or("NULL", |_| "'PNDG'");
        check(
            admin,
            &format!(
                "SELECT count(*) = 1 AND bool_and(price IS NULL AND price_unit = 'EUR' AND notation = 'MONE'
                        AND missing_price IS NOT DISTINCT FROM {expected})
                   FROM serving_v2.latest_trade l JOIN ref.event_series e USING (series_id)
                  WHERE e.instrument = 'US0378331005'"
            ),
        )?;
    }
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

/// Synthetic files of realistic size for the measurements below: what a pre-trade feed delivers
/// in a minute (quotes over many order books) and what a post-trade feed does (new reports, and
/// amendments of reports a minute older, which resolve their chains and change older bars).
mod synthetic {
    use super::*;

    pub(super) const PRE: &str = "bench-pre";
    pub(super) const POST: &str = "bench-post";
    pub(super) const MINUTE: i64 = 60 * SECOND;
    const VENUES: [&str; 4] = ["ZXAA", "ZXBB", "ZXCC", "ZXDD"];

    /// The version of file `name` of `feed`, received and available `delay` after `at`.
    pub(super) fn version(client: &mut Client, feed: &str, name: &str, at: i64) -> Result<FileVersion> {
        let feed = FeedId::parse(feed)?;
        let mut digest = [0_u8; 32];
        for (index, byte) in name.bytes().enumerate() {
            digest[index % 32] ^= byte;
        }
        digest[31] ^= 0x5a;
        let key = FileVersionKey {
            feed,
            name: FileName::parse(name)?,
            sha256: Sha256::from_bytes(digest),
        };
        let Opened::Pending(id) = ledger::open(client, &key)? else {
            return Err(format!("{name} is committed").into());
        };
        let received = at + MINUTE + 5 * SECOND;
        Ok(FileVersion {
            id,
            key,
            received: ReceivedAt::new(UtcNanos::from_nanos(received)),
            available: AvailableAt::observed(UtcNanos::from_nanos(received)),
        })
    }

    fn price(cents: i64) -> Decimal {
        Decimal::from_parts(i128::from(cents), 2).unwrap()
    }

    /// `rows` quotes spread over `books` order books and the minute from `at`.
    pub(super) fn quotes(version: &FileVersion, at: i64, rows: u32, books: u32) -> Vec<Event> {
        let feed = &version.key.feed;
        (1..=rows)
            .map(|line| {
                let book = (line % books).to_string();
                let key = KeyFields {
                    source_venue: "1",
                    book: &book,
                    scheme: IdScheme::Isin,
                    instrument: "",
                    mic: "",
                    currency: "",
                    notation: None,
                };
                let level = |cents: i64| BookLevel {
                    price: Price {
                        value: price(cents),
                        notation: None,
                        unit: PriceUnit::BookUnit,
                    },
                    size: Quantity::new(Decimal::from_parts(i128::from(100 + line % 7), 0).unwrap()).unwrap(),
                };
                let mid = 1_000 + i64::from(line % 97);
                Event::Quote(
                    QuoteEvent::new(QuoteFields {
                        source: source(version.id, line),
                        series: SeriesKeyRule::VenueBook.key(feed, &key).unwrap(),
                        instrument: None,
                        distributed: DistributedAt::new(UtcNanos::from_nanos(
                            at + i64::from(line) * (MINUTE / i64::from(rows + 1)),
                        )),
                        sequence: None,
                        bid: Some(level(mid - 1)),
                        offer: (line % 5 != 0).then(|| level(mid + 1)),
                    })
                    .unwrap(),
                )
            })
            .collect()
    }

    /// What a synthetic report is in its chain.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Kind {
        New,
        /// Repeats the original whole line, with `CANC`.
        Cancel,
        /// The new version after a cancellation, with `AMND` and another price.
        Amend,
    }

    /// Report `line` of a file, for transaction `tid` of instrument `n`, executed at `executed`
    /// and published at `published`. Its price and quantity follow `original`, the line of the
    /// transaction's first report, so a cancellation repeats them.
    #[allow(clippy::too_many_arguments, reason = "one synthetic report, field by field")]
    fn report(
        version: &FileVersion,
        line: u32,
        original: u32,
        n: u32,
        tid: &str,
        (executed, published): (i64, i64),
        kind: Kind,
    ) -> Event {
        let feed = &version.key.feed;
        let instrument = format!("QZ{n:010}");
        let venue = VENUES[n as usize % VENUES.len()];
        let key = KeyFields {
            source_venue: "",
            book: "",
            scheme: IdScheme::Upi,
            instrument: &instrument,
            mic: venue,
            currency: "EUR",
            notation: None,
        };
        // A cancellation repeats its original's line, so its digest; an amendment is a new line.
        let digest = {
            let mut digest = [0_u8; 32];
            let text = format!("{tid}|{}", kind == Kind::Amend);
            for (index, byte) in text.bytes().enumerate() {
                digest[index % 32] ^= byte;
            }
            Sha256::from_bytes(digest)
        };
        let (lifecycle, flag) = match kind {
            Kind::New => (Lifecycle::New, None),
            Kind::Cancel => (Lifecycle::Cancel, Some("CANC")),
            Kind::Amend => (Lifecycle::Amend, Some("AMND")),
        };
        Event::Trade(
            TradeEvent::new(TradeFields {
                source: source(version.id, line),
                series: SeriesKeyRule::InstrumentMicCurrency.key(feed, &key).unwrap(),
                instrument: None,
                lifecycle,
                executed: Some(EventTime::new(UtcNanos::from_nanos(executed))),
                published: Some(PublishedAt::new(UtcNanos::from_nanos(published))),
                distributed: None,
                sequence: None,
                price: TradePrice::Reported(Price {
                    value: price(2_000 + i64::from(original % 113) + i64::from(kind == Kind::Amend)),
                    notation: Some(Notation::Monetary),
                    unit: PriceUnit::Currency(Currency::parse("EUR").unwrap()),
                }),
                quantity: Some(
                    Quantity::new(Decimal::from_parts(i128::from(10 + original % 50), 0).unwrap()).unwrap(),
                ),
                notional: None,
                execution_venue: Some(Mic::parse(venue).unwrap()),
                transaction_id: Some(TransactionId::parse(tid).unwrap()),
                flags: TradeFlags::new(
                    flag.map(|flag| FlagCode::parse(flag).unwrap())
                        .into_iter()
                        .collect::<Vec<_>>(),
                ),
                line_digest: Some(digest),
            })
            .unwrap(),
        )
    }

    /// The corrections in each file after the first: one in every `CORRECTED` reports of the
    /// file before is cancelled and amended.
    pub(super) const CORRECTED: u32 = 20;

    /// `rows` new reports of file `file`, executed from `at` over a minute across `instruments`
    /// instruments; and when `previous` gives the start of the file before, a cancellation and
    /// an amendment of every `CORRECTED`-th report it holds, which move effective trades out of
    /// that file's minute and back in at another price.
    pub(super) fn trades(
        version: &FileVersion,
        file: u32,
        at: i64,
        previous: Option<i64>,
        rows: u32,
        instruments: u32,
    ) -> Vec<Event> {
        let step = MINUTE / i64::from(rows + 1);
        let executed = |start: i64, line: u32| start + i64::from(line) * step;
        let mut events: Vec<Event> = (1..=rows)
            .map(|line| {
                let tid = format!("P{file}-{line}");
                let at = executed(at, line);
                report(
                    version,
                    line,
                    line,
                    line % instruments,
                    &tid,
                    (at, at + SECOND),
                    Kind::New,
                )
            })
            .collect();
        if let (Some(start), Some(before)) = (previous, file.checked_sub(1)) {
            let mut line = rows;
            for (offset, original) in (1..=rows).step_by(CORRECTED as usize).enumerate() {
                let tid = format!("P{before}-{original}");
                let published = at + 2 * SECOND + i64::try_from(offset).unwrap() * 1_000;
                for (kind, delay) in [(Kind::Cancel, 0), (Kind::Amend, 1)] {
                    line += 1;
                    events.push(report(
                        version,
                        line,
                        original,
                        original % instruments,
                        &tid,
                        (executed(start, original), published + delay),
                        kind,
                    ));
                }
            }
        }
        events
    }
}

/// Batches per minute through the projector, for the pull request and CI's log: `minutes`
/// minutes of a pre-trade feed (one file a minute of 20,000 quotes over 4,000 books) and a
/// post-trade feed (one file a minute of 3,000 reports over 1,000 instruments, and amendments),
/// committed first, then projected. Run with
/// `cargo test -p market-store --test projector -- --ignored --nocapture throughput`;
/// `MARKETS_BENCH_MINUTES` sets the minutes (default 30), and `MARKETS_BENCH_MIN_RATE` a rate in
/// batches a minute below which it fails.
#[test]
#[ignore = "a measurement; run on purpose against a disposable database"]
#[expect(
    clippy::disallowed_methods,
    reason = "measures wall time; nothing is decided from it"
)]
fn throughput() -> Result {
    use std::time::{Duration, Instant};
    const QUOTES: u32 = 20_000;
    const BOOKS: u32 = 4_000;
    const REPORTS: u32 = 3_000;
    const INSTRUMENTS: u32 = 1_000;
    let minutes: u32 = match std::env::var("MARKETS_BENCH_MINUTES") {
        Ok(text) => text.parse()?,
        Err(_) => 30,
    };
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Err("set MARKETS_TEST_DATABASE_URL to measure".into());
    };
    let mut writer = scratch.writer()?;
    let committing = Instant::now();
    let mut kinds = Vec::new();
    for minute in 0..minutes {
        let at = T0 + i64::from(minute) * synthetic::MINUTE;
        let version = synthetic::version(&mut writer, synthetic::PRE, &format!("pre-{minute}"), at)?;
        commit(
            &mut writer,
            &version,
            &synthetic::quotes(&version, at, QUOTES, BOOKS),
        )?;
        kinds.push("quotes");
        let version = synthetic::version(&mut writer, synthetic::POST, &format!("post-{minute}"), at)?;
        let previous = minute.checked_sub(1).map(|_| at - synthetic::MINUTE);
        let events = synthetic::trades(&version, minute, at, previous, REPORTS, INSTRUMENTS);
        commit(&mut writer, &version, &events)?;
        kinds.push("trades");
    }
    println!(
        "committed {} files in {:.1} s",
        kinds.len(),
        committing.elapsed().as_secs_f64()
    );
    let mut spent: BTreeMap<&str, Vec<Duration>> = BTreeMap::new();
    let mut all = Vec::new();
    let started = Instant::now();
    for kind in &kinds {
        let batch = Instant::now();
        assert!(matches!(
            projector::project_next(&mut writer)?,
            Step::Projected(_)
        ));
        spent.entry(kind).or_default().push(batch.elapsed());
        all.push(batch.elapsed());
    }
    let elapsed = started.elapsed();
    let ms = |durations: &[Duration]| {
        durations.iter().map(Duration::as_secs_f64).sum::<f64>() * 1000.0 / durations.len().max(1) as f64
    };
    println!(
        "projector: {} batches in {:.1} s: {:.0} batches a minute",
        all.len(),
        elapsed.as_secs_f64(),
        all.len() as f64 * 60.0 / elapsed.as_secs_f64()
    );
    for (kind, durations) in &spent {
        let fifth = (durations.len() / 5).max(1);
        println!(
            "  {kind}: {:.0} ms a batch on average; first fifth {:.0} ms, last fifth {:.0} ms",
            ms(durations),
            ms(&durations[..fifth]),
            ms(&durations[durations.len() - fifth..])
        );
    }
    let mut admin = scratch.admin()?;
    days_match_their_minutes(&mut admin)?;
    corrections_resolved(&mut admin, (minutes - 1) * REPORTS.div_ceil(synthetic::CORRECTED))?;
    let rate = all.len() as f64 * 60.0 / elapsed.as_secs_f64();
    if let Ok(floor) = std::env::var("MARKETS_BENCH_MIN_RATE") {
        let floor: f64 = floor.parse()?;
        if rate < floor {
            return Err(format!("{rate:.0} batches a minute, below the floor of {floor:.0}").into());
        }
    }
    Ok(())
}

/// Every synthetic correction resolved as cancel and replace: `pairs` originals cancelled by a
/// later batch (so the minute bars of their file changed after it), as many cancellations, and
/// no report left unresolved or orphan.
fn corrections_resolved(admin: &mut Client, pairs: u32) -> Result {
    check(
        admin,
        &format!(
            "SELECT count(*) FILTER (WHERE status = 'cancelled' AND changed_batch > batch_id) = {pairs}
                AND count(*) FILTER (WHERE status = 'cancelled') = {pairs}
                AND count(*) FILTER (WHERE status = 'cancellation') = {pairs}
                AND count(*) FILTER (WHERE status IN ('unresolved', 'orphan')) = 0
               FROM market.trade_lifecycle"
        ),
    )
}

/// The ledger commits files of new days (each opens new chunks) while the projector applies
/// them: neither waits on a lock the other holds in the opposite order, so no transaction fails
/// with a deadlock, Q reaches I, and a replay from empty gives the same tables.
#[test]
fn ingest_and_projection_run_concurrently() -> Result {
    use std::sync::atomic::{AtomicBool, Ordering};
    const DAYS: u32 = 12;
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let (mut admin, mut ingest, mut project) = (scratch.admin()?, scratch.writer()?, scratch.writer()?);
    let done = AtomicBool::new(false);
    let failures = std::thread::scope(|scope| -> Result<Vec<String>> {
        let projector = scope.spawn(|| {
            let mut failures = Vec::new();
            loop {
                let finished = done.load(Ordering::Acquire);
                match projector::project_pending(&mut project) {
                    Ok(_) if finished => return failures,
                    Ok(_) => {}
                    Err(error) => failures.push(error.to_string()),
                }
            }
        });
        let committed = (|| -> Result {
            for day in 0..DAYS {
                let at = T0 + i64::from(day) * 86_400 * SECOND;
                let pre = synthetic::version(&mut ingest, synthetic::PRE, &format!("day-{day}-pre"), at)?;
                commit(&mut ingest, &pre, &synthetic::quotes(&pre, at, 400, 50))?;
                let post = synthetic::version(&mut ingest, synthetic::POST, &format!("day-{day}-post"), at)?;
                let previous = day.checked_sub(1).map(|_| at - 86_400 * SECOND);
                commit(
                    &mut ingest,
                    &post,
                    &synthetic::trades(&post, day, at, previous, 200, 40),
                )?;
            }
            Ok(())
        })();
        done.store(true, Ordering::Release);
        let failures = projector.join().map_err(|_| "the projector thread panicked")?;
        committed?;
        Ok(failures)
    })?;
    assert!(failures.is_empty(), "{failures:#?}");
    let head = i64::from(DAYS) * 2;
    assert_eq!(heads(&mut admin)?, (Some(head), Some(head)));
    corrections_resolved(&mut admin, (DAYS - 1) * 200_u32.div_ceil(synthetic::CORRECTED))?;
    replay_matches(&mut admin, &mut project, head)
}
