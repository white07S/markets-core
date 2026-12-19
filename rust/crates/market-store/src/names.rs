//! Instrument names from a naming source, recorded in the reference data with their evidence.
//!
//! ```text
//! ledger ─▶ ingestion.name_queue ─▶ claim(n) ─▶ naming source ─▶ record(answer) / failed
//!                                                                  └─▶ ref: source record,
//!                                                                      decision, instrument,
//!                                                                      ISIN, name
//! ```
//!
//! **Claims.** [`claim`] reserves up to `n` due ISINs for one minute, without holding a lock
//! over the request; each answer is recorded only while its claim still stands, so an answer
//! that comes back after another claim took the ISIN is dropped ([`Recorded::Lost`]). An ISIN
//! that another source has named meanwhile is finished at claim time, without a request.
//!
//! **The rule `openfigi-isin-name`, version 2.** Every answer is a `ref.source_record` (kept even
//! when it names nothing), retrieved at the start of the transaction that records it. Then:
//! - a name, for an ISIN no instrument holds: a decision (`linked`) creates an instrument of the
//!   class the answer gives, the ISIN on it and the name, each citing the decision;
//! - a name, for an ISIN one instrument holds: the decision attaches the name to it, with the
//!   ISIN's decision as its basis; if the instrument has a name already, nothing is decided;
//! - a name, for an ISIN several instruments have held: a decision `held` as `ambiguous`, with
//!   the instruments as alternatives;
//! - a name chosen among several by the source's rule (OpenFIGI's: the ISIN's home market, then
//!   London, then the first listing): as one name, the others named in the decision's reason;
//! - several different names, none chosen: a decision `held` as `ambiguous`;
//! - no name (the source does not know the ISIN): no decision; asked again after a week.
//!
//! A held ISIN is asked again after a week too. A later decision of the rule for the same ISIN
//! supersedes its last one. Names are never used to join records (docs/REFERENCE_DATA.md,
//! section 7, rule 7).

use std::fmt;
use std::time::SystemTime;

use market_core::{
    CodeError, IdError, InstrumentId, Isin,
    resolution::{NameAnswer, NameRecord},
};
use postgres::{Client, Transaction};

/// The rule's name and version, as recorded on its decisions.
pub const RULE: (&str, &str) = ("openfigi-isin-name", "2");

/// What could not be done; the claim then lapses and the ISINs are asked again.
#[derive(Debug)]
pub enum NamesError {
    /// PostgreSQL refused an operation (the reference schema's guards included) or the
    /// connection failed.
    Database(postgres::Error),
    /// The store holds an id outside the domain.
    Id(IdError),
    /// The queue holds a code that is not an ISIN.
    Code(CodeError),
}

impl From<postgres::Error> for NamesError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl From<IdError> for NamesError {
    fn from(error: IdError) -> Self {
        Self::Id(error)
    }
}

impl fmt::Display for NamesError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "recording a name: {error}"),
            Self::Id(error) => write!(f, "recording a name: {error}"),
            Self::Code(error) => write!(f, "a queued ISIN: {error}"),
        }
    }
}

impl std::error::Error for NamesError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Id(error) => Some(error),
            Self::Code(error) => Some(error),
        }
    }
}

/// ISINs reserved for one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claim {
    /// The ISINs to ask about, in queue order.
    pub isins: Vec<Isin>,
    /// Identifies the claim: the moment it lapses.
    until: SystemTime,
}

/// What [`record`] did with an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The name is recorded on this instrument, `created` with the ISIN by this decision.
    Named {
        /// The instrument named.
        instrument: InstrumentId,
        /// Whether the decision created it.
        created: bool,
    },
    /// The instrument holding the ISIN has a name already; nothing was decided.
    AlreadyNamed,
    /// The source does not know the ISIN; asked again after a week.
    Unknown,
    /// Held (several names, or several instruments); asked again after a week.
    Held,
    /// The claim lapsed and the ISIN was claimed again; nothing was written.
    Lost,
}

