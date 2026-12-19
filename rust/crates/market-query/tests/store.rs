//! The recent store on TimescaleDB, read with the `markets_read` role: files committed by the
//! ledger and applied by the projector, then asked for at knowledge cutoffs and pinned batches.
//! A cutoff never returns a row whose file was not available by it; a pinned batch gives the
//! same answer after later batches; the serving tables and the events give the same bars.
//!
//! With an archive, the batches up to the release head B are read from the release B names
//! and the rest from the recent store: for every B the answers are those of the recent store
//! alone, and a release that does not end at B is refused.
//!
//! Each test works in a database of its own and drops it, and the four roles the migration
//! creates, at the end.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]
#![allow(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    reason = "tests compute times on small inputs"
)]

mod common;

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use common::lake::{Bucket, publish};
use common::memory::{Memory, NoRelease, Releases};
use common::{Result, Scratch, at, feed, price, quote, report, trade};
use market_archive::{Lake, LakeError};
use market_core::{
    Availability, AvailableAt, BatchId, EstimateRule, Event, FileName, FileVersion, FileVersionKey,
    Lifecycle, ReceivedAt, SeriesId, Sha256, UtcNanos,
};
use market_engine::lifecycle::TradeStatus::{Cancellation, Cancelled, Effective};
use market_query::{
    Answer, Basis, Cutoff, Estimates, Knowledge, NoArchive, QueryError, Read, Request, Resolution, Revision,
    RouteError, SeriesSet, Store, StoreError, TimeRange, Version, compute,
};
use market_store::ledger::{self, Commit, Content, File, Opened, Row};
use market_store::projector::{self, ProjectError};
use market_store::recent::{ReadError, ReportClock, Snapshot};
use postgres::Client;

const DATABASE: &str = "markets_query_test";

fn observed(seconds: i64) -> AvailableAt {
    AvailableAt::observed(at(seconds))
}

/// Reserves an id for the version `salt` of the file `name`, available at `available`.
fn version(writer: &mut Client, name: &str, salt: u8, available: AvailableAt) -> Result<FileVersion> {
    let mut digest = [salt; 32];
    for (index, byte) in name.bytes().enumerate() {
        digest[index % 32] ^= byte;
    }
    let key = FileVersionKey {
        feed: feed(),
        name: FileName::parse(name)?,
        sha256: Sha256::from_bytes(digest),
    };
    let Opened::Pending(id) = ledger::open(writer, &key)? else {
        return Err(format!("{name} is committed").into());
    };
    Ok(FileVersion {
        id,
        key,
        received: ReceivedAt::new(at(3_600)),
        available,
    })
}

