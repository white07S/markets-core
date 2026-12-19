//! Answers computed over an in-memory source: a knowledge cutoff never returns a row whose file
//! was not available by it, nor applies a correction published after it; a pinned batch answers
//! as of that batch; one version of a file counts at a time; bars roll up from the trades that
//! count.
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

use std::collections::BTreeSet;
use std::convert::Infallible;

use common::{MINUTE, T0, at, price, quote, report, trade};
use market_core::{
    Availability, AvailableAt, BatchId, EstimateRule, FileVersionId, Lifecycle, QuoteEvent, SeriesId,
    TradeEvent, UtcNanos,
};
use market_engine::bars::bar_time;
use market_engine::knowledge::{Recorded, Review, Revision, VersionRecord};
use market_engine::lifecycle::TradeStatus::{self, Cancellation, Cancelled, Effective};
use market_query::{
    Basis, Cutoff, Estimates, Knowledge, QueryError, Request, RequestError, Resolution, SeriesSet, Source,
    TimeRange, Version, compute,
};

const TRADES: i64 = 1;
const QUOTES: i64 = 2;

fn series(id: i64) -> SeriesId {
    SeriesId::new(id).unwrap()
}

fn id(value: i64) -> FileVersionId {
    FileVersionId::new(value).unwrap()
}

/// Batch `value` with the one review of [`store`] recorded.
fn rev(value: i64) -> Revision {
    Revision {
        batch: batch(value),
        reviews: 1,
    }
}

fn batch(value: i64) -> BatchId {
    BatchId::new(value).unwrap()
}

fn observed(seconds: i64) -> AvailableAt {
    AvailableAt::observed(at(seconds))
}

fn estimated(seconds: i64) -> AvailableAt {
    AvailableAt {
        at: at(seconds),
        method: Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1),
    }
}

/// Rows held in memory, found as the recent store finds them.
#[derive(Default)]
struct Memory {
    reports: Vec<Recorded<TradeEvent>>,
    quotes: Vec<Recorded<QuoteEvent>>,
    versions: Vec<VersionRecord>,
}

impl Source for Memory {
    type Error = Infallible;

    fn reports(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        basis: Basis,
        upto: BatchId,
    ) -> Result<Vec<Recorded<TradeEvent>>, Infallible> {
        let time = |event: &TradeEvent| match basis {
            Basis::Effective => bar_time(event),
            Basis::AsPublished => event.ordering_key().at,
        };
        let chain = |event: &TradeEvent| {
            let fields = event.fields();
            fields
                .transaction_id
                .as_ref()
                .map(|tid| (fields.series.feed().clone(), tid.as_str().to_owned()))
        };
        let committed: Vec<&Recorded<TradeEvent>> = self
            .reports
            .iter()
            .filter(|report| report.batch <= upto)
            .collect();
        let hit = |report: &Recorded<TradeEvent>| {
            series.contains(report.series) && range.contains(time(&report.event))
        };
        let chains: BTreeSet<_> = committed
            .iter()
            .filter(|report| hit(report))
            .filter_map(|report| chain(&report.event))
            .collect();
        Ok(committed
            .into_iter()
            .filter(|report| hit(report) || chain(&report.event).is_some_and(|key| chains.contains(&key)))
            .cloned()
            .collect())
    }

    fn quotes(
        &mut self,
        series: &SeriesSet,
        range: TimeRange,
        upto: BatchId,
    ) -> Result<Vec<Recorded<QuoteEvent>>, Infallible> {
        Ok(self
            .quotes
            .iter()
            .filter(|quote| {
                quote.batch <= upto
                    && series.contains(quote.series)
                    && range.contains(quote.event.ordering_key().at)
            })
            .cloned()
            .collect())
    }

    /// Every version: a superset of the chains of `ids`.
    fn versions(&mut self, _ids: &[FileVersionId]) -> Result<Vec<VersionRecord>, Infallible> {
        Ok(self.versions.clone())
    }
}

fn first(version: i64, available: AvailableAt) -> VersionRecord {
    VersionRecord {
        id: id(version),
        available,
        first_of_file: true,
        replaces: None,
        replaced_by: None,
    }
}

