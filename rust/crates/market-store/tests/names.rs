//! Instrument names recorded with the resolution record, on a scratch store, under the ingestion
//! role: claims, every outcome of the rule `openfigi-isin-name`, and what a reader sees.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

mod common;

use std::error::Error;

use common::Scratch;
use market_core::{
    Isin,
    resolution::{InstrumentClass, NameAnswer, NameRecord},
};
use market_store::names::{self, Claim, Recorded};
use postgres::Client;

type Result<T = ()> = std::result::Result<T, Box<dyn Error>>;

// Made-up ISINs: QZ is a user-assigned country code no numbering agency allocates.
const NEW: &str = "QZ0000000017";
const HELD: &str = "QZ0000000025";
const UNKNOWN: &str = "QZ0000000033";
const CONFLICT: &str = "QZ0000000041";
const LOST: &str = "QZ0000000058";
const FAILED: &str = "QZ0000000066";
const BY_HAND: &str = "QZ0000000074";

fn check(client: &mut Client, sql: &str) -> Result {
    let ok: bool = client.query_one(sql, &[])?.try_get(0)?;
    assert!(ok, "{sql}");
    Ok(())
}

fn answer(isin: &str, answer: NameAnswer, content: &str) -> NameRecord {
    NameRecord {
        source: "openfigi".into(),
        record_key: format!("ID_ISIN:{isin}"),
        answer,
        content: content.as_bytes().to_vec(),
    }
}