/// Commits `events` as the content of `version` and projects every batch committed.
fn commit(writer: &mut Client, version: &FileVersion, events: &[Event]) -> Result<BatchId> {
    let raw: Vec<String> = (1..=events.len()).map(|line| format!("row;{line}")).collect();
    let rows: Vec<Row<'_>> = events
        .iter()
        .zip(&raw)
        .map(|(event, raw)| Row { event, raw })
        .collect();
    let committed = ledger::commit(
        writer,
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

/// Records that `replacement` replaces `previous`.
fn review(writer: &mut Client, previous: &FileVersion, replacement: &FileVersion) -> Result {
    writer.execute(
        "INSERT INTO ingestion.replacements (feed_id, logical_name, previous_id, replacement_id, reviewed_ns)
         VALUES ('example', $1::text, $2, $3, 0)",
        &[
            &previous.key.name.as_str(),
            &previous.id.get(),
            &replacement.id.get(),
        ],
    )?;
    Ok(())
}

fn trades_of(version: &FileVersion, reports: &[common::Report]) -> Vec<Event> {
    reports
        .iter()
        .map(|report| Event::Trade(trade(version.id, report)))
        .collect()
}

fn series_where(client: &mut Client, condition: &str) -> Result<SeriesId> {
    let id: i64 = client
        .query_one(
            &format!("SELECT series_id FROM ref.event_series WHERE {condition}"),
            &[],
        )?
        .try_get(0)?;
    Ok(SeriesId::new(id)?)
}

fn cutoff(seconds: i64, estimates: Estimates) -> Knowledge {
    Knowledge::Cutoff(Cutoff {
        at: at(seconds),
        estimates,
    })
}

fn request(
    series: SeriesId,
    (start, end): (i64, i64),
    basis: Basis,
    knowledge: Knowledge,
    version: Version,
) -> Request {
    Request {
        series: SeriesSet::new([series]).unwrap(),
        range: TimeRange::new(at(start), at(end)).unwrap(),
        basis,
        knowledge,
        version,
    }
}

fn batch(value: i64) -> BatchId {
    BatchId::new(value).unwrap()
}

fn rev(batch_id: i64, reviews: u64) -> Revision {
    Revision {
        batch: batch(batch_id),
        reviews,
    }
}

/// Effective trade minutes over the first five minutes.
fn bars(
    reader: &mut Client,
    series: SeriesId,
    knowledge: Knowledge,
    version: Version,
) -> Result<Answer<Vec<market_query::TradeBarRow>>> {
    let request = request(series, (0, 300), Basis::Effective, knowledge, version);
    Ok(Store::new(reader).trade_bars(&request, Resolution::MINUTE)?)
}

/// Effective trade prices over the first five minutes, with the batch answered as of.
fn prices(
    reader: &mut Client,
    series: SeriesId,
    knowledge: Knowledge,
    version: Version,
) -> Result<(Option<Revision>, Vec<String>)> {
    let request = request(series, (0, 300), Basis::Effective, knowledge, version);
    let answer = Store::new(reader).trades(&request)?;
    if let Knowledge::Cutoff(cutoff) = knowledge {
        for row in &answer.data {
            assert!(
                row.available.at <= cutoff.at,
                "{row:?} was not available by {cutoff:?}"
            );
        }
    }
    Ok((answer.revision, answer.data.iter().map(price).collect()))
}

/// The serving tables and the events give the same bars as of Q.
fn served_equals_computed(reader: &mut Client, series: SeriesId) -> Result {
    let served = bars(reader, series, Knowledge::Latest, Version::Visible)?;
    assert_eq!(served.read, Read::Serving);
    let request = request(
        series,
        (0, 300),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    );
    let mut snapshot = Snapshot::open(reader)?;
    let computed = compute::trade_bars(
        &mut snapshot,
        &request,
        Resolution::MINUTE,
        served.revision.unwrap(),
    )?;
    snapshot.close()?;
    assert_eq!(served.data, computed);
    Ok(())
}

/// Each scratch database creates the cluster's markets_* roles: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
}

#[test]
fn cutoffs_and_pinned_batches() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create(DATABASE)? else {
        return Ok(());
    };
    let mut writer = scratch.session("markets_ingest")?;
    let mut reader = scratch.session("markets_read")?;

    // Batch 1, available at 100: T1 at 10 for 10, and an uncorrectable trade at 20 for 11.
    let first = version(&mut writer, "trades-1", 0, observed(100))?;
    let events = trades_of(
        &first,
        &[
            report(1, Some("T1"), Lifecycle::New, (10, 11), "10", "100"),
            report(2, None, Lifecycle::New, (20, 21), "11", "50"),
        ],
    );
    // Nothing is visible yet: an unpinned request has an empty answer, a pinned one is refused.
    commit(&mut writer, &first, &events)?;
    let trades = series_where(&mut reader, "instrument = 'QZ4417020139'")?;
    let empty = bars(&mut reader, trades, Knowledge::Latest, Version::Visible)?;
    assert_eq!((empty.revision, empty.data.len()), (None, 0));
    assert!(matches!(
        bars(&mut reader, trades, Knowledge::Latest, Version::Pinned(rev(1, 0))),
        Err(error) if matches!(
            error.downcast_ref::<StoreError<NoArchive>>(),
            Some(QueryError::NotVisible { visible: None, .. })
        )
    ));
    projector::project_pending(&mut writer)?;
    let at_one = bars(&mut reader, trades, Knowledge::Latest, Version::Visible)?;
    assert_eq!((at_one.revision, at_one.read), (Some(rev(1, 0)), Read::Serving));
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, Version::Visible)?,
        (Some(rev(1, 0)), vec!["10".to_owned(), "11".to_owned()])
    );
    served_equals_computed(&mut reader, trades)?;

    // Batch 2, available at 200: T1 cancelled and amended to 10.5. Committed, not yet projected:
    // the visible answer is still batch 1's, and batch 2 cannot be pinned.
    let second = version(&mut writer, "trades-2", 0, observed(200))?;
    let events = trades_of(
        &second,
        &[
            report(1, Some("T1"), Lifecycle::Cancel, (10, 150), "10", "100"),
            report(2, Some("T1"), Lifecycle::Amend, (10, 151), "10.5", "100"),
        ],
    );
    commit(&mut writer, &second, &events)?;
    assert_eq!(
        bars(&mut reader, trades, Knowledge::Latest, Version::Visible)?.data,
        at_one.data
    );
    let refused = bars(&mut reader, trades, Knowledge::Latest, Version::Pinned(rev(2, 0)));
    assert!(matches!(
        refused.as_ref().map_err(|error| error.downcast_ref::<StoreError<NoArchive>>()),
        Err(Some(QueryError::NotVisible { requested, visible: Some(visible) }))
            if *requested == rev(2, 0) && *visible == rev(1, 0)
    ));
    projector::project_pending(&mut writer)?;

    // Pinned to batch 1, the answer is the same as when batch 1 was visible.
    let pinned = bars(&mut reader, trades, Knowledge::Latest, Version::Pinned(rev(1, 0)))?;
    assert_eq!((pinned.revision, pinned.read), (Some(rev(1, 0)), Read::Events));
    assert_eq!(pinned.data, at_one.data);
    // At 150 the correction was not available: the answer as of batch 2 is batch 1's.
    let before = bars(
        &mut reader,
        trades,
        cutoff(150, Estimates::Admit),
        Version::Visible,
    )?;
    assert_eq!((before.revision, before.read), (Some(rev(2, 0)), Read::Events));
    assert_eq!(before.data, at_one.data);
    // From 200 it was: the served bars apply.
    let after = bars(
        &mut reader,
        trades,
        cutoff(250, Estimates::Admit),
        Version::Visible,
    )?;
    assert_eq!(after.read, Read::Serving);
    assert_ne!(after.data, at_one.data);
    assert_eq!(
        prices(
            &mut reader,
            trades,
            cutoff(250, Estimates::Admit),
            Version::Visible
        )?
        .1,
        ["10.5", "11"]
    );
    served_equals_computed(&mut reader, trades)?;

    // As published, each report carries its status at the cutoff.
    let published = |reader: &mut Client, seconds| -> Result<Vec<_>> {
        let request = request(
            trades,
            (0, 300),
            Basis::AsPublished,
            cutoff(seconds, Estimates::Admit),
            Version::Visible,
        );
        Ok(Store::new(reader)
            .trades(&request)?
            .data
            .iter()
            .map(|row| row.status)
            .collect())
    };
    assert_eq!(published(&mut reader, 150)?, [Effective, Effective]);
    assert_eq!(
        published(&mut reader, 250)?,
        [Cancelled, Effective, Cancellation, Effective]
    );

    // Batch 3, availability estimated at 120: a trade at 70 for 12.
    let estimated = AvailableAt {
        at: at(120),
        method: Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1),
    };
    let third = version(&mut writer, "trades-3", 0, estimated)?;
    let events = trades_of(&third, &[report(1, None, Lifecycle::New, (70, 71), "12", "10")]);
    commit(&mut writer, &third, &events)?;
    projector::project_pending(&mut writer)?;
    assert_eq!(
        prices(
            &mut reader,
            trades,
            cutoff(150, Estimates::Admit),
            Version::Visible
        )?
        .1,
        ["10", "11", "12"]
    );
    assert_eq!(
        prices(
            &mut reader,
            trades,
            cutoff(150, Estimates::Exclude),
            Version::Visible
        )?
        .1,
        ["10", "11"]
    );
    // However late the cutoff, excluding estimates leaves the serving tables aside.
    let exclude = bars(
        &mut reader,
        trades,
        cutoff(100_000, Estimates::Exclude),
        Version::Visible,
    )?;
    assert_eq!(exclude.read, Read::Events);
    assert_eq!(exclude.data.iter().map(|bar| bar.bar.reports).sum::<u64>(), 2);

    // Batch 4: a second version of trades-1, available at 300. It is held until reviewed.
    let replacement = version(&mut writer, "trades-1", 1, observed(300))?;
    let events = trades_of(
        &replacement,
        &[report(1, None, Lifecycle::New, (40, 41), "99", "1")],
    );
    commit(&mut writer, &replacement, &events)?;
    projector::project_pending(&mut writer)?;
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, Version::Visible)?,
        (
            Some(rev(4, 0)),
            vec!["10.5".to_owned(), "11".to_owned(), "12".to_owned()]
        )
    );
    // An answer pinned now, before the review, stays the same after it.
    let pinned = Version::Pinned(rev(4, 0));
    let before_review = prices(&mut reader, trades, Knowledge::Latest, pinned)?;
    assert_eq!(before_review.1, ["10.5", "11", "12"]);
    review(&mut writer, &first, &replacement)?;
    // The review counts from batch 4, before the projector applies it: the answer is computed,
    // with version 1 withdrawn (T1's corrections then have no original) and version 2 counted.
    let reviewed = bars(&mut reader, trades, Knowledge::Latest, Version::Visible)?;
    assert_eq!(
        (reviewed.revision, reviewed.read),
        (Some(rev(4, 1)), Read::Events)
    );
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, Version::Visible)?.1,
        ["99", "12"]
    );
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, pinned)?,
        before_review
    );
    projector::project_pending(&mut writer)?;
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, pinned)?,
        before_review
    );
    let applied = bars(&mut reader, trades, Knowledge::Latest, Version::Visible)?;
    assert_eq!(applied.read, Read::Serving);
    assert_eq!(applied.data, reviewed.data);
    served_equals_computed(&mut reader, trades)?;
    // Before the replacement was available, and as of batch 3, version 1 counts.
    assert_eq!(
        prices(
            &mut reader,
            trades,
            cutoff(250, Estimates::Admit),
            Version::Visible
        )?
        .1,
        ["10.5", "11", "12"]
    );
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, Version::Pinned(rev(3, 1)))?.1,
        ["10.5", "11", "12"]
    );

    // Batch 5: two quotes, available at 90.
    let quotes = version(&mut writer, "quotes-1", 0, observed(90))?;
    let events = [
        Event::Quote(quote(quotes.id, 1, 5, "9.9", "10.1")),
        Event::Quote(quote(quotes.id, 2, 50, "9.8", "10.2")),
    ];
    commit(&mut writer, &quotes, &events)?;
    projector::project_pending(&mut writer)?;
    let book = series_where(&mut reader, "book_id = '42'")?;
    let quote_rows = |reader: &mut Client, knowledge, version| -> Result<usize> {
        let request = request(book, (0, 60), Basis::Effective, knowledge, version);
        Ok(Store::new(reader).quotes(&request)?.data.len())
    };
    assert_eq!(
        quote_rows(&mut reader, cutoff(89, Estimates::Admit), Version::Visible)?,
        0
    );
    assert_eq!(
        quote_rows(&mut reader, cutoff(90, Estimates::Exclude), Version::Visible)?,
        2
    );
    assert_eq!(
        quote_rows(&mut reader, Knowledge::Latest, Version::Pinned(rev(4, 1)))?,
        0
    );
    let minute = request(
        book,
        (0, 60),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    );
    let quote_bars = Store::new(&mut reader).quote_bars(&minute)?;
    assert_eq!(quote_bars.data.len(), 1);
    assert_eq!(quote_bars.data[0].bar.updates, 2);

    // Batch 6: a report published before the trade stream's seal, kept among the late events.
    scratch.admin()?.execute(
        "INSERT INTO ingestion.seals VALUES ('example', 'trade', $1)",
        &[&at(0).nanos()],
    )?;
    let late = version(&mut writer, "trades-late", 0, observed(400))?;
    let events = trades_of(&late, &[report(1, None, Lifecycle::New, (-30, -29), "7", "1")]);
    commit(&mut writer, &late, &events)?;
    projector::project_pending(&mut writer)?;
    let before = request(
        trades,
        (-60, 0),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    );
    let rows = Store::new(&mut reader).trades(&before)?.data;
    assert_eq!(rows.iter().map(price).collect::<Vec<_>>(), ["7"]);

    // A series that does not exist is refused.
    let unknown = request_for_unknown();
    assert!(matches!(
        Store::new(&mut reader).trades(&unknown),
        Err(QueryError::UnknownSeries(series)) if series.get() == 999_999
    ));
    Ok(())
}

