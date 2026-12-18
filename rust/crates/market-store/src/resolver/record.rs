//! Persist a choice and all its evidence in the same savepoint as its effects.

use market_core::{
    IdScheme, Notation, ResolutionId, SeriesId, SourceRecordId, UtcNanos,
    resolution::{Alternative, Confidence, Decision, Hold, Method, Outcome, Request, WorkItem},
};
use postgres::Transaction;

use super::{Choice, Facts, ResolveError};

fn reason(hold: Hold) -> &'static str {
    match hold {
        Hold::NoCandidate => "no_candidate",
        Hold::Ambiguous => "ambiguous",
        Hold::Contradiction => "contradiction",
    }
}

fn score(value: Option<Confidence>) -> Option<i32> {
    value.map(|s| i32::from(s.thousandths()))
}

pub(super) fn write(
    tx: &mut Transaction<'_>,
    row: &Request,
    event: Option<SeriesId>,
    reference: Option<i64>,
    facts: Facts,
    choice: Choice,
) -> Result<Decision, ResolveError> {
    let source = row.source;
    let file = source.file_version.get();
    let line = i64::from(source.line.get());
    let series = event.map(SeriesId::get);
    let (id, decided_at, confidence) = insert_decision(tx, row, event, reference, &choice)?;
    let basis: Vec<_> = facts.basis.into_iter().collect();
    tx.execute(
        "INSERT INTO ref.resolution_basis (resolution_id, basis_id)
         SELECT $1::bigint, unnest($2::bigint[])",
        &[&id.get(), &basis],
    )?;
    tx.execute(
        "INSERT INTO ref.resolution_evidence (resolution_id, source_record_id, role)
         SELECT $1::bigint, $2::bigint, 'input'
         UNION SELECT $1, source_record_id, 'support' FROM ref.resolution_evidence
          WHERE resolution_id = ANY($3) AND source_record_id <> $2",
        &[&id.get(), &row.input.get(), &basis],
    )?;
    record_alternatives(tx, id, &choice.alternatives)?;
    let outcome =
        match choice.result {
            Ok(target) => {
                let (Some(event), Some(reference)) = (event, reference) else {
                    return Err(ResolveError::InvalidSource);
                };
                if facts.existing.is_none() {
                    tx.execute(
                    "INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                     VALUES ($1,$2,$3,daterange(date '1970-01-01' + $4::integer,
                                                date '1970-01-01' + $4::integer, '[]'),$5)",
                    &[&reference, &target.instrument.get(), &target.listing.map(|l| l.get()),
                      &row.trade_day, &id.get()],
                )?;
                }
                tx.execute(
                    "UPDATE ingestion.unresolved_identifiers SET resolved_ns = $3
                  WHERE file_version_id = $1 AND line = $2::bigint AND resolved_ns IS NULL",
                    &[&file, &line, &decided_at.nanos()],
                )?;
                Outcome::Linked(event, target)
            }
            Err(why) => {
                tx.execute(
                    "INSERT INTO ingestion.unresolved_identifiers (file_version_id, line, series_id, reason)
                 VALUES ($1,$2::bigint,$3,$4) ON CONFLICT (file_version_id,line) DO UPDATE
                    SET reason = excluded.reason, series_id = excluded.series_id, resolved_ns = NULL",
                    &[&file, &line, &series, &reason(why)],
                )?;
                Outcome::Held(WorkItem {
                    source,
                    series: event,
                    reason: why,
                })
            }
        };
    let parts = tx.query_one(
        "SELECT coalesce(ref.model_basis($1), '{}'),
                ARRAY(SELECT source_record_id FROM ref.resolution_evidence
                       WHERE resolution_id = $1 AND role = 'support' ORDER BY source_record_id)",
        &[&id.get()],
    )?;
    Ok(Decision {
        id,
        decided_at,
        method: choice.method,
        models: parts
            .try_get::<_, Vec<i64>>(0)?
            .into_iter()
            .map(ResolutionId::new)
            .collect::<Result<_, _>>()?,
        basis: basis
            .into_iter()
            .map(ResolutionId::new)
            .collect::<Result<_, _>>()?,
        input: row.input,
        support: parts
            .try_get::<_, Vec<i64>>(1)?
            .into_iter()
            .map(SourceRecordId::new)
            .collect::<Result<_, _>>()?,
        confidence,
        alternatives: choice.alternatives,
        outcome,
    })
}

