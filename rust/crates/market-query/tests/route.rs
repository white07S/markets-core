//! Routing by the release head B, over sources in memory: the batches up to B read from a
//! release that holds only those, the later ones from a recent store that holds only those, give
//! the answer of a recent store that holds every batch. That holds for every B, revision,
//! cutoff, range and basis, with correction chains whose reports lie on both sides of B. A
//! release that does not end at B is refused, never mixed with the tail.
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
use std::fmt::Debug;

use common::memory::{Memory, NoRelease, Releases};
use common::{at, quote, report, trade};
use market_core::{
    Availability, AvailableAt, BatchId, EstimateRule, FileVersionId, Lifecycle, SeriesId, TradeEvent,
};
use market_engine::knowledge::{Recorded, Review, Revision, VersionRecord};
use market_engine::lifecycle::TradeStatus;
use market_query::{
    Archive, Basis, Batches, Cutoff, Estimates, Knowledge, QueryError, Request, Resolution, RouteError,
    Routed, SeriesSet, Source, TimeRange, Version, compute,
};
use proptest::prelude::*;

const TRADES: i64 = 1;
const QUOTES: i64 = 2;
/// Q: every scenario commits one file version per batch, batches 1 to 6.
const LAST: i64 = 6;

fn batch(value: i64) -> BatchId {
    BatchId::new(value).unwrap()
}

fn series(id: i64) -> SeriesId {
    SeriesId::new(id).unwrap()
}

/// A trade report: its batch, transaction id, lifecycle, execution time and publication delay
/// in seconds, and price. Few distinct values, so corrections often match their originals.
type ReportSpec = (i64, Option<&'static str>, Lifecycle, i64, i64, &'static str);

#[derive(Debug, Clone)]
struct Scenario {
    reports: Vec<ReportSpec>,
    /// A quote's batch and distribution time in seconds.
    quotes: Vec<(i64, i64)>,
    /// Each batch's version: available at seconds, estimated or observed.
    available: Vec<(i64, bool)>,
    /// A review: the version replaced, its replacement, and the batch it counts from.
    review: Option<(i64, i64, Option<i64>)>,
}

#[derive(Debug, Clone, Copy)]
struct Ask {
    /// B; 0 when no release is verified.
    released: i64,
    revision: Revision,
    basis: Basis,
    knowledge: Knowledge,
    /// The range, in minutes from T0.
    minutes: (i64, i64),
}

fn report_spec() -> impl Strategy<Value = ReportSpec> {
    (
        1..=LAST,
        prop::sample::select(vec![None, Some("T1"), Some("T2")]),
        prop::sample::select(vec![
            Lifecycle::New,
            Lifecycle::New,
            Lifecycle::Cancel,
            Lifecycle::Amend,
        ]),
        prop::sample::select(vec![10, 70, 130, 400]),
        prop::sample::select(vec![1, 100, 300]),
        prop::sample::select(vec!["10", "11"]),
    )
        .prop_map(|(batch, transaction, lifecycle, executed, delay, price)| {
            // A correction names its transaction.
            let lifecycle = if transaction.is_none() {
                Lifecycle::New
            } else {
                lifecycle
            };
            (batch, transaction, lifecycle, executed, delay, price)
        })
}

fn scenarios() -> impl Strategy<Value = Scenario> {
    let review = (1..LAST, 1..=LAST, prop::option::of(1..=LAST)).prop_filter_map(
        "a replacement comes after the version it replaces",
        |(previous, offset, effective)| {
            let replacement = previous + offset;
            (replacement <= LAST).then_some((previous, replacement, effective))
        },
    );
    (
        prop::collection::vec(report_spec(), 0..14),
        prop::collection::vec((1..=LAST, 0_i64..600), 0..6),
        prop::collection::vec((0_i64..700, any::<bool>()), LAST as usize),
        prop::option::of(review),
    )
        .prop_map(|(reports, quotes, available, review)| Scenario {
            reports,
            quotes,
            available,
            review,
        })
}

fn asks() -> impl Strategy<Value = Ask> {
    (
        0..=LAST,
        1..=LAST,
        0_u64..=1,
        any::<bool>(),
        prop::option::of((0_i64..800, any::<bool>())),
        0_i64..8,
        1_i64..10,
    )
        .prop_map(
            |(released, revision, reviews, published, cutoff, start, length)| Ask {
                released,
                revision: Revision {
                    batch: batch(revision),
                    reviews,
                },
                basis: if published {
                    Basis::AsPublished
                } else {
                    Basis::Effective
                },
                knowledge: cutoff.map_or(Knowledge::Latest, |(seconds, admit)| {
                    Knowledge::Cutoff(Cutoff {
                        at: at(seconds),
                        estimates: if admit {
                            Estimates::Admit
                        } else {
                            Estimates::Exclude
                        },
                    })
                }),
                minutes: (start, start + length),
            },
        )
}