fn request_for_unknown() -> Request {
    request(
        SeriesId::new(999_999).unwrap(),
        (0, 60),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    )
}

/// A file replaced by a refused version (recorded without a batch) is withdrawn by the
/// projector, but before the refused version was available the original is what could be used:
/// the served bars, which no longer hold it, must not answer such a cutoff.
#[test]
fn a_refused_replacement_counts_from_its_availability() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create("markets_query_refused_test")? else {
        return Ok(());
    };
    let mut writer = scratch.session("markets_ingest")?;
    let mut reader = scratch.session("markets_read")?;
    let original = version(&mut writer, "trades-r", 0, observed(100))?;
    let events = trades_of(
        &original,
        &[report(1, None, Lifecycle::New, (10, 11), "10", "100")],
    );
    commit(&mut writer, &original, &events)?;
    let refused = version(&mut writer, "trades-r", 1, observed(300))?;
    let outcome = ledger::commit(
        &mut writer,
        &File {
            version: &refused,
            landed_on: None,
            header: &[],
            content: Content::Refused { reason: "layout" },
        },
    )?;
    assert!(matches!(outcome, Commit::Applied { batch: None, .. }));
    review(&mut writer, &original, &refused)?;
    projector::project_pending(&mut writer)?;
    let trades = series_where(&mut reader, "instrument = 'QZ4417020139'")?;

    let latest = bars(&mut reader, trades, Knowledge::Latest, Version::Visible)?;
    assert_eq!((latest.read, latest.data.len()), (Read::Serving, 0));
    let before = bars(
        &mut reader,
        trades,
        cutoff(150, Estimates::Admit),
        Version::Visible,
    )?;
    assert_eq!(before.read, Read::Events);
    assert_eq!(before.data.iter().map(|bar| bar.bar.reports).sum::<u64>(), 1);
    assert_eq!(
        prices(
            &mut reader,
            trades,
            cutoff(150, Estimates::Admit),
            Version::Visible
        )?
        .1,
        ["10"]
    );
    let after = bars(
        &mut reader,
        trades,
        cutoff(300, Estimates::Admit),
        Version::Visible,
    )?;
    assert_eq!((after.read, after.data.len()), (Read::Serving, 0));
    Ok(())
}

