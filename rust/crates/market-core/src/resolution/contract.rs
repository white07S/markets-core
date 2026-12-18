//! Shared identifier resolver contract. Seed file 1 of feed `example` and feed
//! records 1 through 12 (one per line). At day 20,000, known at 2025-01-01 UTC,
//! QZ4417020139 names share 10. Its operating MIC ZXAA has two admitted lines on
//! segment ZXAB (20 in EUR and 21 in USD). XOFF and XXXX are known, ZXZZ and
//! QZ6629051745 unknown. No convention covers JPY or PERC. Use a fresh fixture.

use std::error::Error;

use super::{
    Confidence, Hold, IdentifierResolver, Method, Model, Outcome, Proposal, Request, Target, WorkItem,
};
use crate::{
    Currency, FeedId, FileVersionId, InstrumentCode, InstrumentId, Isin, LineNumber, ListingId, Mic,
    Notation, SeriesKeyRule, Sha256, SourceRecordId, SourceRow, SourceVenue, UtcNanos, VenueBookId,
};

/// Default exact-match request for a line of the fixture.
///
/// # Errors
/// A zero line or invalid fixture value.
pub fn request(line: u32) -> Result<Request, Box<dyn Error>> {
    Ok(Request {
        source: SourceRow {
            file_version: FileVersionId::new(1)?,
            line: LineNumber::new(line)?,
        },
        input: SourceRecordId::new(i64::from(line))?,
        feed: FeedId::parse("example")?,
        key_rule: SeriesKeyRule::InstrumentMicCurrency,
        book: None,
        instrument: Some(InstrumentCode::Isin(Isin::parse("QZ4417020139")?)),
        mic: Some(Mic::parse("ZXAA")?),
        currency: Some(Currency::parse("EUR")?),
        notation: Some(Notation::Monetary),
        trade_day: 20_000,
        known_at: UtcNanos::from_nanos(1_735_689_600_000_000_000),
        proposal: None,
    })
}

/// Check the contract against a seeded implementation.
///
/// # Errors
/// Propagates fixture and adapter errors.
///
/// # Panics
/// An assertion names the first contract violation.
pub fn run<R: IdentifierResolver>(resolver: &mut R) -> Result<(), Box<dyn Error>>
where
    R::Error: 'static,
{
    let target = Target {
        instrument: InstrumentId::new(10)?,
        listing: Some(ListingId::new(20)?),
    };
    let exact = request(1)?;
    let first = resolver.resolve(&exact)?;
    let Outcome::Linked(series, chosen) = first.outcome else {
        return Err("exact match was held".into());
    };
    assert_eq!(chosen, target);
    assert_eq!(first.input, exact.input);
    assert!(!first.support.is_empty() && !first.basis.is_empty());
    assert!(matches!(first.method, Method::Rule { .. }));
    assert!(first.models.is_empty());
    assert!(
        first
            .alternatives
            .iter()
            .any(|a| a.target.listing == ListingId::new(21).ok() && !a.rejected_because.is_empty())
    );
    assert_eq!(resolver.resolve(&exact)?.outcome, first.outcome);

    let mut notation = request(2)?;
    notation.notation = Some(Notation::Percentage);
    assert_eq!(
        resolver.resolve(&notation)?.outcome,
        Outcome::Held(WorkItem {
            source: notation.source,
            series: Some(series),
            reason: Hold::Contradiction,
        }),
        "notation changes eligibility but never the event key"
    );

    for (line, mic) in [(3, "XOFF"), (4, "XXXX")] {
        let mut off = request(line)?;
        off.mic = Some(Mic::parse(mic)?);
        assert!(matches!(resolver.resolve(&off)?.outcome, Outcome::Linked(_, t)
                if t.instrument == target.instrument && t.listing.is_none()));
    }

    let mut unknown = request(5)?;
    unknown.instrument = Some(InstrumentCode::Isin(Isin::parse("QZ6629051745")?));
    let mut market = request(6)?;
    market.mic = Some(Mic::parse("ZXZZ")?);
    let mut currency = request(7)?;
    currency.currency = Some(Currency::parse("JPY")?);
    let mut book = request(8)?;
    book.key_rule = SeriesKeyRule::VenueBook;
    book.book = Some((SourceVenue::parse("venue")?, VenueBookId::parse("123")?));
    book.currency = None;
    for (row, reason) in [
        (unknown, Hold::NoCandidate),
        (market, Hold::NoCandidate),
        (currency, Hold::Contradiction),
        (book, Hold::Ambiguous),
    ] {
        let decision = resolver.resolve(&row)?;
        assert_eq!(decision.input, row.input);
        assert!(
            matches!(decision.outcome, Outcome::Held(work) if work.source == row.source
                && work.series.is_some() && work.reason == reason),
            "expected {reason:?} for {row:?}"
        );
        if reason == Hold::Ambiguous {
            assert_eq!(decision.alternatives.len(), 2);
        }
    }

    let mut missing = request(9)?;
    missing.instrument = None;
    assert_eq!(
        resolver.resolve(&missing)?.outcome,
        Outcome::Held(WorkItem {
            source: missing.source,
            series: None,
            reason: Hold::NoCandidate,
        })
    );

    let mut conflict = request(10)?;
    conflict.mic = Some(Mic::parse("ZXAB")?);
    let proposal = Proposal {
        target: Target {
            instrument: InstrumentId::new(11)?,
            listing: Some(ListingId::new(22)?),
        },
        model: Model {
            id: "example".into(),
            program_version: "1".into(),
            input_sha256: Sha256::from_bytes([7; 32]),
            raw_output: "22".into(),
        },
        confidence: Confidence::from_thousandths(1000),
    };
    conflict.proposal = Some(proposal.clone());
    let held = resolver.resolve(&conflict)?;
    assert!(
        matches!(held.outcome, Outcome::Held(work) if work.reason == Hold::Contradiction
        && work.series.is_some() && work.source == conflict.source),
        "a model contradicted the ISIN"
    );
    assert_eq!(held.input, conflict.input);
    assert_eq!(held.method, Method::Model(proposal.model));
    assert!(held.models.contains(&held.id));
    assert_eq!(held.confidence, proposal.confidence);
    assert!(
        held.alternatives
            .iter()
            .any(|a| a.target == proposal.target && a.score == proposal.confidence)
    );
    Ok(())
}