/// Every row and version of `scenario`, as a recent store that has evicted nothing holds them.
fn memory(scenario: &Scenario) -> Memory {
    let id = |value: i64| FileVersionId::new(value).unwrap();
    let mut memory = Memory::default();
    for (line, &(batch_id, transaction, lifecycle, executed, delay, price)) in
        (1_u32..).zip(&scenario.reports)
    {
        memory.reports.push(Recorded {
            event: trade(
                id(batch_id),
                &report(
                    line,
                    transaction,
                    lifecycle,
                    (executed, executed + delay),
                    price,
                    "100",
                ),
            ),
            series: series(TRADES),
            batch: batch(batch_id),
        });
    }
    for (line, &(batch_id, seconds)) in (1_000_u32..).zip(&scenario.quotes) {
        memory.quotes.push(Recorded {
            event: quote(id(batch_id), line, seconds, "9.9", "10.1"),
            series: series(QUOTES),
            batch: batch(batch_id),
        });
    }
    memory.versions = (1..=LAST)
        .zip(&scenario.available)
        .map(|(version, &(seconds, estimated))| VersionRecord {
            id: id(version),
            available: AvailableAt {
                at: at(seconds),
                method: if estimated {
                    Availability::Estimated(EstimateRule::DmdMinutePlusDelayV1)
                } else {
                    Availability::Observed
                },
            },
            first_of_file: true,
            replaces: None,
            replaced_by: None,
        })
        .collect();
    if let Some((previous, replacement, effective)) = scenario.review {
        let review = Review {
            previous: id(previous),
            replacement: id(replacement),
            effective: effective.map(batch),
            sequence: 1,
        };
        let previous = &mut memory.versions[usize::try_from(previous - 1).unwrap()];
        previous.replaced_by = Some(review);
        let replacement = &mut memory.versions[usize::try_from(replacement - 1).unwrap()];
        replacement.replaces = Some(review);
        replacement.first_of_file = false;
    }
    memory
}

/// The sources as routed at `released`: a release holding the batches up to it, and a recent
/// store holding every batch, or only the later ones once the released ones are `evicted` (and
/// every version either way).
fn routed(all: &Memory, released: i64, evicted: bool) -> Routed<Memory, Memory> {
    if released == 0 {
        return Routed::new(None, all.clone());
    }
    let tail = match Batches::new(Some(batch(released)), batch(LAST)) {
        _ if !evicted => all.clone(),
        Some(later) => all.only(later),
        None => Memory {
            versions: all.versions.clone(),
            ..Memory::default()
        },
    };
    Routed::new(
        Some((all.only(Batches::through(batch(released))), batch(released))),
        tail,
    )
}

fn request(ask: &Ask, of: i64) -> Request {
    Request {
        series: SeriesSet::new([series(of)]).unwrap(),
        range: TimeRange::new(at(ask.minutes.0 * 60), at(ask.minutes.1 * 60)).unwrap(),
        basis: ask.basis,
        knowledge: ask.knowledge,
        version: Version::Pinned(ask.revision),
    }
}

/// The same answer, or the same refusal, from every source in the recent store and from the
/// routed sources.
fn same<T: PartialEq + Debug, E: std::fmt::Display, F: std::fmt::Display>(
    all: Result<T, QueryError<E>>,
    routed: Result<T, QueryError<F>>,
) -> Result<(), TestCaseError> {
    prop_assert_eq!(
        all.map_err(|error| error.to_string()),
        routed.map_err(|error| error.to_string())
    );
    Ok(())
}