/// What a release ending at `last` holds: every report and quote of `series` committed up to
/// it, as the recent store reads them (versions stay in the recent store).
fn release_of(reader: &mut Client, series: &[SeriesId], last: BatchId) -> Result<Memory> {
    let mut snapshot = Snapshot::open(reader)?;
    let everything = (at(-86_400), at(86_400));
    let reports = snapshot.reports(series, everything, ReportClock::Bar, (None, last))?;
    let quotes = snapshot.quotes(series, everything, (None, last))?;
    snapshot.close()?;
    Ok(Memory {
        reports,
        quotes,
        versions: Vec::new(),
    })
}

/// A request of the sweep, and what it asks for.
#[derive(Debug)]
enum Asked {
    /// Trades, and trade bars of one and five minutes on the effective basis.
    Trades(Request),
    /// Quotes and quote bars.
    Quotes(Request),
}

/// Every request of the sweep: trades on both bases and quotes, at several cutoffs and every
/// revision.
fn sweep(trades: SeriesId, book: SeriesId) -> Vec<Asked> {
    let knowledge = [
        Knowledge::Latest,
        cutoff(150, Estimates::Admit),
        cutoff(250, Estimates::Exclude),
        cutoff(320, Estimates::Admit),
    ];
    let mut versions = vec![Version::Visible];
    versions.extend((1..=6).map(|batch| Version::Pinned(rev(batch, 0))));
    versions.extend((1..=6).map(|batch| Version::Pinned(rev(batch, 1))));
    let mut asked = Vec::new();
    for knowledge in knowledge {
        for &version in &versions {
            for basis in [Basis::Effective, Basis::AsPublished] {
                asked.push(Asked::Trades(request(
                    trades,
                    (-300, 300),
                    basis,
                    knowledge,
                    version,
                )));
            }
            asked.push(Asked::Quotes(request(
                book,
                (0, 60),
                Basis::Effective,
                knowledge,
                version,
            )));
        }
    }
    asked
}

/// The answers to `asked` from `store`, without saying how they were read.
fn answers<A: market_query::Archive>(
    store: &mut Store<'_, A>,
    asked: &Asked,
) -> std::result::Result<String, StoreError<A>> {
    match asked {
        Asked::Quotes(request) => {
            let quotes = store.quotes(request)?;
            let bars = store.quote_bars(request)?;
            Ok(format!("{:?} {:?} {:?}", quotes.revision, quotes.data, bars.data))
        }
        Asked::Trades(request) => {
            let trades = store.trades(request)?;
            let mut text = format!("{:?} {:?}", trades.revision, trades.data);
            if request.basis == Basis::Effective {
                for minutes in [1, 5] {
                    let bars = store.trade_bars(request, Resolution::minutes(minutes).unwrap())?;
                    text.push_str(&format!(" {:?}", bars.data));
                }
            }
            Ok(text)
        }
    }
}

