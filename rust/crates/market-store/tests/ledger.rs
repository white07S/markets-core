//! The batch ledger on TimescaleDB, under the writer's grants: a retry after a failed commit is
//! exactly-once, concurrent writers never double-commit, and the ingestion head only moves
//! forward.
//!
//! Concurrent writers need committed transactions, so this suite works in a database of its own
//! (`markets_ledger_test`) and drops it, and the four roles the migration creates, at the end.
//! It refuses to start on a cluster where those roles exist already.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests compute expected values on small inputs"
)]

mod common;

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use common::Scratch;
use market_core::{
    AvailableAt, BatchId, BookLevel, Currency, Event, FeedId, FileName, FileVersion, FileVersionId,
    FileVersionKey, IdScheme, InstrumentCode, KeyFields, Lifecycle, LineNumber, Mic, MissingPrice,
    MissingPriceReason, Notation, Notional, Price, PriceUnit, PublishedAt, Quantity, QuoteEvent, QuoteFields,
    ReceivedAt, SeriesKeyRule, Sha256, SourceRow, SourceSequence, TradeEvent, TradeFields, TradeFlags,
    TradePrice, TransactionId, UtcNanos,
};
use market_core::{DistributedAt, EventTime};
use market_ingest::{dmd_feed, parse};
use market_store::ledger::{self, Commit, Content, File, LedgerError, Opened, Row, RowProblem};
use postgres::error::SqlState;
use postgres::{Client, NoTls};

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

const DATABASE: &str = "markets_ledger_test";
/// 2026-01-05T10:00Z.
const T0: i64 = 1_767_607_200_000_000_000;

/// One scratch database at a time in this process.
static SERIAL: Mutex<()> = Mutex::new(());

fn check(client: &mut Client, sql: &str) -> Result {
    assert!(client.query_one(sql, &[])?.try_get::<_, bool>(0)?, "{sql}");
    Ok(())
}

fn key(feed: &str, name: &str) -> FileVersionKey {
    let mut digest = [0_u8; 32];
    for (index, byte) in name.bytes().enumerate() {
        digest[index % 32] ^= byte;
    }
    FileVersionKey {
        feed: FeedId::parse(feed).unwrap(),
        name: FileName::parse(name).unwrap(),
        sha256: Sha256::from_bytes(digest),
    }
}

fn reserve(client: &mut Client, key: &FileVersionKey) -> Result<FileVersionId> {
    match ledger::open(client, key)? {
        Opened::Pending(id) => Ok(id),
        Opened::Committed(id) => Err(format!("{} is committed as {id}", key.name.as_str()).into()),
    }
}

#[derive(Debug, Clone, Copy)]
enum Stream {
    Quotes,
    Trades,
}

/// A parsed file: its version, events and raw lines.
struct Fixture {
    version: FileVersion,
    events: Vec<Event>,
    raw: Vec<String>,
    rejections: BTreeMap<String, usize>,
}

fn source(id: FileVersionId, line: u32) -> SourceRow {
    SourceRow {
        file_version: id,
        line: LineNumber::new(line).unwrap(),
    }
}

fn quote(feed: &FeedId, id: FileVersionId, line: u32, start: i64) -> Event {
    let book = (line % 50).to_string();
    let fields = KeyFields {
        source_venue: "1",
        book: &book,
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
            series: SeriesKeyRule::VenueBook.key(feed, &fields).unwrap(),
            // One book's rows name their ISIN, which the ledger queues for naming.
            instrument: (line % 50 == 1)
                .then(|| InstrumentCode::parse(IdScheme::Isin, "QZ0000000017").unwrap()),
            distributed: DistributedAt::new(UtcNanos::from_nanos(start + i64::from(line) * 1_000)),
            sequence: Some(SourceSequence::new(u64::MAX - u64::from(line))),
            bid: Some(level("1.2300")),
            offer: line.is_multiple_of(2).then(|| level("0.00000001")),
        })
        .unwrap(),
    )
}

