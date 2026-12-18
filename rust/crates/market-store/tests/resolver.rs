//! Exercise the public port under the writer grants, with the real guards.

mod common;

use std::error::Error;

use market_core::{
    Currency, IdScheme, InstrumentCode, Mic, Notation, ResolutionId, SeriesKeyRule, UtcNanos,
    resolution::{Hold, IdentifierResolver, Outcome, contract},
};
use market_store::{
    migrate,
    resolver::{ResolveError, RuleResolver},
};
use postgres::Transaction;

type Result = std::result::Result<(), Box<dyn Error>>;

#[test]
fn recorded_decisions() -> Result {
    let Some(mut client) = common::database()? else {
        return Ok(());
    };
    let mut tx = client.transaction()?;
    tx.batch_execute(include_str!("../../../../sql/reference_data.sql"))?;
    migrate(&mut tx)?;
    tx.batch_execute(include_str!("resolver.sql"))?;
    tx.batch_execute(
        "CREATE ROLE example_resolver NOLOGIN;
         GRANT markets_ingest, ref_writer TO example_resolver;
         SET LOCAL ROLE example_resolver",
    )?;
    contract::run(&mut RuleResolver(&mut tx))?;
    tx.batch_execute("SET CONSTRAINTS ALL IMMEDIATE; SET CONSTRAINTS ALL DEFERRED")?;
    for check in [
        "SELECT count(*) = 3 AND bool_and(valid = '[2024-10-04,2024-10-05)'::daterange) FROM ref.series_link",
        "SELECT count(*) = 7 AND count(series_id) = 6 FROM ingestion.unresolved_identifiers",
        "SELECT count(*) = 2 AND count(DISTINCT subject->>'event_series_id') = 1
           FROM ref.resolution WHERE subject->>'line' = '1'",
        "SELECT count(*) = 1 FROM ref.resolution r
          WHERE r.method = 'model' AND r.raw_output = '22' AND r.confidence = 1
            AND r.held_because = 'contradiction' AND r.subject->>'line' = '10'
            AND NOT EXISTS (SELECT FROM ref.series_link l WHERE l.series_id = (r.subject->>'series_id')::bigint)
            AND jsonb_array_length(ref.why(r.resolution_id)->'evidence') = 2
            AND jsonb_array_length(ref.why(r.resolution_id)->'alternatives') = 3",
    ] {
        assert!(tx.query_one(check, &[])?.try_get::<_, bool>(0)?, "{check}");
    }
    clocks_and_conventions(&mut tx)?;
    tx.batch_execute("SET CONSTRAINTS ALL IMMEDIATE; SET CONSTRAINTS ALL DEFERRED")?;

    // Fail the last write. Neither the decision nor its provisional key may escape.
    tx.batch_execute(
        "RESET ROLE;
         ALTER TABLE ingestion.unresolved_identifiers ADD CHECK (line <> 18);
         SET LOCAL ROLE example_resolver",
    )?;
    let mut row = contract::request(18)?;
    row.mic = Some(Mic::parse("ZXZX")?);
    assert!(matches!(RuleResolver(&mut tx).resolve(&row),
                     Err(ResolveError::Database(e)) if e.code() == Some(&postgres::error::SqlState::CHECK_VIOLATION)));
    assert!(
        tx.query_one(
            "SELECT NOT EXISTS (SELECT FROM ref.resolution WHERE subject->>'line' = '18')
            AND NOT EXISTS (SELECT FROM ref.event_series WHERE mic = 'ZXZX')
            AND NOT EXISTS (SELECT FROM ref.series WHERE mic = 'ZXZX')",
            &[],
        )?
        .try_get::<_, bool>(0)?
    );
    tx.rollback()?;
    Ok(())
}

fn clocks_and_conventions(tx: &mut Transaction<'_>) -> Result {
    let mut resolver = RuleResolver(tx);
    let mut row = contract::request(11)?;
    row.currency = Some(Currency::parse("GBX")?);
    row.notation = Some(Notation::Yield);
    let later = row.known_at;
    row.known_at = UtcNanos::from_nanos(1_705_276_800_000_000_000); // 2024-01-15
    let before = resolver.resolve(&row)?;
    assert!(matches!(before.outcome, Outcome::Held(w) if w.reason == Hold::Contradiction));
    row.known_at = later;
    let after = resolver.resolve(&row)?;
    assert!(matches!(after.outcome, Outcome::Linked(_, t) if t.listing.map(|l| l.get()) == Some(20)));
    assert!(after.basis.contains(&ResolutionId::new(2)?));

    let mut expired = contract::request(12)?;
    expired.trade_day = 20_089; // 2025-01-01, exclusive end
    assert!(matches!(resolver.resolve(&expired)?.outcome, Outcome::Held(w) if w.reason == Hold::NoCandidate));

    let mut upi = contract::request(13)?;
    upi.instrument = Some(InstrumentCode::parse(IdScheme::Upi, "QZ4417020139")?);
    assert!(matches!(resolver.resolve(&upi)?.outcome, Outcome::Held(w)
                     if w.series.is_some() && w.reason == Hold::NoCandidate));

    let mut missing = contract::request(14)?;
    missing.key_rule = SeriesKeyRule::VenueBook;
    assert!(matches!(resolver.resolve(&missing)?.outcome, Outcome::Held(w) if w.series.is_none()));
    assert!(
        tx.query_one(
            "SELECT resolved_ns IS NOT NULL FROM ingestion.unresolved_identifiers WHERE line = 11",
            &[],
        )?
        .try_get::<_, bool>(0)?
    );
    Ok(())
}