/// Reserves up to `size` due ISINs, oldest first, finishing on the way those another source has
/// named. `None` when none is due.
///
/// # Errors
/// [`NamesError`] when the store refuses or holds something outside the domain.
pub fn claim(client: &mut Client, size: usize) -> Result<Option<Claim>, NamesError> {
    let size = i64::try_from(size).unwrap_or(i64::MAX);
    let mut tx = client.transaction()?;
    let rows = tx.query(
        "WITH due AS (
             SELECT isin FROM ingestion.name_queue WHERE next_attempt <= now()
              ORDER BY next_attempt, isin LIMIT $1 FOR UPDATE SKIP LOCKED
         )
         UPDATE ingestion.name_queue q SET next_attempt = statement_timestamp() + interval '1 minute'
           FROM due WHERE q.isin = due.isin
         RETURNING q.isin, q.next_attempt",
        &[&size],
    )?;
    let Some(until) = rows
        .first()
        .map(|row| row.try_get::<_, SystemTime>(1))
        .transpose()?
    else {
        return Ok(None);
    };
    let claimed: Vec<String> = rows.iter().map(|row| row.try_get(0)).collect::<Result<_, _>>()?;
    let finished: Vec<String> = tx
        .query(
            "UPDATE ingestion.name_queue q SET next_attempt = NULL
              WHERE q.isin = ANY($1::text[]) AND q.next_attempt = $2
                AND EXISTS (SELECT FROM ref.identifier i JOIN ref.instrument_detail d USING (instrument_id)
                             WHERE i.scheme = 'isin' AND i.scope = '' AND i.value = q.isin
                               AND upper_inf(i.known) AND upper_inf(d.known))
              RETURNING q.isin",
            &[&claimed, &until],
        )?
        .iter()
        .map(|row| row.try_get(0))
        .collect::<Result<_, _>>()?;
    tx.commit()?;
    let mut isins = Vec::new();
    for isin in claimed.iter().filter(|isin| !finished.contains(isin)) {
        isins.push(Isin::parse(isin).map_err(NamesError::Code)?);
    }
    Ok(Some(Claim { isins, until }))
}