fn trade_fields(feed: &FeedId, id: FileVersionId, line: u32, start: i64) -> TradeFields {
    let fields = KeyFields {
        source_venue: "",
        book: "",
        scheme: IdScheme::Isin,
        instrument: "US0378331005",
        mic: "XOFF",
        currency: "EUR",
        notation: None,
    };
    let eur = PriceUnit::Currency(Currency::parse("EUR").unwrap());
    let at = start + i64::from(line) * 1_000;
    TradeFields {
        source: source(id, line),
        series: SeriesKeyRule::InstrumentMicCurrency.key(feed, &fields).unwrap(),
        instrument: None,
        lifecycle: Lifecycle::New,
        executed: Some(EventTime::new(UtcNanos::from_nanos(at))),
        published: Some(PublishedAt::new(UtcNanos::from_nanos(at + 10))),
        distributed: None,
        sequence: None,
        price: if line.is_multiple_of(2) {
            // Every other missing price states no reason: none is invented.
            TradePrice::Missing(MissingPrice {
                reason: (!line.is_multiple_of(4)).then_some(MissingPriceReason::Pending),
                notation: Some(Notation::Percentage),
                unit: eur,
            })
        } else {
            TradePrice::Reported(Price {
                value: "-0.5".parse().unwrap(),
                notation: Some(Notation::Percentage),
                unit: eur,
            })
        },
        quantity: Some(Quantity::new("1000000".parse().unwrap()).unwrap()),
        notional: Some(Notional {
            value: "12345678901234567890.12345678".parse().unwrap(),
            currency: Some(Currency::parse("EUR").unwrap()),
        }),
        execution_venue: Some(Mic::parse("XOFF").unwrap()),
        transaction_id: Some(TransactionId::parse(&format!("T{line}")).unwrap()),
        flags: TradeFlags::default(),
        line_digest: Some(Sha256::from_bytes([u8::try_from(line % 256).unwrap(); 32])),
    }
}

impl Fixture {
    fn new(key: FileVersionKey, id: FileVersionId, stream: Stream, rows: u32, start: i64) -> Self {
        let events = (1..=rows)
            .map(|line| match stream {
                Stream::Quotes => quote(&key.feed, id, line, start),
                Stream::Trades => {
                    Event::Trade(TradeEvent::new(trade_fields(&key.feed, id, line, start)).unwrap())
                }
            })
            .collect();
        Self {
            version: FileVersion {
                id,
                key,
                received: ReceivedAt::new(UtcNanos::from_nanos(start + 3_600_000_000_000)),
                available: AvailableAt::observed(UtcNanos::from_nanos(start + 1_800_000_000_000)),
            },
            events,
            raw: (1..=rows).map(|line| format!("row;{line}")).collect(),
            rejections: BTreeMap::from([("price: not a plain decimal".to_owned(), 2)]),
        }
    }

    fn reserved(
        client: &mut Client,
        key: FileVersionKey,
        stream: Stream,
        rows: u32,
        start: i64,
    ) -> Result<Self> {
        let id = reserve(client, &key)?;
        Ok(Self::new(key, id, stream, rows, start))
    }

    fn commit(&self, client: &mut Client) -> std::result::Result<Commit, LedgerError> {
        let rows: Vec<Row<'_>> = self
            .events
            .iter()
            .zip(&self.raw)
            .map(|(event, raw)| Row { event, raw })
            .collect();
        ledger::commit(
            client,
            &File {
                version: &self.version,
                landed_on: None,
                header: &["a".to_owned(), "b".to_owned()],
                content: Content::Parsed {
                    rows: &rows,
                    rejections: &self.rejections,
                },
            },
        )
    }

    fn id(&self) -> i64 {
        self.version.id.get()
    }
}

fn applied(batch: i64, late: u64) -> Commit {
    Commit::Applied {
        batch: Some(BatchId::new(batch).unwrap()),
        late,
    }
}

fn head(client: &mut Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT coalesce(ingested, 0) FROM ingestion.heads", &[])?
        .try_get(0)?)
}