fn insert_decision(
    tx: &mut Transaction<'_>,
    row: &Request,
    event: Option<SeriesId>,
    reference: Option<i64>,
    choice: &Choice,
) -> Result<(ResolutionId, UtcNanos, Option<Confidence>), ResolveError> {
    let file = row.source.file_version.get();
    let line = i64::from(row.source.line.get());
    let series = event.map(SeriesId::get);
    let scheme = row.instrument.as_ref().map(|code| match code.scheme() {
        IdScheme::Isin => "isin",
        IdScheme::Upi => "upi",
    });
    let (method, rule, version, model, reviewer) = match &choice.method {
        Method::Rule { name, version } => ("rule", Some(name), Some(version), None, None),
        Method::Model(model) => ("model", None, None, Some(model), None),
        Method::Manual { decided_by } => ("manual", None, None, None, Some(decided_by)),
    };
    let confidence = model.and_then(|_| row.proposal.as_ref()?.confidence);
    let held = choice.result.err().map(reason);
    let result = tx.query_one(
        "INSERT INTO ref.resolution
            (subject_kind, subject, method, rule_name, rule_version, model_id, program_version,
             input_sha256, raw_output, decided_by, confidence, outcome, held_because)
         VALUES ('series', jsonb_strip_nulls(jsonb_build_object(
            'feed', $1::text, 'file_version', $2::bigint, 'line', $3::bigint,
            'event_series_id', $4::bigint, 'series_id', $5::bigint,
            'trade_date', date '1970-01-01' + $6::integer, 'known_ns', $7::bigint,
            $8::text, $9::text, 'mic', $10::text, 'currency', $11::text, 'notation', $12::text,
            'instrument_id', $13::bigint, 'listing_id', $14::bigint)),
            $15,$16,$17,$18,$19,$20,$21,$22,$23::integer / 1000.0,
            CASE WHEN $24::text IS NULL THEN 'linked' ELSE 'held' END,$24)
         RETURNING resolution_id, (extract(epoch FROM decided_at) * 1000000)::bigint",
        &[
            &row.feed.as_str(),
            &file,
            &line,
            &series,
            &reference,
            &row.trade_day,
            &row.known_at.nanos(),
            &scheme.unwrap_or("instrument"),
            &row.instrument.as_ref().map(|c| c.as_str()),
            &row.mic.as_ref().map(|c| c.as_str()),
            &row.currency.as_ref().map(|c| c.as_str()),
            &row.notation.map(Notation::code),
            &choice.result.ok().map(|t| t.instrument.get()),
            &choice.result.ok().and_then(|t| t.listing).map(|id| id.get()),
            &method,
            &rule,
            &version,
            &model.map(|m| &m.id),
            &model.map(|m| &m.program_version),
            &model.map(|m| m.input_sha256.to_string()),
            &model.map(|m| &m.raw_output),
            &reviewer,
            &score(confidence),
            &held,
        ],
    )?;
    let id = ResolutionId::new(result.try_get(0)?)?;
    let decided_at = UtcNanos::from_micros(result.try_get(1)?).map_err(ResolveError::Time)?;
    Ok((id, decided_at, confidence))
}

fn record_alternatives(
    tx: &mut Transaction<'_>,
    id: ResolutionId,
    alternatives: &[Alternative],
) -> Result<(), ResolveError> {
    for (index, alternative) in alternatives.iter().enumerate() {
        let (kind, candidate) = match alternative.target.listing {
            Some(listing) => ("listing", listing.get()),
            None => ("instrument", alternative.target.instrument.get()),
        };
        let ordinal = i16::try_from(index)
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or(ResolveError::TooManyAlternatives)?;
        tx.execute(
            "INSERT INTO ref.resolution_alternative
                (resolution_id, ordinal, candidate_kind, candidate_id, score, rejected_because)
             VALUES ($1, $2, $3, $4, $5::integer / 1000.0, $6)",
            &[
                &id.get(),
                &ordinal,
                &kind,
                &candidate,
                &score(alternative.score),
                &alternative.rejected_because,
            ],
        )?;
    }
    Ok(())
}