/// Six batches whose correction chains cross every B: T1 amended in batch 2, T2 cancelled in
/// batch 4 (published after every range asked, so only its chain finds it), quotes in batch 3, a
/// reviewed replacement of batch 1's file in batch 5, and a late report in batch 6. Returns the
/// trade and quote series.
fn archived_scenario(scratch: &Scratch) -> Result<(SeriesId, SeriesId)> {
    let mut admin = scratch.admin()?;
    let mut writer = scratch.session("markets_ingest")?;
    let mut reader = scratch.session("markets_read")?;

    // Batch 1, available at 100: T1 at 10, a trade without a transaction id at 20, T2 at 130.
    let first = version(&mut writer, "trades-1", 0, observed(100))?;
    let events = trades_of(
        &first,
        &[
            report(1, Some("T1"), Lifecycle::New, (10, 11), "10", "100"),
            report(2, None, Lifecycle::New, (20, 21), "11", "50"),
            report(3, Some("T2"), Lifecycle::New, (130, 131), "12", "10"),
        ],
    );
    commit(&mut writer, &first, &events)?;
    // Batch 2, available at 200: T1 cancelled and amended to 10.5.
    let second = version(&mut writer, "trades-2", 0, observed(200))?;
    let events = trades_of(
        &second,
        &[
            report(1, Some("T1"), Lifecycle::Cancel, (10, 150), "10", "100"),
            report(2, Some("T1"), Lifecycle::Amend, (10, 151), "10.5", "100"),
        ],
    );
    commit(&mut writer, &second, &events)?;
    // Batch 3, available at 90: two quotes.
    let quotes = version(&mut writer, "quotes-1", 0, observed(90))?;
    let events = [
        Event::Quote(quote(quotes.id, 1, 5, "9.9", "10.1")),
        Event::Quote(quote(quotes.id, 2, 50, "9.8", "10.2")),
    ];
    commit(&mut writer, &quotes, &events)?;
    // Batch 4, available at 300: T2 cancelled, published after every range asked: as published,
    // only its chain finds it.
    let third = version(&mut writer, "trades-3", 0, observed(300))?;
    let events = trades_of(
        &third,
        &[report(1, Some("T2"), Lifecycle::Cancel, (130, 400), "12", "10")],
    );
    commit(&mut writer, &third, &events)?;
    // Batch 5, available at 350: a second version of trades-1, reviewed to replace the first.
    let replacement = version(&mut writer, "trades-1", 1, observed(350))?;
    let events = trades_of(
        &replacement,
        &[report(1, None, Lifecycle::New, (40, 41), "99", "1")],
    );
    commit(&mut writer, &replacement, &events)?;
    review(&mut writer, &first, &replacement)?;
    // Batch 6: a report published before the trade stream's seal, kept among the late events.
    admin.execute(
        "INSERT INTO ingestion.seals VALUES ('example', 'trade', $1)",
        &[&at(0).nanos()],
    )?;
    let late = version(&mut writer, "trades-late", 0, observed(400))?;
    let events = trades_of(&late, &[report(1, None, Lifecycle::New, (-30, -29), "7", "1")]);
    commit(&mut writer, &late, &events)?;
    projector::project_pending(&mut writer)?;

    let trades = series_where(&mut reader, "instrument = 'QZ4417020139'")?;
    let book = series_where(&mut reader, "book_id = '42'")?;
    // The scenario resolves a chain across B: as of batch 4, before the review, T2 is cancelled
    // and T1 amended.
    assert_eq!(
        prices(&mut reader, trades, Knowledge::Latest, Version::Pinned(rev(4, 0)))?.1,
        ["10.5", "11"]
    );

    Ok((trades, book))
}

#[test]
fn released_batches_are_read_from_the_archive() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create("markets_query_archive_test")? else {
        return Ok(());
    };
    let (trades, book) = archived_scenario(&scratch)?;
    let mut admin = scratch.admin()?;
    let mut reader = scratch.session("markets_read")?;
    let asked = sweep(trades, book);
    let expected: Vec<String> = asked
        .iter()
        .map(|asked| answers(&mut Store::new(&mut reader), asked).map_err(|error| error.to_string()))
        .collect::<std::result::Result<_, _>>()?;
    let visible = request(
        trades,
        (-300, 300),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    );
    let mut releases = Releases::default();
    for last in 1..=6_i64 {
        // B moves only to a recorded release (migration 7); these releases list no files, the
        // fake archive holds their rows.
        admin.execute(
            "INSERT INTO ingestion.releases (last_batch, first_batch, release_id) VALUES ($1, $1, $2)",
            &[&last, &format!("release-{last}")],
        )?;
        admin.execute("UPDATE ingestion.heads SET verified = $1", &[&last])?;
        releases.0.insert(
            batch(last),
            release_of(&mut reader, &[trades, book], batch(last))?,
        );
        for (asked, expected) in asked.iter().zip(&expected) {
            let mut store = Store::with_archive(&mut reader, releases.clone());
            assert_eq!(
                answers(&mut store, asked).map_err(|error| error.to_string())?,
                *expected,
                "B = {last}: {asked:?}"
            );
        }
        let answer = Store::with_archive(&mut reader, releases.clone()).trades(&visible)?;
        assert_eq!(answer.released, Some(batch(last)));
        // Without an archive, B changes nothing: every row comes from the recent store.
        let recent = Store::new(&mut reader).trade_bars(&visible, Resolution::MINUTE)?;
        assert_eq!((recent.released, recent.read), (None, Read::Serving));

        // A release that does not end at B is refused, never read in its place.
        let mut behind = releases.clone();
        behind.0.remove(&batch(last));
        let refused = Store::with_archive(&mut reader, behind).trades(&visible);
        assert!(
            matches!(
                refused,
                Err(QueryError::Source(RouteError::Archive(NoRelease(missing)))) if missing == batch(last)
            ),
            "B = {last}: {refused:?}"
        );
    }
    Ok(())
}