#[test]
fn batch_ledger() -> Result {
    let _serial = SERIAL.lock().unwrap();
    an_existing_database_is_left_alone()?;
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let mut writer = scratch.writer()?;
    first_commit_and_repeats(&mut admin, &mut writer)?;
    retry_after_failed_commit(&mut admin, &mut writer)?;
    retry_after_lost_connection(&scratch, &mut admin, &mut writer)?;
    late_rows(&mut admin, &mut writer)?;
    concurrent_writers(&scratch, &mut admin)?;
    refusals(&mut admin, &mut writer)?;
    parser_fixtures(&mut admin, &mut writer)?;
    Ok(())
}

/// A database of the suite's name that the suite did not create is refused, not replaced.
fn an_existing_database_is_left_alone() -> Result {
    let Some(config) = common::config()? else {
        return Ok(());
    };
    let mut server = config.connect(NoTls)?;
    server.batch_execute(&format!("CREATE DATABASE {DATABASE}"))?;
    let mut theirs = config.clone();
    theirs.dbname(DATABASE);
    theirs
        .connect(NoTls)?
        .batch_execute("CREATE TABLE kept (note text)")?;
    let taken = Scratch::create(DATABASE);
    assert!(taken.is_err(), "took over an existing database");
    drop(taken);
    let kept: bool = theirs
        .connect(NoTls)?
        .query_one("SELECT to_regclass('kept') IS NOT NULL", &[])?
        .get(0);
    assert!(kept, "an existing database lost its tables");
    server.batch_execute(&format!("DROP DATABASE {DATABASE} WITH (FORCE)"))?;
    Ok(())
}

/// Every DMD fixture of the parser commits as parsed, including a trade report with a blank
/// price and no reason, and missing prices keep their unit and notation.
fn parser_fixtures(admin: &mut Client, writer: &mut Client) -> Result {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../market-ingest/tests/fixtures/dmd");
    let mut files = Vec::new();
    for feed in fs::read_dir(&root)? {
        for file in fs::read_dir(feed?.path())? {
            let path = file?.path();
            if path.extension().is_some_and(|ext| ext == "csv") {
                files.push(path);
            }
        }
    }
    files.sort();
    assert!(files.len() >= 4, "{files:?}");
    for path in files {
        let feed_id = path.parent().unwrap().file_name().unwrap().to_str().unwrap();
        let name = path.file_name().unwrap().to_str().unwrap();
        let feed = dmd_feed(feed_id).unwrap().feed()?;
        let bytes = fs::read(&path)?;
        let key = key(feed_id, name);
        let id = reserve(writer, &key)?;
        let parsed = parse(&feed, id, &bytes)?;
        // The parser numbers data lines from 1 after the header, as `lines()` indexes them.
        let lines: Vec<&str> = std::str::from_utf8(&bytes)?.lines().collect();
        let rows: Vec<Row<'_>> = parsed
            .events
            .iter()
            .map(|event| Row {
                event,
                raw: lines[usize::try_from(event.line().get()).unwrap()],
            })
            .collect();
        let rejections = parsed.rejection_counts();
        let version = FileVersion {
            id,
            key,
            received: ReceivedAt::new(UtcNanos::from_nanos(T0)),
            available: AvailableAt::observed(UtcNanos::from_nanos(T0)),
        };
        let file = File {
            version: &version,
            landed_on: None,
            header: &parsed.header,
            content: Content::Parsed {
                rows: &rows,
                rejections: &rejections,
            },
        };
        assert!(
            matches!(
                ledger::commit(writer, &file)?,
                Commit::Applied { batch: Some(_), .. }
            ),
            "{name}"
        );
        let stored: i64 = admin
            .query_one(
                "SELECT count(*) FROM ingestion.source_rows WHERE file_version_id = $1",
                &[&id.get()],
            )?
            .get(0);
        assert_eq!(stored, i64::try_from(rows.len())?, "{name}");
    }
    check(
        admin,
        "SELECT price IS NULL AND missing_price IS NULL AND price_unit = 'GBP'
                AND raw_line LIKE '%;T-0005;%'
           FROM market.trade_reports WHERE feed_id = 'lse-post' AND transaction_id = 'T-0005'",
    )?;
    // Issue #68: the percentage-priced reports without a price currency are stored under one
    // series keyed without a currency, apart from the instrument's GBP series, with their
    // notional in its own currency.
    check(
        admin,
        "SELECT count(*) = 2 AND count(DISTINCT t.series_id) = 1
                AND bool_and(e.currency IS NULL AND e.instrument = 'ZZ0000000065' AND e.mic = 'XOFF')
                AND bool_and(t.price_unit = 'not_reported' AND t.notation = 'PERC'
                             AND t.notional_currency = 'EUR')
           FROM market.trade_reports t JOIN ref.event_series e USING (series_id)
          WHERE t.feed_id = 'echo-uk-post' AND t.transaction_id IN ('E-0004', 'E-0005')",
    )?;
    check(
        admin,
        "SELECT count(*) = 2 FROM ref.event_series
          WHERE feed_id = 'echo-uk-post' AND instrument = 'ZZ0000000065'",
    )?;
    check(
        admin,
        "SELECT count(*) = 1 FROM market.trade_reports t JOIN ref.event_series e USING (series_id)
          WHERE t.feed_id = 'echo-eu-post' AND t.transaction_id = 'T-2001' AND e.currency IS NULL",
    )?;
    Ok(())
}