fn equivalent(scenario: &Scenario, ask: &Ask) -> Result<(), TestCaseError> {
    let all = memory(scenario);
    let (trades, quotes) = (request(ask, TRADES), request(ask, QUOTES));
    let revision = ask.revision;
    for evicted in [false, true] {
        let routed = || routed(&all, ask.released, evicted);
        same(
            compute::trades(&mut all.clone(), &trades, revision),
            compute::trades(&mut routed(), &trades, revision),
        )?;
        same(
            compute::quotes(&mut all.clone(), &quotes, revision),
            compute::quotes(&mut routed(), &quotes, revision),
        )?;
        same(
            compute::quote_bars(&mut all.clone(), &quotes, revision),
            compute::quote_bars(&mut routed(), &quotes, revision),
        )?;
        for minutes in [1, 5] {
            let resolution = Resolution::minutes(minutes).unwrap();
            same(
                compute::trade_bars(&mut all.clone(), &trades, resolution, revision),
                compute::trade_bars(&mut routed(), &trades, resolution, revision),
            )?;
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn a_routed_answer_is_the_recent_stores(scenario in scenarios(), ask in asks()) {
        equivalent(&scenario, &ask)?;
    }
}

/// The generator reaches the hard case: a chain with reports on both sides of B that changes
/// the answer, a correction resolved across the boundary.
#[test]
fn the_generator_reaches_chains_across_the_boundary() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let mut across = 0;
    for _ in 0..2_000 {
        let scenario = scenarios().new_tree(&mut runner).unwrap().current();
        let mut ask = asks().new_tree(&mut runner).unwrap().current();
        ask.basis = Basis::AsPublished;
        if ask.released == 0 || ask.revision.batch <= batch(ask.released) {
            continue;
        }
        let all = memory(&scenario);
        let rows = compute::trades(&mut all.clone(), &request(&ask, TRADES), ask.revision).unwrap();
        let spans = |report: &TradeEvent| {
            let chain = &report.fields().transaction_id;
            let sides: Vec<bool> = all
                .reports
                .iter()
                .filter(|other| chain.is_some() && other.event.fields().transaction_id == *chain)
                .filter(|other| other.batch <= ask.revision.batch)
                .map(|other| other.batch <= batch(ask.released))
                .collect();
            sides.contains(&true) && sides.contains(&false)
        };
        if rows
            .iter()
            .any(|row| row.status != TradeStatus::Effective && spans(&row.report))
        {
            across += 1;
            equivalent(&scenario, &ask).unwrap();
        }
    }
    assert!(across > 20, "only {across} answers resolve a chain across B");
}

/// A release that does not end at B is refused: an older one would leave batches out, a newer
/// one count them twice.
#[test]
fn only_the_release_b_names_is_read() {
    let scenario = Scenario {
        reports: vec![(1, Some("T1"), Lifecycle::New, 10, 1, "10")],
        quotes: Vec::new(),
        available: vec![(0, false); 6],
        review: None,
    };
    let all = memory(&scenario);
    let mut archive = Releases(BTreeMap::from([(batch(2), all.only(Batches::through(batch(2))))]));
    assert!(archive.release(batch(2)).is_ok());
    assert_eq!(archive.release(batch(3)).err(), Some(NoRelease(batch(3))));
    assert_eq!(archive.release(batch(1)).err(), Some(NoRelease(batch(1))));

    // A source that cannot be read fails the answer, whichever side it is on.
    let ask = Ask {
        released: 2,
        revision: Revision {
            batch: batch(LAST),
            reviews: 0,
        },
        basis: Basis::Effective,
        knowledge: Knowledge::Latest,
        minutes: (0, 10),
    };
    let mut broken = Routed::new(Some((Unreadable, batch(2))), all.clone());
    assert!(matches!(
        compute::trades(&mut broken, &request(&ask, TRADES), ask.revision),
        Err(QueryError::Source(RouteError::Archive(NoRelease(_))))
    ));
    // The recent store still holds the released batches (nothing is evicted yet): they are read
    // from the release only, so no report is counted twice, as of B or after it.
    for revision in [1, 2, LAST] {
        let mut kept = Routed::new(
            Some((all.only(Batches::through(batch(2))), batch(2))),
            all.clone(),
        );
        let revision = Revision {
            batch: batch(revision),
            reviews: 0,
        };
        assert_eq!(
            compute::trades(&mut kept, &request(&ask, TRADES), revision)
                .unwrap()
                .len(),
            1
        );
    }
}

/// A source whose every read fails.
struct Unreadable;

impl market_query::Rows for Unreadable {
    type Error = NoRelease;

    fn reports(
        &mut self,
        _: &SeriesSet,
        _: TimeRange,
        _: Basis,
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, NoRelease> {
        Err(NoRelease(batches.last()))
    }

    fn chains(
        &mut self,
        _: &[(market_core::FeedId, market_core::TransactionId)],
        batches: Batches,
    ) -> Result<Vec<Recorded<TradeEvent>>, NoRelease> {
        Err(NoRelease(batches.last()))
    }

    fn quotes(
        &mut self,
        _: &SeriesSet,
        _: TimeRange,
        batches: Batches,
    ) -> Result<Vec<Recorded<market_core::QuoteEvent>>, NoRelease> {
        Err(NoRelease(batches.last()))
    }
}

impl Source for Unreadable {
    fn versions(&mut self, _: &[FileVersionId]) -> Result<Vec<VersionRecord>, NoRelease> {
        Err(NoRelease(batch(LAST)))
    }
}