/// Five file versions, one batch each:
///
/// 1. available at 100: T1 at 10 (price 10), and an uncorrectable trade at 20 (11);
/// 2. available at 200: T1 cancelled and amended to 10.5;
/// 3. estimated available at 120: a trade at 70 (12), in the next minute;
/// 4. available at 300: the replacement of version 1, reviewed from batch 4: a trade at 40 (99);
/// 5. estimated available at 90: two quotes.
fn store() -> Memory {
    let mut memory = Memory::default();
    let mut add = |version: i64, batch_id: i64, reports: &[common::Report]| {
        for report in reports {
            memory.reports.push(Recorded {
                event: trade(id(version), report),
                series: series(TRADES),
                batch: batch(batch_id),
            });
        }
    };
    add(
        1,
        1,
        &[
            report(1, Some("T1"), Lifecycle::New, (10, 11), "10", "100"),
            report(2, None, Lifecycle::New, (20, 21), "11", "50"),
        ],
    );
    add(
        2,
        2,
        &[
            report(1, Some("T1"), Lifecycle::Cancel, (10, 150), "10", "100"),
            report(2, Some("T1"), Lifecycle::Amend, (10, 151), "10.5", "100"),
        ],
    );
    add(3, 3, &[report(1, None, Lifecycle::New, (70, 71), "12", "10")]);
    add(4, 4, &[report(1, None, Lifecycle::New, (40, 41), "99", "1")]);
    for (line, seconds) in [(1, 5), (2, 50)] {
        memory.quotes.push(Recorded {
            event: quote(id(5), line, seconds, "9.9", "10.1"),
            series: series(QUOTES),
            batch: batch(5),
        });
    }
    let review = Review {
        previous: id(1),
        replacement: id(4),
        effective: Some(batch(4)),
        sequence: 1,
    };
    memory.versions = vec![
        VersionRecord {
            replaced_by: Some(review),
            ..first(1, observed(100))
        },
        first(2, observed(200)),
        first(3, estimated(120)),
        VersionRecord {
            first_of_file: false,
            replaces: Some(review),
            ..first(4, observed(300))
        },
        first(5, estimated(90)),
    ];
    memory
}

fn cutoff(seconds: i64, estimates: Estimates) -> Knowledge {
    Knowledge::Cutoff(Cutoff {
        at: at(seconds),
        estimates,
    })
}

/// The first hour after T0, on `basis`.
fn request(of: i64, basis: Basis, knowledge: Knowledge) -> Request {
    Request {
        series: SeriesSet::new([series(of)]).unwrap(),
        range: TimeRange::new(at(0), at(3_600)).unwrap(),
        basis,
        knowledge,
        version: Version::Visible,
    }
}

fn effective(memory: &mut Memory, knowledge: Knowledge, upto: i64) -> Vec<String> {
    let rows = compute::trades(memory, &request(TRADES, Basis::Effective, knowledge), rev(upto)).unwrap();
    if let Knowledge::Cutoff(cutoff) = knowledge {
        for row in &rows {
            assert!(
                row.available.at <= cutoff.at,
                "{row:?} was not available by {cutoff:?}"
            );
            assert!(cutoff.estimates == Estimates::Admit || !row.available.is_estimate());
        }
    }
    rows.iter().map(price).collect()
}

#[test]
fn a_cutoff_returns_only_what_was_available() {
    let mut memory = store();
    // Before any file was available: nothing.
    assert!(effective(&mut memory, cutoff(99, Estimates::Admit), 3).is_empty());
    // The cancellation was not available at 150: T1 is still effective at 10.
    assert_eq!(
        effective(&mut memory, cutoff(150, Estimates::Admit), 3),
        ["10", "11", "12"]
    );
    // Without estimates, the trade whose file availability is estimated is left out.
    assert_eq!(
        effective(&mut memory, cutoff(150, Estimates::Exclude), 3),
        ["10", "11"]
    );
    // Once the correction was available, the amended version counts in place of the original.
    assert_eq!(
        effective(&mut memory, cutoff(250, Estimates::Admit), 3),
        ["10.5", "11", "12"]
    );
    assert_eq!(effective(&mut memory, Knowledge::Latest, 3), ["10.5", "11", "12"]);
}

#[test]
fn reports_as_published_carry_their_status_at_the_cutoff() {
    let mut memory = store();
    let statuses = |memory: &mut Memory, knowledge| -> Vec<(i64, TradeStatus)> {
        compute::trades(memory, &request(TRADES, Basis::AsPublished, knowledge), rev(3))
            .unwrap()
            .iter()
            .map(|row| {
                (
                    (row.report.ordering_key().at.nanos() - T0) / common::SECOND,
                    row.status,
                )
            })
            .collect()
    };
    assert_eq!(
        statuses(&mut memory, cutoff(150, Estimates::Admit)),
        [(11, Effective), (21, Effective), (71, Effective)]
    );
    assert_eq!(
        statuses(&mut memory, cutoff(250, Estimates::Admit)),
        [
            (11, Cancelled),
            (21, Effective),
            (71, Effective),
            (150, Cancellation),
            (151, Effective)
        ]
    );
}