fn first_commit_and_repeats(admin: &mut Client, writer: &mut Client) -> Result {
    let a = Fixture::reserved(writer, key("example-pre", "a.csv"), Stream::Quotes, 100, T0)?;
    assert_eq!(a.commit(writer)?, applied(1, 0));
    assert_eq!(
        ledger::open(writer, &a.version.key)?,
        Opened::Committed(a.version.id)
    );
    // A repeat, and the same bytes parsed again under another reserved id, change nothing.
    assert_eq!(a.commit(writer)?, Commit::AlreadyCommitted(a.version.id));
    let other = reserve(writer, &key("example-pre", "unused.csv"))?;
    let again = Fixture::new(a.version.key.clone(), other, Stream::Quotes, 100, T0);
    assert_eq!(again.commit(writer)?, Commit::AlreadyCommitted(a.version.id));
    let id = a.id();
    for sql in [
        format!(
            "SELECT count(*) = 100 AND count(DISTINCT series_id) = 50 AND count(offer) = 50
                AND bool_and(bid::text = '1.2300' AND bid_size::text = '10' AND bid_unit = 'book')
                AND bool_and(offer IS NULL OR offer::text = '0.00000001')
                AND max(source_sequence) = 18446744073709551614
                AND bool_and(file_version_id = {id} AND batch_id = 1 AND raw_line = 'row;' || line)
                AND bool_and(chunk_time = market.floor_micros(distributed_ns))
               FROM market.quote_events"
        ),
        format!(
            "SELECT count(*) = 1 AND bool_and(header = '{{a,b}}' AND availability = 'observed'
                AND received_ns = {T0} + 3600000000000 AND available_ns = {T0} + 1800000000000)
               FROM ingestion.file_versions"
        ),
        format!(
            "SELECT accepted = 100 AND rejected = 2 AND late = 0 AND file_version_id = {id}
                AND committed_ns > {T0} FROM ingestion.batches"
        ),
        "SELECT count(*) = 50 AND bool_and(stream = 'quote' AND first_ns <= last_ns)
           FROM ingestion.affected_ranges WHERE batch_id = 1"
            .to_owned(),
        "SELECT reason = 'price: not a plain decimal' AND occurrences = 2 FROM ingestion.processing_errors"
            .to_owned(),
        "SELECT batch_id = 1 AND projected_ns IS NULL FROM ingestion.projection_work".to_owned(),
        "SELECT ingested = 1 FROM ingestion.heads".to_owned(),
        // The ISIN of the book that names one, queued once, due now.
        "SELECT array_agg(isin) = '{QZ0000000017}' AND bool_and(next_attempt <= now())
           FROM ingestion.name_queue"
            .to_owned(),
        "SELECT count(*) > 0 AND count(DISTINCT series_id) = 1 FROM market.quote_events WHERE instrument = 'QZ0000000017'"
            .to_owned(),
    ] {
        check(admin, &sql)?;
    }
    Ok(())
}