/// The archive as `markets-archive` publishes it, read by `market_archive::Lake`: once the
/// released event rows are evicted from the store, every answer is still the one the store gave
/// while it held them, for every B. Objects that changed or are missing are refused.
#[test]
fn the_archive_answers_once_released_rows_are_evicted() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create("markets_query_lake_test")? else {
        return Ok(());
    };
    let (trades, book) = archived_scenario(&scratch)?;
    let mut admin = scratch.admin()?;
    let mut reader = scratch.session("markets_read")?;
    let asked = sweep(trades, book);
    let expected: Vec<String> = asked
        .iter()
        .map(|asked| answers(&mut Store::new(&mut reader), asked).map_err(|error| error.to_string()))
        .collect::<std::result::Result<_, _>>()?;
    let visible = request(
        trades,
        (-300, 300),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    );
    let all_trades = Store::new(&mut reader).trades(&visible)?.data;
    assert!(!all_trades.is_empty());

    // B moves only to a release whose files are recorded.
    assert!(
        admin
            .execute("UPDATE ingestion.heads SET verified = 1", &[])
            .is_err()
    );

    let mut bucket = Bucket::default();
    for last in 1..=6_i64 {
        publish(&mut admin, &mut bucket, (last, last))?;
        admin.execute("UPDATE ingestion.heads SET verified = $1", &[&last])?;
        // Eviction: the released event rows leave the store; the lifecycle, the file versions
        // and the reviews stay.
        for table in ["quote_events", "trade_reports", "late_events"] {
            admin.execute(
                &format!("DELETE FROM market.{table} WHERE batch_id <= $1"),
                &[&last],
            )?;
        }
        let mut lake = Lake::new(scratch.session("markets_read")?, bucket.clone());
        for (asked, expected) in asked.iter().zip(&expected) {
            let mut store = Store::with_archive(&mut reader, &mut lake);
            assert_eq!(
                answers(&mut store, asked).map_err(|error| error.to_string())?,
                *expected,
                "B = {last}: {asked:?}"
            );
        }
        assert_eq!(
            Store::with_archive(&mut reader, &mut lake)
                .trades(&visible)?
                .released,
            Some(batch(last))
        );
    }
    // Every event row is gone from the store: alone, it no longer has the answer.
    assert!(Store::new(&mut reader).trades(&visible)?.data.is_empty());

    // An object that is not the one recorded is refused, and so is a missing one.
    // The version recorded is read: a newer version over every key, or a delete marker hiding
    // it, changes no answer.
    let mut replaced = bucket.clone();
    for bytes in replaced.current.values_mut() {
        bytes.clear();
        bytes.extend_from_slice(b"a newer version");
    }
    let mut hidden = bucket.clone();
    hidden.current.clear();
    for objects in [replaced, hidden] {
        let mut lake = Lake::new(scratch.session("markets_read")?, objects);
        for (asked, expected) in asked.iter().zip(&expected) {
            let mut store = Store::with_archive(&mut reader, &mut lake);
            assert_eq!(
                answers(&mut store, asked).map_err(|error| error.to_string())?,
                *expected,
                "{asked:?}"
            );
        }
    }
    let mut changed = bucket.clone();
    for bytes in changed.versions.values_mut() {
        if let Some(last) = bytes.last_mut() {
            *last ^= 1;
        }
    }
    let refused = Store::with_archive(&mut reader, Lake::new(scratch.session("markets_read")?, changed))
        .trades(&visible);
    assert!(
        matches!(
            refused,
            Err(QueryError::Source(RouteError::Archive(LakeError::Changed { .. })))
        ),
        "{refused:?}"
    );
    let refused = Store::with_archive(
        &mut reader,
        Lake::new(scratch.session("markets_read")?, Bucket::default()),
    )
    .trades(&visible);
    assert!(
        matches!(
            refused,
            Err(QueryError::Source(RouteError::Archive(LakeError::Object { .. })))
        ),
        "{refused:?}"
    );
    Ok(())
}

/// UTC day of the scenario (days since 1970-01-01): every event row of it falls there.
fn scenario_day() -> i32 {
    i32::try_from(at(0).nanos().div_euclid(86_400 * common::SECOND)).unwrap()
}

/// Evicts the scenario's day through the eviction role, as `markets-evict` does once it has
/// verified the release files: `Ok` with the rows dropped per table, or the store's refusal.
fn evict(session: &mut Client, through: i64) -> std::result::Result<Vec<(String, i64)>, postgres::Error> {
    let mut tx = session.transaction()?;
    let dropped = tx
        .query(
            "SELECT evicted_table, evicted_rows FROM market.evict_day($1, $2, 1)",
            &[&scenario_day(), &through],
        )?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    tx.commit()?;
    Ok(dropped)
}