#[test]
fn a_pinned_batch_answers_as_of_it() {
    let mut memory = store();
    assert_eq!(effective(&mut memory, Knowledge::Latest, 1), ["10", "11"]);
    assert_eq!(effective(&mut memory, Knowledge::Latest, 2), ["10.5", "11"]);
    // From batch 4 the review counts: version 1 is withdrawn, so T1's corrections have no
    // original left, and version 4 counts in its place.
    assert_eq!(effective(&mut memory, Knowledge::Latest, 4), ["99", "12"]);
    // Before version 4 was available, version 1 is what could be used.
    assert_eq!(
        effective(&mut memory, cutoff(250, Estimates::Admit), 4),
        ["10.5", "11", "12"]
    );
}

#[test]
fn trade_bars_roll_up_what_counts() {
    let mut memory = store();
    let mut request = request(TRADES, Basis::Effective, cutoff(150, Estimates::Admit));
    request.range = TimeRange::new(at(0), at(300)).unwrap();
    let minutes = compute::trade_bars(&mut memory, &request, Resolution::MINUTE, rev(3)).unwrap();
    assert_eq!(
        minutes
            .iter()
            .map(|bar| ((bar.start.nanos() - T0) / MINUTE, bar.bar.reports))
            .collect::<Vec<_>>(),
        [(0, 2), (1, 1)]
    );
    let five = compute::trade_bars(&mut memory, &request, Resolution::minutes(5).unwrap(), rev(3)).unwrap();
    assert_eq!(five.len(), 1);
    let bar = &five[0].bar;
    let prices = bar.prices.unwrap();
    assert_eq!(five[0].start, at(0));
    assert_eq!(
        (
            prices.open.to_string(),
            prices.high.to_string(),
            prices.low.to_string(),
            prices.close.to_string()
        ),
        ("10".into(), "12".into(), "10".into(), "12".into())
    );
    assert_eq!(bar.reports, 3);
    assert_eq!(bar.quantity.unwrap().to_string(), "160");
    assert_eq!(bar.last_available, at(120));
    // The five-minute bar is the minutes merged.
    let merged = minutes[0].bar.merge(&minutes[1].bar).unwrap();
    assert_eq!(*bar, merged);

    let unaligned = Request {
        range: TimeRange::new(at(0), at(90)).unwrap(),
        ..request.clone()
    };
    assert!(matches!(
        compute::trade_bars(&mut memory, &unaligned, Resolution::MINUTE, rev(3)),
        Err(QueryError::Request(RequestError::Unaligned))
    ));
    let published = Request {
        basis: Basis::AsPublished,
        ..request
    };
    assert!(matches!(
        compute::trade_bars(&mut memory, &published, Resolution::MINUTE, rev(3)),
        Err(QueryError::Request(RequestError::TradeBarsAreEffective))
    ));
}