fn retry_after_failed_commit(admin: &mut Client, writer: &mut Client) -> Result {
    let b = Fixture::reserved(writer, key("example-post", "b.csv"), Stream::Trades, 40, T0)?;
    // Fail the transaction at its last insert but one, after the events were written.
    admin.batch_execute(
        "ALTER TABLE ingestion.projection_work ADD CONSTRAINT fail_next CHECK (batch_id < 0) NOT VALID",
    )?;
    let failed = b.commit(writer);
    assert!(
        matches!(&failed, Err(LedgerError::Database(e)) if e.code() == Some(&SqlState::CHECK_VIOLATION)),
        "{failed:?}"
    );
    let id = b.id();
    check(
        admin,
        &format!(
            "SELECT NOT EXISTS (SELECT FROM ingestion.file_versions WHERE file_version_id = {id})
                AND NOT EXISTS (SELECT FROM market.trade_reports)
                AND NOT EXISTS (SELECT FROM ingestion.batches WHERE batch_id = 2)
                AND (SELECT ingested = 1 FROM ingestion.heads)"
        ),
    )?;
    assert!(
        matches!(ledger::open(writer, &b.version.key)?, Opened::Pending(other) if other != b.version.id),
        "not committed: open reserves another id"
    );
    admin.batch_execute("ALTER TABLE ingestion.projection_work DROP CONSTRAINT fail_next")?;
    // The retry takes the next batch number: the failed attempt left no hole.
    assert_eq!(b.commit(writer)?, applied(2, 0));
    assert_eq!(b.commit(writer)?, Commit::AlreadyCommitted(b.version.id));
    check(
        admin,
        &format!(
            "SELECT count(*) = 40 AND count(DISTINCT line) = 40 AND bool_and(file_version_id = {id})
                AND count(price) = 20 AND bool_and(price IS NULL OR price::text = '-0.5')
                AND bool_and(price_unit = 'EUR' AND notation = 'PERC')
                AND count(*) FILTER (WHERE price IS NULL AND missing_price = 'PNDG') = 10
                AND count(*) FILTER (WHERE price IS NULL AND missing_price IS NULL) = 10
                AND bool_and(notional::text = '12345678901234567890.12345678' AND quantity = 1000000
                    AND lifecycle = 'new' AND flags = '{{}}' AND execution_mic = 'XOFF')
                AND bool_and(chunk_time = market.floor_micros(published_ns) AND executed_ns = published_ns - 10)
               FROM market.trade_reports"
        ),
    )?;
    check(
        admin,
        "SELECT count(*) = 2 AND max(batch_id) = 2 FROM ingestion.batches",
    )?;
    Ok(())
}