fn named(isin: &str, name: &str, class: InstrumentClass) -> NameRecord {
    answer(
        isin,
        NameAnswer::Named {
            name: name.into(),
            class,
            passed_over: Vec::new(),
        },
        &format!(r#"{{"data":[{{"name":"{name}"}}]}}"#),
    )
}

/// Queues `isin` (due now) and claims it alone.
fn claim_one(admin: &mut Client, writer: &mut Client, isin: &str) -> Result<Claim> {
    admin.execute(
        "INSERT INTO ingestion.name_queue (isin) VALUES ($1)
         ON CONFLICT (isin) DO UPDATE SET next_attempt = now()",
        &[&isin],
    )?;
    let claim = names::claim(writer, 10)?.unwrap();
    assert_eq!(claim.isins, vec![Isin::parse(isin)?]);
    Ok(claim)
}

#[test]
fn names_are_recorded_with_their_decisions() -> Result {
    let Some(scratch) = Scratch::create("market_store_names_test")? else {
        return Ok(());
    };
    let mut admin = scratch.admin()?;
    let mut writer = scratch.writer()?;
    assert!(names::claim(&mut writer, 10)?.is_none(), "nothing queued");

    // An ISIN no instrument holds: a new instrument of the answer's class, with the ISIN and
    // the name, all citing one decision of the rule, whose evidence is the answer.
    let claim = claim_one(&mut admin, &mut writer, NEW)?;
    let isin = Isin::parse(NEW)?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &isin,
        &named(NEW, "EXAMPLE HOLDINGS NV", InstrumentClass::ShareClass),
    )?;
    assert!(
        matches!(recorded, Recorded::Named { created: true, .. }),
        "{recorded:?}"
    );
    for sql in [
        "SELECT count(*) = 1 AND bool_and(i.class = 'share_class' AND d.name = 'EXAMPLE HOLDINGS NV'
                AND r.method = 'rule' AND r.rule_name = 'openfigi-isin-name' AND r.rule_version = '2'
                AND r.outcome = 'linked' AND r.subject_kind = 'instrument'
                AND r.subject = '{\"isin\":\"QZ0000000017\",\"source\":\"openfigi\"}'
                AND id.resolution_id = r.resolution_id AND upper_inf(d.known) AND d.valid = '(,)')
           FROM ref.identifier id JOIN ref.instrument i USING (instrument_id)
           JOIN ref.instrument_detail d USING (instrument_id) JOIN ref.resolution r ON r.resolution_id = d.resolution_id
          WHERE id.scheme = 'isin' AND id.value = 'QZ0000000017'",
        "SELECT count(*) = 1 AND bool_and(e.role = 'input' AND s.source = 'openfigi'
                AND s.record_key = 'ID_ISIN:QZ0000000017'
                AND s.content = '{\"data\":[{\"name\":\"EXAMPLE HOLDINGS NV\"}]}'
                AND s.content_sha256 = encode(sha256(convert_to('{\"data\":[{\"name\":\"EXAMPLE HOLDINGS NV\"}]}', 'UTF8')), 'hex')
                AND s.retrieved_at <= r.decided_at)
           FROM ref.resolution r JOIN ref.resolution_evidence e USING (resolution_id)
           JOIN ref.source_record s USING (source_record_id)
          WHERE r.subject->>'isin' = 'QZ0000000017'",
        "SELECT next_attempt IS NULL FROM ingestion.name_queue WHERE isin = 'QZ0000000017'",
        "SELECT ref.why(resolution_id) IS NOT NULL FROM ref.resolution WHERE subject->>'isin' = 'QZ0000000017'",
    ] {
        check(&mut admin, sql)?;
    }

    // Named by now, it is finished at the next claim without being asked about.
    admin.execute(
        "UPDATE ingestion.name_queue SET next_attempt = now() WHERE isin = $1",
        &[&NEW],
    )?;
    assert_eq!(names::claim(&mut writer, 10)?.unwrap().isins, Vec::<Isin>::new());
    check(
        &mut admin,
        "SELECT next_attempt IS NULL FROM ingestion.name_queue WHERE isin = 'QZ0000000017'",
    )?;

    // An ISIN an instrument holds already, without a name: the name is attached to it, with the
    // ISIN's decision as the basis.
    let holder = hold_isin(&mut admin, HELD)?;
    let claim = claim_one(&mut admin, &mut writer, HELD)?;
    let isin = Isin::parse(HELD)?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &isin,
        &named(HELD, "EXAMPLE PLC", InstrumentClass::Debt),
    )?;
    assert!(
        matches!(recorded, Recorded::Named { instrument, created: false } if instrument.get() == holder),
        "{recorded:?}"
    );
    check(
        &mut admin,
        &format!(
            "SELECT count(*) = 1 AND bool_and(i.class = 'share_class' AND d.name = 'EXAMPLE PLC'
                    AND b.basis_id = id.resolution_id)
               FROM ref.instrument i JOIN ref.instrument_detail d USING (instrument_id)
               JOIN ref.identifier id USING (instrument_id)
               JOIN ref.resolution_basis b ON b.resolution_id = d.resolution_id
              WHERE i.instrument_id = {holder}"
        ),
    )?;

    // Named by a person after the claim: the answer is kept, nothing is decided.
    let by_hand = hold_isin(&mut admin, BY_HAND)?;
    let claim = claim_one(&mut admin, &mut writer, BY_HAND)?;
    name_by_hand(&mut admin, by_hand)?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &Isin::parse(BY_HAND)?,
        &named(BY_HAND, "OTHER", InstrumentClass::Other),
    )?;
    assert_eq!(recorded, Recorded::AlreadyNamed);
    for sql in [
        "SELECT count(*) = 1 FROM ref.source_record WHERE record_key = 'ID_ISIN:QZ0000000074'",
        "SELECT NOT EXISTS (SELECT FROM ref.resolution
                             WHERE rule_name = 'openfigi-isin-name' AND subject->>'isin' = 'QZ0000000074')",
        "SELECT next_attempt IS NULL FROM ingestion.name_queue WHERE isin = 'QZ0000000074'",
    ] {
        check(&mut admin, sql)?;
    }

    // Unknown: the answer is kept, nothing decided, asked again after a week.
    let claim = claim_one(&mut admin, &mut writer, UNKNOWN)?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &Isin::parse(UNKNOWN)?,
        &answer(
            UNKNOWN,
            NameAnswer::Unknown,
            r#"{"warning":"No identifier found."}"#,
        ),
    )?;
    assert_eq!(recorded, Recorded::Unknown);
    for sql in [
        "SELECT count(*) = 1 FROM ref.source_record WHERE record_key = 'ID_ISIN:QZ0000000033'",
        "SELECT NOT EXISTS (SELECT FROM ref.resolution WHERE subject->>'isin' = 'QZ0000000033')",
        "SELECT next_attempt > now() + interval '6 days' FROM ingestion.name_queue WHERE isin = 'QZ0000000033'",
    ] {
        check(&mut admin, sql)?;
    }

    // Different names: held as ambiguous, no name; a later single name supersedes the hold.
    let claim = claim_one(&mut admin, &mut writer, CONFLICT)?;
    let isin = Isin::parse(CONFLICT)?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &isin,
        &answer(
            CONFLICT,
            NameAnswer::Conflicting(vec!["A".into(), "B".into()]),
            r#"{"data":[{"name":"A"},{"name":"B"}]}"#,
        ),
    )?;
    assert_eq!(recorded, Recorded::Held);
    for sql in [
        "SELECT count(*) = 1 AND bool_and(outcome = 'held' AND held_because = 'ambiguous' AND supersedes IS NULL)
           FROM ref.resolution WHERE subject->>'isin' = 'QZ0000000041'",
        "SELECT NOT EXISTS (SELECT FROM ref.identifier WHERE value = 'QZ0000000041')",
        "SELECT next_attempt > now() + interval '6 days' FROM ingestion.name_queue WHERE isin = 'QZ0000000041'",
    ] {
        check(&mut admin, sql)?;
    }
    // The source then chooses one of its names (version 2 of the rule): it is recorded, the
    // other named in the decision's reason, and the hold is superseded.
    let claim = claim_one(&mut admin, &mut writer, CONFLICT)?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &isin,
        &answer(
            CONFLICT,
            NameAnswer::Named {
                name: "A".into(),
                class: InstrumentClass::FundUnit,
                passed_over: vec!["B".into()],
            },
            r#"{"data":[{"name":"A","exchCode":"LN"},{"name":"B"}]}"#,
        ),
    )?;
    assert!(
        matches!(recorded, Recorded::Named { created: true, .. }),
        "{recorded:?}"
    );
    check(
        &mut admin,
        "SELECT l.supersedes = h.resolution_id AND l.outcome = 'linked' AND l.rule_version = '2'
                AND l.reason LIKE '%chosen by the listing order over \"B\"'
           FROM ref.resolution h, ref.resolution l
          WHERE h.subject->>'isin' = 'QZ0000000041' AND h.outcome = 'held'
            AND l.subject->>'isin' = 'QZ0000000041' AND l.outcome = 'linked'",
    )?;

    // A claim that lapsed and was taken again: the late answer writes nothing.
    let claim = claim_one(&mut admin, &mut writer, LOST)?;
    admin.execute(
        "UPDATE ingestion.name_queue SET next_attempt = now() + interval '1 minute' WHERE isin = $1",
        &[&LOST],
    )?;
    let recorded = names::record(
        &mut writer,
        &claim,
        &Isin::parse(LOST)?,
        &named(LOST, "LATE", InstrumentClass::Other),
    )?;
    assert_eq!(recorded, Recorded::Lost);
    check(
        &mut admin,
        "SELECT NOT EXISTS (SELECT FROM ref.source_record WHERE record_key = 'ID_ISIN:QZ0000000058')",
    )?;

    // A lookup the source failed: asked again in an hour.
    let claim = claim_one(&mut admin, &mut writer, FAILED)?;
    names::failed(&mut writer, &claim, &Isin::parse(FAILED)?)?;
    check(
        &mut admin,
        "SELECT next_attempt BETWEEN now() + interval '59 minutes' AND now() + interval '61 minutes'
           FROM ingestion.name_queue WHERE isin = 'QZ0000000066'",
    )?;
    assert!(names::due(&mut writer)? >= 0);

    // A reader of the store sees the names, as of a day and a moment of belief.
    admin.batch_execute("SET ROLE markets_read")?;
    check(
        &mut admin,
        "SELECT array_agg(isin || '=' || name ORDER BY isin)
                = '{QZ0000000017=EXAMPLE HOLDINGS NV,QZ0000000025=EXAMPLE PLC,QZ0000000041=A,QZ0000000074=BY HAND}'
           FROM ref.isin_names_as_of(current_date, now())",
    )?;
    check(
        &mut admin,
        "SELECT NOT EXISTS (SELECT FROM ref.isin_names_as_of(current_date, timestamptz '2000-01-01'))",
    )?;
    admin.batch_execute("RESET ROLE")?;
    Ok(())
}