#[test]
fn quotes_follow_the_cutoff() {
    let mut memory = store();
    let quotes = |memory: &mut Memory, knowledge| {
        compute::quotes(memory, &request(QUOTES, Basis::Effective, knowledge), rev(5))
            .unwrap()
            .len()
    };
    assert_eq!(quotes(&mut memory, cutoff(100, Estimates::Exclude)), 0);
    assert_eq!(quotes(&mut memory, cutoff(89, Estimates::Admit)), 0);
    assert_eq!(quotes(&mut memory, cutoff(100, Estimates::Admit)), 2);
    let mut request = request(QUOTES, Basis::Effective, cutoff(100, Estimates::Admit));
    request.range = TimeRange::new(at(0), at(60)).unwrap();
    let bars = compute::quote_bars(&mut memory, &request, rev(5)).unwrap();
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].bar.updates, 2);
    // A batch before the quotes' has none.
    assert!(
        compute::quote_bars(&mut memory, &request, rev(4))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn requests_are_checked_when_built() {
    assert_eq!(SeriesSet::new([]), Err(RequestError::NoSeries));
    assert_eq!(
        SeriesSet::new((1..=1_001).map(series)),
        Err(RequestError::TooManySeries(1_001))
    );
    assert_eq!(
        SeriesSet::new([series(1), series(1)]).unwrap().to_vec(),
        [series(1)]
    );
    assert_eq!(TimeRange::new(at(5), at(5)), Err(RequestError::EmptyRange));
    assert_eq!(Resolution::minutes(0), Err(RequestError::Resolution(0)));
    assert_eq!(Resolution::minutes(7), Err(RequestError::Resolution(7)));
    assert_eq!(Resolution::minutes(1_440).unwrap().get(), 1_440);
    let fifteen = Resolution::minutes(15).unwrap();
    assert_eq!(
        fifteen.bar_of(UtcNanos::from_nanos(T0 + 16 * MINUTE + 1)),
        Some(UtcNanos::from_nanos(T0 + 15 * MINUTE))
    );
    assert_eq!(
        fifteen.bar_of(UtcNanos::from_nanos(-1)),
        Some(UtcNanos::from_nanos(-15 * MINUTE))
    );
}

/// A revision answered before a review was recorded gives the same answer after it, although
/// the review counts from that revision's batch.
#[test]
fn a_pinned_revision_ignores_a_later_review() {
    let mut memory = store();
    let before = Revision {
        batch: batch(4),
        reviews: 0,
    };
    let request = request(TRADES, Basis::Effective, Knowledge::Latest);
    let prices = |memory: &mut Memory, at| -> Vec<String> {
        compute::trades(memory, &request, at)
            .unwrap()
            .iter()
            .map(price)
            .collect()
    };
    assert_eq!(prices(&mut memory, before), ["10.5", "11", "12"]);
    assert_eq!(prices(&mut memory, rev(4)), ["99", "12"]);
}

/// Three reviewed versions of one file, each with the same trade and no transaction id, the
/// middle one's availability estimated: excluding estimates counts the trade once.
#[test]
fn a_replacement_chain_counts_once_without_estimates() {
    let mut memory = Memory::default();
    let mut versions = Vec::new();
    for (version, available) in [(6, observed(100)), (7, estimated(200)), (8, observed(300))] {
        memory.reports.push(Recorded {
            event: trade(
                id(version),
                &report(1, None, Lifecycle::New, (10, 11), "10", "100"),
            ),
            series: series(TRADES),
            batch: batch(version),
        });
        versions.push(VersionRecord {
            first_of_file: version == 6,
            ..first(version, available)
        });
    }
    for (index, sequence) in [(1, 1), (2, 2)] {
        let review = Review {
            previous: versions[index - 1].id,
            replacement: versions[index].id,
            effective: None,
            sequence,
        };
        versions[index - 1].replaced_by = Some(review);
        versions[index].replaces = Some(review);
    }
    memory.versions = versions;
    let at = Revision {
        batch: batch(8),
        reviews: 2,
    };
    let rows = compute::trades(
        &mut memory,
        &request(TRADES, Basis::Effective, cutoff(400, Estimates::Exclude)),
        at,
    )
    .unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| row.report.fields().source.file_version.get())
            .collect::<Vec<_>>(),
        [8]
    );
}

#[test]
fn latest_keeps_the_last_of_each_series_that_counts() {
    let mut memory = store();
    let latest = |memory: &mut Memory, knowledge| -> Vec<String> {
        compute::latest_trades(memory, &request(TRADES, Basis::Effective, knowledge), rev(3))
            .unwrap()
            .iter()
            .map(price)
            .collect()
    };
    // Published last among what counts: the trade published at 71, at a cutoff that admits it.
    assert_eq!(latest(&mut memory, cutoff(150, Estimates::Admit)), ["12"]);
    // Without estimates it does not count; the trade published at 21 is the last.
    assert_eq!(latest(&mut memory, cutoff(150, Estimates::Exclude)), ["11"]);
    // Once the amendment counts, it is the last effective report published (151); the
    // cancellation published at 150 is not a trade.
    assert_eq!(latest(&mut memory, cutoff(250, Estimates::Exclude)), ["10.5"]);
    let quotes = compute::latest_quotes(
        &mut memory,
        &request(QUOTES, Basis::Effective, cutoff(100, Estimates::Admit)),
        rev(5),
    )
    .unwrap();
    assert_eq!(quotes.len(), 1);
    assert_eq!(quotes[0].quote.ordering_key().at, at(50));
    assert!(
        compute::latest_quotes(
            &mut memory,
            &request(QUOTES, Basis::Effective, cutoff(89, Estimates::Admit)),
            rev(5)
        )
        .unwrap()
        .is_empty()
    );
}