/// Eviction through the store (`market.evict_day`, migration 9) drops a day only once every row
/// of it is in a recorded release up to B; until then it refuses and drops nothing. Once the day
/// is gone, every answer through the archive is the one the store gave while it held the rows;
/// the recent store alone refuses rather than answer without them; a reader's open snapshot
/// holds the eviction back; and a later batch that would recompute the day is not projected.
#[test]
fn evicting_a_day_changes_no_answer_read_through_the_archive() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create("markets_query_evict_test")? else {
        return Ok(());
    };
    let (trades, book) = archived_scenario(&scratch)?;
    let mut admin = scratch.admin()?;
    let mut reader = scratch.session("markets_read")?;
    let mut evictor = scratch.session("markets_evict")?;
    let asked = sweep(trades, book);
    let expected: Vec<String> = asked
        .iter()
        .map(|asked| answers(&mut Store::new(&mut reader), asked).map_err(|error| error.to_string()))
        .collect::<std::result::Result<_, _>>()?;
    let rows = |admin: &mut Client| -> Result<i64> {
        Ok(admin
            .query_one(
                "SELECT (SELECT count(*) FROM market.quote_events) + (SELECT count(*) FROM market.trade_reports)
                      + (SELECT count(*) FROM market.late_events)",
                &[],
            )?
            .try_get(0)?)
    };
    let stored = rows(&mut admin)?;
    assert!(stored > 0);
    let refusal = postgres::error::SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;

    // Not before B is recorded at all, and not while a row of the day is after B.
    assert_eq!(evict(&mut evictor, 1).unwrap_err().code(), Some(&refusal));
    let mut bucket = Bucket::default();
    for last in 1..=6_i64 {
        publish(&mut admin, &mut bucket, (last, last))?;
        admin.execute("UPDATE ingestion.heads SET verified = $1", &[&last])?;
        if last < 6 {
            let refused = evict(&mut evictor, last).unwrap_err();
            assert_eq!(refused.code(), Some(&refusal), "B = {last}: {refused:?}");
            assert_eq!(rows(&mut admin)?, stored, "B = {last}: nothing dropped");
        }
    }
    // B named wrongly is refused.
    assert_eq!(evict(&mut evictor, 5).unwrap_err().code(), Some(&refusal));

    // A reader's snapshot holds the eviction back until it ends.
    let mut early = scratch.session("markets_read")?;
    let snapshot = Snapshot::open(&mut early)?;
    evictor.batch_execute("SET lock_timeout = '200ms'")?;
    let waited = evict(&mut evictor, 6).unwrap_err();
    assert_eq!(
        waited.code(),
        Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE),
        "{waited:?}"
    );
    snapshot.close()?;
    assert_eq!(rows(&mut admin)?, stored);

    // Never in a REPEATABLE READ transaction: its snapshot could predate the lock, and miss a
    // row committed while it waited.
    evictor.batch_execute("SET default_transaction_isolation = 'repeatable read'")?;
    let isolated = evict(&mut evictor, 6).unwrap_err();
    assert_eq!(isolated.code(), Some(&refusal), "{isolated:?}");
    evictor.batch_execute("RESET default_transaction_isolation")?;
    assert_eq!(rows(&mut admin)?, stored);

    // The day's rows as the release holds them, set aside to be restored below, as
    // `markets-evict --restore` reads them back from the release files.
    for table in TABLES {
        admin.batch_execute(&format!(
            "CREATE TABLE public.kept_{table} AS SELECT * FROM market.{table};
             GRANT SELECT ON public.kept_{table} TO markets_evict"
        ))?;
    }
    let dropped = evict(&mut evictor, 6)?;
    assert_eq!(dropped.iter().map(|(_, n)| n).sum::<i64>(), stored, "{dropped:?}");
    assert_eq!(rows(&mut admin)?, 0);
    let recorded: (i32, i64) = {
        let row = admin.query_one("SELECT day, through_batch FROM ingestion.evictions", &[])?;
        (row.try_get(0)?, row.try_get(1)?)
    };
    assert_eq!(recorded, (scenario_day(), 6));

    // Every answer through the archive is unchanged.
    let mut lake = Lake::new(scratch.session("markets_read")?, bucket.clone());
    for (asked, expected) in asked.iter().zip(&expected) {
        let mut store = Store::with_archive(&mut reader, &mut lake);
        assert_eq!(
            answers(&mut store, asked).map_err(|error| error.to_string())?,
            *expected,
            "{asked:?}"
        );
    }
    // The recent store alone no longer holds batches up to 6: it says so instead of answering.
    let visible = request(
        trades,
        (-300, 300),
        Basis::Effective,
        Knowledge::Latest,
        Version::Visible,
    );
    let refused = Store::new(&mut reader).trades(&visible);
    assert!(
        matches!(
            refused,
            Err(QueryError::Source(RouteError::Recent(ReadError::Evicted(through)))) if through == batch(6)
        ),
        "{refused:?}"
    );

    // A cancellation of T1 published later the same day: projecting it would resolve T1's chain
    // over reports the store no longer holds, so the projector refuses and Q stays.
    let mut writer = scratch.session("markets_ingest")?;
    let late = version(&mut writer, "trades-4", 0, observed(500))?;
    let events = trades_of(
        &late,
        &[report(1, Some("T1"), Lifecycle::Cancel, (10, 450), "10.5", "100")],
    );
    commit(&mut writer, &late, &events)?;
    let refused = projector::project_next(&mut writer);
    assert!(
        matches!(refused, Err(ProjectError::Evicted(day)) if day == UtcNanos::from_nanos(i64::from(scenario_day()) * 86_400 * common::SECOND)),
        "{refused:?}"
    );
    let q: Option<i64> = admin
        .query_one("SELECT projected FROM ingestion.heads", &[])?
        .try_get(0)?;
    assert_eq!(q, Some(6));

    // Restored (`market.restore_day`), the day takes the cancellation: the projector goes on,
    // and the store's answers are those of the release with the newer batch.
    let mut restore = evictor.transaction()?;
    for table in TABLES {
        let columns: String = admin
            .query_one(
                "SELECT string_agg(quote_ident(attname), ', ' ORDER BY attnum) FROM pg_attribute
                  WHERE attrelid = $1::text::regclass AND attnum > 0 AND NOT attisdropped",
                &[&format!("market.{table}")],
            )?
            .try_get(0)?;
        restore.batch_execute(&format!(
            "INSERT INTO ingestion.restoring (table_name, {columns})
             SELECT '{table}', {columns} FROM public.kept_{table}"
        ))?;
    }
    let restored: i64 = restore
        .query(
            "SELECT restored_rows FROM market.restore_day($1)",
            &[&scenario_day()],
        )?
        .iter()
        .map(|row| row.get::<_, i64>(0))
        .sum();
    restore.commit()?;
    assert_eq!(restored, stored);
    assert_eq!(projector::project_pending(&mut writer)?, Some(batch(7)));
    let mut lake = Lake::new(scratch.session("markets_read")?, bucket.clone());
    for asked in &asked {
        let recent = answers(&mut Store::new(&mut reader), asked).map_err(|error| error.to_string())?;
        let mut store = Store::with_archive(&mut reader, &mut lake);
        let released = answers(&mut store, asked).map_err(|error| error.to_string())?;
        assert_eq!(recent, released, "{asked:?}");
    }
    // Its row is after B: the day is not evicted again until a release holds it.
    assert_eq!(evict(&mut evictor, 6).unwrap_err().code(), Some(&refusal));
    Ok(())
}