/// Records the answer for `isin` of `claim`, in one transaction, as the module describes.
///
/// # Errors
/// [`NamesError`] when the store refuses (a guard of the reference schema included); nothing
/// is then written and the ISIN is asked again once the claim lapses.
pub fn record(
    client: &mut Client,
    claim: &Claim,
    isin: &Isin,
    answer: &NameRecord,
) -> Result<Recorded, NamesError> {
    let mut tx = client.transaction()?;
    // The lock the reference schema's own check takes for this ISIN's assignments, so the
    // holder read below cannot change before this commits.
    tx.execute(
        "SELECT ref.lock_for_check('ref.isin:' || $1::text)",
        &[&isin.as_str()],
    )?;
    if !owns(&mut tx, claim, isin)? {
        return Ok(Recorded::Lost);
    }
    let evidence: i64 = tx
        .query_one(
            "INSERT INTO ref.source_record (source, record_key, retrieved_at, content_sha256, content)
             VALUES ($1, $2, now(), encode(sha256($3), 'hex'), convert_from($3, 'UTF8')::jsonb)
             RETURNING source_record_id",
            &[&answer.source, &answer.record_key, &answer.content],
        )?
        .try_get(0)?;
    let outcome = match &answer.answer {
        NameAnswer::Unknown => Recorded::Unknown,
        NameAnswer::Conflicting(names) => {
            let reason = format!("the source gives {} different names", names.len());
            Decision {
                isin,
                answer,
                evidence,
                held: true,
                reason: &reason,
                basis: &[],
                alternatives: &[],
            }
            .write(&mut tx)?;
            Recorded::Held
        }
        NameAnswer::Named {
            name,
            class,
            passed_over,
        } => {
            // Version 2 of the rule takes a name the source chose among several; the others are
            // kept in the decision's words, as the answer keeps them in the evidence.
            let also = if passed_over.is_empty() {
                String::new()
            } else {
                format!(
                    "; chosen by the listing order over {}",
                    passed_over
                        .iter()
                        .map(|other| format!("{other:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            let holders = tx.query(
                "SELECT instrument_id, array_agg(DISTINCT resolution_id ORDER BY resolution_id)
                   FROM ref.identifier
                  WHERE scheme = 'isin' AND scope = '' AND value = $1 AND upper_inf(known)
                  GROUP BY instrument_id ORDER BY instrument_id",
                &[&isin.as_str()],
            )?;
            match holders.as_slice() {
                [] => {
                    let reason = format!(
                        "no instrument held the ISIN: a new instrument, with the ISIN and the name{also}"
                    );
                    let decision = Decision {
                        isin,
                        answer,
                        evidence,
                        held: false,
                        reason: &reason,
                        basis: &[],
                        alternatives: &[],
                    }
                    .write(&mut tx)?;
                    let instrument: i64 = tx
                        .query_one(
                            "INSERT INTO ref.instrument (class) VALUES ($1) RETURNING instrument_id",
                            &[&class.code()],
                        )?
                        .try_get(0)?;
                    tx.execute(
                        "INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id)
                         VALUES ('isin', $1, $2, $3)",
                        &[&isin.as_str(), &instrument, &decision],
                    )?;
                    name_it(&mut tx, instrument, name, decision)?;
                    Recorded::Named {
                        instrument: InstrumentId::new(instrument)?,
                        created: true,
                    }
                }
                [holder] => {
                    let instrument: i64 = holder.try_get(0)?;
                    let named: bool = tx
                        .query_one(
                            "SELECT EXISTS (SELECT FROM ref.instrument_detail
                                             WHERE instrument_id = $1 AND upper_inf(known))",
                            &[&instrument],
                        )?
                        .try_get(0)?;
                    if named {
                        Recorded::AlreadyNamed
                    } else {
                        let basis: Vec<i64> = holder.try_get(1)?;
                        let reason =
                            format!("instrument {instrument} holds the ISIN: the name attached{also}");
                        let decision = Decision {
                            isin,
                            answer,
                            evidence,
                            held: false,
                            reason: &reason,
                            basis: &basis,
                            alternatives: &[],
                        }
                        .write(&mut tx)?;
                        name_it(&mut tx, instrument, name, decision)?;
                        Recorded::Named {
                            instrument: InstrumentId::new(instrument)?,
                            created: false,
                        }
                    }
                }
                several => {
                    let instruments: Vec<i64> = several
                        .iter()
                        .map(|row| row.try_get(0))
                        .collect::<Result<_, _>>()?;
                    let reason = format!(
                        "{} instruments hold the ISIN over different periods",
                        instruments.len()
                    );
                    Decision {
                        isin,
                        answer,
                        evidence,
                        held: true,
                        reason: &reason,
                        basis: &[],
                        alternatives: &instruments,
                    }
                    .write(&mut tx)?;
                    Recorded::Held
                }
            }
        }
    };
    tx.execute(
        "UPDATE ingestion.name_queue SET next_attempt = CASE WHEN $2 THEN NULL ELSE now() + interval '7 days' END
          WHERE isin = $1",
        &[
            &isin.as_str(),
            &matches!(outcome, Recorded::Named { .. } | Recorded::AlreadyNamed),
        ],
    )?;
    tx.commit()?;
    Ok(outcome)
}

/// The source failed the lookup of `isin` itself (a job error, a malformed answer): asked again
/// in an hour, if the claim still stands.
///
/// # Errors
/// [`NamesError`] when the store refuses; the claim then lapses after its minute.
pub fn failed(client: &mut Client, claim: &Claim, isin: &Isin) -> Result<(), NamesError> {
    client.execute(
        "UPDATE ingestion.name_queue SET next_attempt = now() + interval '1 hour'
          WHERE isin = $1 AND next_attempt = $2",
        &[&isin.as_str(), &claim.until],
    )?;
    Ok(())
}

/// How many ISINs are due now, for the log.
///
/// # Errors
/// [`NamesError`] when the store refuses.
pub fn due(client: &mut Client) -> Result<i64, NamesError> {
    Ok(client
        .query_one(
            "SELECT count(*) FROM ingestion.name_queue WHERE next_attempt <= now()",
            &[],
        )?
        .try_get(0)?)
}

fn owns(tx: &mut Transaction<'_>, claim: &Claim, isin: &Isin) -> Result<bool, NamesError> {
    Ok(tx
        .query_opt(
            "SELECT FROM ingestion.name_queue WHERE isin = $1 AND next_attempt = $2 FOR UPDATE",
            &[&isin.as_str(), &claim.until],
        )?
        .is_some())
}

/// A decision of the rule about to be written.
struct Decision<'a> {
    isin: &'a Isin,
    answer: &'a NameRecord,
    /// The source record of the answer.
    evidence: i64,
    /// `held` as `ambiguous`, or `linked`.
    held: bool,
    reason: &'a str,
    /// Decisions relied on: the ISIN's, for a name attached to the instrument holding it.
    basis: &'a [i64],
    /// Instruments considered and not chosen.
    alternatives: &'a [i64],
}

impl Decision<'_> {
    /// Writes the decision with its evidence, basis and alternatives. It supersedes the rule's
    /// last decision for the ISIN when that one was held: a link is never replaced here.
    fn write(&self, tx: &mut Transaction<'_>) -> Result<i64, NamesError> {
        let supersedes: Option<i64> = tx
            .query_opt(
                "SELECT r.resolution_id FROM ref.resolution r
                  WHERE r.rule_name = $1 AND r.subject->>'isin' = $2 AND r.outcome = 'held'
                    AND NOT EXISTS (SELECT FROM ref.resolution s WHERE s.supersedes = r.resolution_id)
                  ORDER BY r.resolution_id DESC LIMIT 1",
                &[&RULE.0, &self.isin.as_str()],
            )?
            .map(|row| row.try_get(0))
            .transpose()?;
        let id: i64 = tx
            .query_one(
                "INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome,
                                             held_because, reason, supersedes)
                 VALUES ('instrument', jsonb_build_object('isin', $1::text, 'source', $2::text), 'rule', $3, $4,
                         CASE WHEN $5 THEN 'held' ELSE 'linked' END, CASE WHEN $5 THEN 'ambiguous' END, $6, $7)
                 RETURNING resolution_id",
                &[
                    &self.isin.as_str(),
                    &self.answer.source,
                    &RULE.0,
                    &RULE.1,
                    &self.held,
                    &self.reason,
                    &supersedes,
                ],
            )?
            .try_get(0)?;
        tx.execute(
            "INSERT INTO ref.resolution_evidence (resolution_id, source_record_id, role) VALUES ($1, $2, 'input')",
            &[&id, &self.evidence],
        )?;
        tx.execute(
            "INSERT INTO ref.resolution_basis (resolution_id, basis_id) SELECT $1::bigint, unnest($2::bigint[])",
            &[&id, &self.basis],
        )?;
        tx.execute(
            "INSERT INTO ref.resolution_alternative (resolution_id, ordinal, candidate_kind, candidate_id, rejected_because)
             SELECT $1::bigint, ordinal, 'instrument', candidate, 'holds the ISIN over another period'
               FROM unnest($2::bigint[]) WITH ORDINALITY AS a(candidate, ordinal)",
            &[&id, &self.alternatives],
        )?;
        Ok(id)
    }
}

fn name_it(tx: &mut Transaction<'_>, instrument: i64, name: &str, decision: i64) -> Result<(), NamesError> {
    tx.execute(
        "INSERT INTO ref.instrument_detail (instrument_id, name, resolution_id) VALUES ($1, $2, $3)",
        &[&instrument, &name, &decision],
    )?;
    Ok(())
}