fn retry_after_lost_connection(scratch: &Scratch, admin: &mut Client, writer: &mut Client) -> Result {
    let c = Fixture::reserved(writer, key("example-pre", "c.csv"), Stream::Quotes, 30, T0)?;
    let mut holder = scratch.admin()?;
    let mut lock = holder.transaction()?;
    lock.execute("SELECT FROM ingestion.heads FOR UPDATE", &[])?;
    let mut victim = scratch.writer()?;
    let pid: i32 = victim.query_one("SELECT pg_backend_pid()", &[])?.get(0);
    let lost = thread::scope(|scope| -> Result<_> {
        let attempt = scope.spawn(|| c.commit(&mut victim));
        // Wait until it has staged its rows and waits for the writer lock, then cut it off.
        let mut waiting = false;
        for _ in 0..600 {
            waiting = admin
                .query_one(
                    "SELECT coalesce(bool_or(wait_event_type = 'Lock'), false)
                       FROM pg_stat_activity WHERE pid = $1",
                    &[&pid],
                )?
                .get(0);
            if waiting {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(waiting, "the commit never waited for the writer lock");
        admin.execute("SELECT pg_terminate_backend($1)", &[&pid])?;
        Ok(attempt.join().unwrap())
    })?;
    assert!(matches!(lost, Err(LedgerError::Database(_))), "{lost:?}");
    lock.rollback()?;
    check(
        admin,
        &format!(
            "SELECT NOT EXISTS (SELECT FROM ingestion.file_versions WHERE file_version_id = {})",
            c.id()
        ),
    )?;
    assert_eq!(head(admin)?, 2);
    assert_eq!(c.commit(writer)?, applied(3, 0));
    check(
        admin,
        &format!(
            "SELECT count(*) = 30 FROM market.quote_events WHERE file_version_id = {}",
            c.id()
        ),
    )?;
    Ok(())
}

fn late_rows(admin: &mut Client, writer: &mut Client) -> Result {
    // Lines 1 to 4 are older than the seal, by distribution time.
    writer.execute(
        "INSERT INTO ingestion.seals (feed_id, stream, sealed_before_ns) VALUES ('example-pre', 'quote', $1)",
        &[&(T0 + 4_500)],
    )?;
    let d = Fixture::reserved(writer, key("example-pre", "d.csv"), Stream::Quotes, 10, T0)?;
    assert_eq!(d.commit(writer)?, applied(4, 4));
    let id = d.id();
    check(
        admin,
        &format!(
            "SELECT count(*) = 4 AND bool_and(stream = 'quote' AND line <= 4 AND batch_id = 4
                AND chunk_time = market.floor_micros(received_ns) AND bid::text = '1.2300')
               FROM market.late_events WHERE file_version_id = {id}"
        ),
    )?;
    check(
        admin,
        &format!(
            "SELECT count(*) = 6 AND min(line) = 5 FROM market.quote_events WHERE file_version_id = {id}"
        ),
    )?;
    check(
        admin,
        "SELECT late = 4 AND accepted = 10 FROM ingestion.batches WHERE batch_id = 4",
    )?;
    // Trades are not sealed: their stream has no cutoff.
    check(
        admin,
        "SELECT NOT EXISTS (SELECT FROM market.late_events WHERE stream = 'trade')",
    )?;
    Ok(())
}

fn concurrent_writers(scratch: &Scratch, admin: &mut Client) -> Result {
    const WRITERS: usize = 4;
    let files: Vec<(FileVersionKey, Stream)> = (0..6)
        .map(|n| {
            if n % 2 == 0 {
                (key("example-pre", &format!("q{n}.csv")), Stream::Quotes)
            } else {
                (key("example-post", &format!("t{n}.csv")), Stream::Trades)
            }
        })
        .collect();
    let before = head(admin)?;
    let done = AtomicBool::new(false);
    let mut watcher = scratch.writer()?;
    let clients = (0..WRITERS)
        .map(|_| scratch.writer())
        .collect::<Result<Vec<_>>>()?;
    let outcomes = thread::scope(|scope| -> Result<Vec<Commit>> {
        let watch = scope.spawn(|| -> std::result::Result<Vec<i64>, String> {
            let mut read = || head(&mut watcher).map_err(|e| e.to_string());
            let mut seen = vec![read()?];
            while !done.load(Ordering::Relaxed) {
                seen.push(read()?);
            }
            seen.push(read()?);
            Ok(seen)
        });
        let writers: Vec<_> = clients
            .into_iter()
            .enumerate()
            .map(|(w, mut client)| {
                let files = &files;
                scope.spawn(move || -> std::result::Result<Vec<Commit>, String> {
                    let mut outcomes = Vec::new();
                    // Each writer goes through every file, from a different one first.
                    for n in 0..files.len() {
                        let (key, stream) = &files[(n + w) % files.len()];
                        let id = match ledger::open(&mut client, key).map_err(|e| e.to_string())? {
                            Opened::Committed(id) => {
                                outcomes.push(Commit::AlreadyCommitted(id));
                                continue;
                            }
                            Opened::Pending(id) => id,
                        };
                        let file = Fixture::new(key.clone(), id, *stream, 500, T0 + 1_000_000_000);
                        outcomes.push(file.commit(&mut client).map_err(|e| e.to_string())?);
                    }
                    Ok(outcomes)
                })
            })
            .collect();
        let mut outcomes = Vec::new();
        for writer in writers {
            outcomes.extend(writer.join().unwrap()?);
        }
        done.store(true, Ordering::Relaxed);
        let seen = watch.join().unwrap()?;
        assert!(
            seen.windows(2).all(|pair| pair[0] <= pair[1]),
            "the ingestion head moved back: {seen:?}"
        );
        Ok(outcomes)
    })?;
    let mut batches: Vec<i64> = outcomes
        .iter()
        .filter_map(|outcome| match outcome {
            Commit::Applied { batch, .. } => batch.map(BatchId::get),
            Commit::AlreadyCommitted(_) => None,
        })
        .collect();
    batches.sort_unstable();
    let expected: Vec<i64> = (before + 1..=before + 6).collect();
    assert_eq!(batches, expected, "each file once, in contiguous batches");
    assert_eq!(outcomes.len(), WRITERS * 6);
    assert_eq!(head(admin)?, before + 6);
    for sql in [
        "SELECT count(*) = count(DISTINCT (feed_id, logical_name, sha256)) FROM ingestion.file_versions",
        "SELECT count(*) = count(DISTINCT (file_version_id, line)) FROM ingestion.source_rows",
        "SELECT count(*) = 3 * 500 FROM market.quote_events
          WHERE file_version_id IN (SELECT file_version_id FROM ingestion.file_versions WHERE logical_name LIKE 'q%')",
        "SELECT count(*) = 3 * 500 FROM market.trade_reports
          WHERE file_version_id IN (SELECT file_version_id FROM ingestion.file_versions WHERE logical_name LIKE 't%')",
        "SELECT count(*) = max(batch_id) AND count(*) = (SELECT ingested FROM ingestion.heads)
           FROM ingestion.batches",
        "SELECT count(*) = (SELECT count(*) FROM ingestion.batches) FROM ingestion.projection_work",
        // One series per book and one per instrument key, however many writers created them.
        "SELECT count(*) = 51 FROM ref.event_series",
    ] {
        check(admin, sql)?;
    }
    Ok(())
}

/// Writers committing files of new days at once: each commit opens a chunk of the event tables,
/// which locks the tables its keys reference (`ref.event_series` among them). A writer waiting
/// for the heads row must hold no lock that conflicts, or the two deadlock.
#[test]
fn concurrent_writers_of_new_days_do_not_deadlock() -> Result {
    const WRITERS: usize = 3;
    const FILES: usize = 8;
    const DAY: i64 = 86_400_000_000_000;
    let _serial = SERIAL.lock().unwrap();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let clients = (0..WRITERS)
        .map(|_| scratch.writer())
        .collect::<Result<Vec<_>>>()?;
    let failures = thread::scope(|scope| {
        let writers: Vec<_> = clients
            .into_iter()
            .enumerate()
            .map(|(w, mut client)| {
                scope.spawn(move || -> Vec<String> {
                    let mut failures = Vec::new();
                    for n in 0..FILES {
                        let day = i64::try_from(w * FILES + n).unwrap();
                        let key = key("example-pre", &format!("day-{w}-{n}.csv"));
                        let file =
                            match Fixture::reserved(&mut client, key, Stream::Quotes, 200, T0 + day * DAY) {
                                Ok(file) => file,
                                Err(error) => {
                                    failures.push(error.to_string());
                                    continue;
                                }
                            };
                        if let Err(error) = file.commit(&mut client) {
                            failures.push(error.to_string());
                        }
                    }
                    failures
                })
            })
            .collect();
        writers
            .into_iter()
            .flat_map(|writer| writer.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(head(&mut admin)?, i64::try_from(WRITERS * FILES)?);
    Ok(())
}

fn refusals(admin: &mut Client, writer: &mut Client) -> Result {
    let before = head(admin)?;
    // The head cannot be moved back, whoever writes it.
    let back = writer.execute("UPDATE ingestion.heads SET ingested = 1", &[]);
    assert_eq!(
        back.err().and_then(|e| e.code().cloned()),
        Some(SqlState::CHECK_VIOLATION)
    );

    // Rows that cannot be stored are refused before anything is written.
    let mut e = Fixture::reserved(writer, key("example-post", "e.csv"), Stream::Trades, 3, T0)?;
    e.events.swap(0, 1);
    assert!(matches!(
        e.commit(writer),
        Err(LedgerError::Row {
            problem: RowProblem::LineOrder,
            ..
        })
    ));
    let stranger = Fixture::new(
        e.version.key.clone(),
        FileVersionId::new(1)?,
        Stream::Trades,
        1,
        T0,
    );
    e.events = stranger.events;
    e.raw.truncate(1);
    assert!(matches!(
        e.commit(writer),
        Err(LedgerError::Row {
            problem: RowProblem::OtherVersion,
            ..
        })
    ));

    // A refused file is recorded, once, without a batch.
    let key = key("example-post", "f.csv");
    let version = FileVersion {
        id: reserve(writer, &key)?,
        key,
        received: ReceivedAt::new(UtcNanos::from_nanos(T0)),
        available: AvailableAt::observed(UtcNanos::from_nanos(T0)),
    };
    let quarantined = File {
        version: &version,
        landed_on: None,
        header: &[],
        content: Content::Refused {
            reason: "header: no price column",
        },
    };
    let none = Commit::Applied { batch: None, late: 0 };
    assert_eq!(ledger::commit(writer, &quarantined)?, none);
    assert_eq!(
        ledger::commit(writer, &quarantined)?,
        Commit::AlreadyCommitted(version.id)
    );
    assert_eq!(ledger::open(writer, &version.key)?, Opened::Committed(version.id));
    check(
        admin,
        &format!(
            "SELECT reason = 'header: no price column' AND occurrences = 1
               FROM ingestion.processing_errors WHERE file_version_id = {}",
            version.id
        ),
    )?;
    check(
        admin,
        "SELECT NOT EXISTS (SELECT FROM ingestion.file_versions WHERE logical_name = 'e.csv')",
    )?;
    assert_eq!(head(admin)?, before);
    Ok(())
}

/// Commits per second through one writer, then two, for the pull request; run with
/// `cargo test -p market-store --test ledger -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement; run on purpose against a disposable database"]
#[expect(
    clippy::disallowed_methods,
    reason = "measures wall time; nothing is decided from it"
)]
fn throughput() -> Result {
    const FILES: usize = 20;
    const ROWS: u32 = 10_000;
    let _serial = SERIAL.lock().unwrap();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Err("set MARKETS_TEST_DATABASE_URL to measure".into());
    };
    let rate = |events: usize, elapsed: Duration| events as f64 / elapsed.as_secs_f64();
    for (label, feed, stream, writers) in [
        ("quotes, 1 writer", "bench-pre", Stream::Quotes, 1),
        ("trades, 1 writer", "bench-post", Stream::Trades, 1),
        ("quotes, 2 writers", "bench-pre", Stream::Quotes, 2),
    ] {
        let mut clients = (0..writers)
            .map(|_| scratch.writer())
            .collect::<Result<Vec<_>>>()?;
        let mut fixtures = Vec::new();
        for n in 0..FILES {
            let client = &mut clients[n % writers];
            let key = key(feed, &format!("{label}-{n}.csv").replace([' ', ','], "-"));
            fixtures.push(Fixture::reserved(
                client,
                key,
                stream,
                ROWS,
                T0 + i64::try_from(n)? * 60_000_000_000,
            )?);
        }
        let started = std::time::Instant::now();
        thread::scope(|scope| {
            for (w, client) in clients.iter_mut().enumerate() {
                let fixtures = &fixtures;
                scope.spawn(move || {
                    for file in fixtures.iter().skip(w).step_by(writers) {
                        assert!(matches!(file.commit(client).unwrap(), Commit::Applied { .. }));
                    }
                });
            }
        });
        let elapsed = started.elapsed();
        let events = FILES * ROWS as usize;
        println!(
            "{label}: {FILES} files of {ROWS} rows, {events} events in {:.2} s: {:.0} events/s, {:.0} ms per file",
            elapsed.as_secs_f64(),
            rate(events, elapsed),
            elapsed.as_secs_f64() * 1000.0 / FILES as f64
        );
    }
    Ok(())
}