/// An instrument holding `isin`, decided by a person, without a name; its id.
fn hold_isin(admin: &mut Client, isin: &str) -> Result<i64> {
    admin.batch_execute(&format!(
        "INSERT INTO ref.source (source, kind, name) VALUES ('nna', 'registry', 'A numbering agency')
         ON CONFLICT (source) DO NOTHING;
         DO $$
         DECLARE rec bigint; dec bigint; ins bigint;
         BEGIN
             INSERT INTO ref.source_record (source, record_key, retrieved_at)
                 VALUES ('nna', '{isin}', now()) RETURNING source_record_id INTO rec;
             INSERT INTO ref.resolution (subject_kind, subject, method, decided_by, outcome)
                 VALUES ('instrument', jsonb_build_object('isin', '{isin}'), 'manual', 'a reviewer', 'linked')
                 RETURNING resolution_id INTO dec;
             INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (dec, rec);
             INSERT INTO ref.instrument (class) VALUES ('share_class') RETURNING instrument_id INTO ins;
             INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id)
                 VALUES ('isin', '{isin}', ins, dec);
         END $$;"
    ))?;
    Ok(admin
        .query_one(
            "SELECT instrument_id FROM ref.identifier WHERE scheme = 'isin' AND value = $1",
            &[&isin],
        )?
        .try_get(0)?)
}

/// A name for `instrument`, decided by a person.
fn name_by_hand(admin: &mut Client, instrument: i64) -> Result {
    admin.batch_execute(&format!(
        "DO $$
         DECLARE rec bigint; dec bigint;
         BEGIN
             INSERT INTO ref.source_record (source, record_key, retrieved_at)
                 VALUES ('nna', 'name:{instrument}', now()) RETURNING source_record_id INTO rec;
             INSERT INTO ref.resolution (subject_kind, subject, method, decided_by, outcome)
                 VALUES ('instrument', jsonb_build_object('instrument_id', {instrument}), 'manual', 'a reviewer', 'linked')
                 RETURNING resolution_id INTO dec;
             INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (dec, rec);
             INSERT INTO ref.instrument_detail (instrument_id, name, resolution_id) VALUES ({instrument}, 'BY HAND', dec);
         END $$;"
    ))?;
    Ok(())
}