/// The event tables, as `ingestion.restoring` and `markets-evict` name them.
const TABLES: [&str; 3] = ["quote_events", "trade_reports", "late_events"];

/// A late quote is kept by its receipt: evicting the day it was received also removes a quote
/// distributed the day before, which is not evicted itself. Another quote for that minute must
/// not be projected over the minute without it.
#[test]
fn a_minute_whose_late_quote_was_evicted_is_not_recomputed() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create("markets_query_evict_late_test")? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let mut writer = scratch.session("markets_ingest")?;
    let mut evictor = scratch.session("markets_evict")?;
    // Quotes distributed before T0 are late: kept on their receipt day, T0's.
    admin.execute(
        "INSERT INTO ingestion.seals VALUES ('example', 'quote', $1)",
        &[&at(0).nanos()],
    )?;
    let first = version(&mut writer, "quotes-late-1", 0, observed(100))?;
    commit(
        &mut writer,
        &first,
        &[Event::Quote(quote(first.id, 1, -86_400 + 5, "9.9", "10.1"))],
    )?;
    projector::project_pending(&mut writer)?;
    let minute = |admin: &mut Client| -> Result<Vec<(i64, i64)>> {
        Ok(admin
            .query(
                "SELECT updates, batch_id FROM serving_v2.quote_minute ORDER BY minute",
                &[],
            )?
            .iter()
            .map(|row| (row.get(0), row.get(1)))
            .collect())
    };
    assert_eq!(minute(&mut admin)?, [(1, 1)]);
    let late: i64 = admin
        .query_one("SELECT count(*) FROM market.late_events", &[])?
        .try_get(0)?;
    assert_eq!(late, 1);

    let mut bucket = Bucket::default();
    publish(&mut admin, &mut bucket, (1, 1))?;
    admin.execute("UPDATE ingestion.heads SET verified = 1", &[])?;
    evict(&mut evictor, 1)?;

    // A second quote of the same minute, late too.
    let second = version(&mut writer, "quotes-late-2", 0, observed(200))?;
    commit(
        &mut writer,
        &second,
        &[Event::Quote(quote(second.id, 1, -86_400 + 10, "9.8", "10.2"))],
    )?;
    let refused = projector::project_next(&mut writer);
    assert!(
        matches!(refused, Err(ProjectError::Evicted(day)) if day == UtcNanos::from_nanos(i64::from(scenario_day()) * 86_400 * common::SECOND)),
        "{refused:?}"
    );
    // The minute is as it was, and Q stays.
    assert_eq!(minute(&mut admin)?, [(1, 1)]);
    let q: Option<i64> = admin
        .query_one("SELECT projected FROM ingestion.heads", &[])?
        .try_get(0)?;
    assert_eq!(q, Some(1));
    Ok(())
}

/// The projector waits for the release head while an eviction holds it, and the eviction then
/// commits. However the session defaults (here REPEATABLE READ, whose snapshot would be taken
/// before the wait), the projector must see the eviction and refuse the minute whose late quote
/// it removed, not recompute it without that quote.
#[test]
fn a_projector_that_waited_for_an_eviction_sees_it() -> Result {
    let _serial = serial();
    let Some(scratch) = Scratch::create("markets_query_evict_wait_test")? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let mut writer = scratch.session("markets_ingest")?;
    let mut evictor = scratch.session("markets_evict")?;
    admin.execute(
        "INSERT INTO ingestion.seals VALUES ('example', 'quote', $1)",
        &[&at(0).nanos()],
    )?;
    let first = version(&mut writer, "quotes-late-1", 0, observed(100))?;
    commit(
        &mut writer,
        &first,
        &[Event::Quote(quote(first.id, 1, -86_400 + 5, "9.9", "10.1"))],
    )?;
    projector::project_pending(&mut writer)?;
    let mut bucket = Bucket::default();
    publish(&mut admin, &mut bucket, (1, 1))?;
    admin.execute("UPDATE ingestion.heads SET verified = 1", &[])?;
    // A quote of the same minute, received the next day: it is kept on that day, not the one
    // being evicted.
    let mut second = version(&mut writer, "quotes-late-2", 0, observed(200))?;
    second.received = ReceivedAt::new(at(86_400 + 3_600));
    commit(
        &mut writer,
        &second,
        &[Event::Quote(quote(second.id, 1, -86_400 + 10, "9.8", "10.2"))],
    )?;

    // The eviction has dropped the day and holds the head, uncommitted.
    let mut eviction = evictor.transaction()?;
    eviction.query("SELECT * FROM market.evict_day($1, 1, 1)", &[&scenario_day()])?;
    writer.batch_execute("SET default_transaction_isolation = 'repeatable read'")?;
    let projecting = std::thread::spawn(move || projector::project_next(&mut writer));
    let waiting = |admin: &mut Client| -> Result<bool> {
        Ok(admin
            .query_one(
                "SELECT count(*) > 0 FROM pg_locks WHERE NOT granted AND relation = 'ingestion.heads'::regclass",
                &[],
            )?
            .try_get(0)?)
    };
    let mut tries = 0;
    while !waiting(&mut admin)? {
        tries += 1;
        assert!(tries < 300, "the projector never waited for the head");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    eviction.commit()?;
    let projected = projecting.join().map_err(|_| "the projector panicked")?;
    assert!(
        matches!(projected, Err(ProjectError::Evicted(day)) if day == UtcNanos::from_nanos(i64::from(scenario_day()) * 86_400 * common::SECOND)),
        "{projected:?}"
    );
    let q: Option<i64> = admin
        .query_one("SELECT projected FROM ingestion.heads", &[])?
        .try_get(0)?;
    assert_eq!(q, Some(1));
    Ok(())
}
