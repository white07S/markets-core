//! Rule-based resolution against the dated reference schema and the v2 event store.

mod record;

use std::collections::BTreeSet;
use std::fmt;

use market_core::{
    IdError, IdScheme, InstrumentCode, InstrumentId, ListingId, Notation, SeriesId, SeriesKey, TimeError,
    resolution::{Alternative, Decision, Hold, IdentifierResolver, Method, Request, Target},
};
use postgres::Transaction;

/// Resolve inside the caller's READ COMMITTED ingestion transaction. Each call
/// uses a savepoint. The final commit checks all deferred reference guards.
pub struct RuleResolver<'a, 'db>(pub &'a mut Transaction<'db>);

/// A recording failure, distinct from a decision to hold a row.
#[derive(Debug)]
pub enum ResolveError {
    /// PostgreSQL rejected an operation.
    Database(postgres::Error),
    /// An id read from storage is outside the domain.
    Id(IdError),
    /// An instant is outside the supported range.
    Time(TimeError),
    /// The file does not belong to this feed or the input is not a visible feed record.
    InvalidSource,
    /// Too many alternatives to record.
    TooManyAlternatives,
}

impl From<postgres::Error> for ResolveError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl From<IdError> for ResolveError {
    fn from(error: IdError) -> Self {
        Self::Id(error)
    }
}

impl fmt::Display for ResolveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(e) => write!(f, "recording resolution: {e}"),
            Self::Id(e) => e.fmt(f),
            Self::Time(e) => e.fmt(f),
            Self::InvalidSource => f.write_str("missing or inconsistent feed evidence"),
            Self::TooManyAlternatives => f.write_str("too many resolution alternatives"),
        }
    }
}

impl std::error::Error for ResolveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(e) => Some(e),
            Self::Id(e) => Some(e),
            Self::Time(e) => Some(e),
            Self::InvalidSource | Self::TooManyAlternatives => None,
        }
    }
}

struct Candidate {
    target: Target,
    exact: bool,
    converted: bool,
}

#[derive(Default)]
struct Facts {
    candidates: Vec<Candidate>,
    basis: BTreeSet<i64>,
    bad_notation: bool,
    notation_convention: bool,
    model_basis: bool,
    existing: Option<Target>,
}

struct Choice {
    method: Method,
    result: Result<Target, Hold>,
    alternatives: Vec<Alternative>,
}

impl Facts {
    fn choose(&self, row: &Request) -> Choice {
        let exact = self.candidates.iter().any(|c| c.exact);
        let mut eligible = self
            .candidates
            .iter()
            .filter(|c| if exact { c.exact } else { c.converted })
            .map(|c| c.target);
        let mut matches = eligible.clone();
        let mut result = match (matches.next(), matches.next()) {
            _ if self.bad_notation => Err(Hold::Contradiction),
            (None, _) if self.candidates.is_empty() => Err(Hold::NoCandidate),
            (None, _) => Err(Hold::Contradiction),
            _ if self.model_basis && (self.notation_convention || !exact) => Err(Hold::Contradiction),
            (Some(_), Some(_)) => Err(Hold::Ambiguous),
            (Some(target), None) if self.existing.is_some_and(|old| old != target) => {
                Err(Hold::Contradiction)
            }
            (Some(target), None) => Ok(target),
        };
        let mut method = Method::Rule {
            name: if matches!(row.mic.as_ref().map(|m| m.as_str()), Some("XOFF" | "XXXX")) {
                "series-off-venue"
            } else {
                "series-by-isin-mic-currency"
            }
            .into(),
            version: "1".into(),
        };
        let mut alternatives = Vec::new();
        if let Some(proposal) = &row.proposal
            && result != Ok(proposal.target)
        {
            // Even a high-scoring proposal cannot replace the deterministic answer.
            if !eligible.any(|target| target == proposal.target) {
                result = Err(Hold::Contradiction);
            }
            method = Method::Model(proposal.model.clone());
            alternatives.push(Alternative {
                target: proposal.target,
                score: proposal.confidence,
                rejected_because: "proposal lacks unique, consistent identifier support".into(),
            });
        }
        for c in &self.candidates {
            if result == Ok(c.target) || row.proposal.as_ref().is_some_and(|p| p.target == c.target) {
                continue;
            }
            alternatives.push(Alternative {
                target: c.target,
                score: None,
                rejected_because: if !c.exact && (exact || !c.converted) {
                    "currency differs"
                } else if self.bad_notation {
                    "notation conflicts with instrument class"
                } else if result == Err(Hold::Ambiguous) {
                    "multiple compatible lines"
                } else {
                    "conflicting evidence"
                }
                .into(),
            });
        }
        Choice {
            method,
            result,
            alternatives,
        }
    }
}

impl IdentifierResolver for RuleResolver<'_, '_> {
    type Error = ResolveError;

    fn resolve(&mut self, row: &Request) -> Result<Decision, ResolveError> {
        let mut tx = self.0.transaction()?;
        let at = row.known_at.nanos();
        if tx
            .query_opt(
                "SELECT FROM ingestion.file_versions f, ref.source_record r JOIN ref.source s USING (source)
              WHERE f.file_version_id = $1 AND f.feed_id = $2::text AND r.source_record_id = $3
                AND s.kind = 'feed' AND r.retrieved_at <= market.floor_micros($4)",
                &[
                    &row.source.file_version.get(),
                    &row.feed.as_str(),
                    &row.input.get(),
                    &at,
                ],
            )?
            .is_none()
        {
            return Err(ResolveError::InvalidSource);
        }
        let event = row
            .series_key()
            .map(|key| event_series(&mut tx, key))
            .transpose()?;
        let reference = match (event, &row.instrument, &row.mic) {
            (Some(_), Some(InstrumentCode::Isin(isin)), Some(mic)) => {
                Some(reference_series(&mut tx, row, isin.as_str(), mic.as_str())?)
            }
            _ => None,
        };
        let facts = match reference {
            Some(id) => read_facts(&mut tx, row, id)?,
            None => Facts::default(),
        };
        let choice = facts.choose(row);
        let decision = record::write(&mut tx, row, event, reference, facts, choice)?;
        tx.commit()?;
        Ok(decision)
    }
}

fn read_facts(tx: &mut Transaction<'_>, row: &Request, id: i64) -> Result<Facts, ResolveError> {
    let mut facts = Facts::default();
    tx.query_one(
        "SELECT ref.lock_for_check('resolver:' || $1::bigint::text)",
        &[&id],
    )?;
    for record in tx.query(
        include_str!("resolver/candidates.sql"),
        &[&id, &row.trade_day, &row.known_at.nanos()],
    )? {
        facts.basis.extend(record.try_get::<_, Vec<i64>>("basis")?);
        let Some(instrument) = record.try_get::<_, Option<i64>>("instrument_id")? else {
            continue;
        };
        facts.bad_notation = !record.try_get::<_, bool>("notation_ok")?;
        facts.notation_convention = record.try_get("notation_convention")?;
        let listing = record
            .try_get::<_, Option<i64>>("listing_id")?
            .map(ListingId::new)
            .transpose()?;
        if listing.is_some() || record.try_get("off_market")? {
            facts.candidates.push(Candidate {
                target: Target {
                    instrument: InstrumentId::new(instrument)?,
                    listing,
                },
                exact: record.try_get("exact_currency")?,
                converted: record.try_get("converted")?,
            });
        }
    }
    // Never replace a live link during ingestion. Corrections are explicit supersessions.
    if let Some(old) = tx.query_opt(
        "SELECT instrument_id, listing_id FROM ref.series_link
                  WHERE series_id = $1 AND valid @> (date '1970-01-01' + $2::integer) AND upper_inf(known)",
        &[&id, &row.trade_day],
    )? {
        facts.existing = Some(Target {
            instrument: InstrumentId::new(old.try_get(0)?)?,
            listing: old
                .try_get::<_, Option<i64>>(1)?
                .map(ListingId::new)
                .transpose()?,
        });
    }
    facts.model_basis = tx
        .query_one(
            "SELECT EXISTS (SELECT FROM unnest($1::bigint[]) b WHERE ref.published_method(b) = 'model')",
            &[&Vec::from_iter(facts.basis.iter().copied())],
        )?
        .try_get(0)?;
    Ok(facts)
}

// INSERT ... DO NOTHING followed by a fresh READ COMMITTED snapshot also sees
// the winner of a concurrent insertion, without updating an append-only anchor.
fn event_series(tx: &mut Transaction<'_>, key: SeriesKey) -> Result<SeriesId, ResolveError> {
    let feed = key.feed().as_str();
    let (venue, book, scheme, instrument, mic, currency) = match &key {
        SeriesKey::VenueBook {
            source_venue, book, ..
        } => (
            Some(source_venue.as_str()),
            Some(book.as_str()),
            None,
            None,
            None,
            None,
        ),
        SeriesKey::InstrumentMicCurrency {
            instrument,
            mic,
            currency,
            ..
        } => {
            let scheme = match instrument.scheme() {
                IdScheme::Isin => "isin",
                IdScheme::Upi => "upi",
            };
            (
                None,
                None,
                Some(scheme),
                Some(instrument.as_str()),
                Some(mic.as_str()),
                currency.as_ref().map(|currency| currency.as_str()),
            )
        }
    };
    let args: &[&(dyn postgres::types::ToSql + Sync)] =
        &[&feed, &venue, &book, &scheme, &instrument, &mic, &currency];
    tx.execute(
        "INSERT INTO ref.event_series (feed_id,source_venue,book_id,scheme,instrument,mic,currency)
         VALUES ($1::text,$2::text,$3::text,$4::text::market.id_scheme,$5::text,$6::text,$7::text)
         ON CONFLICT DO NOTHING",
        args,
    )?;
    let id = tx.query_one(
        "SELECT series_id FROM ref.event_series WHERE feed_id = $1::text AND
         ROW(source_venue,book_id,scheme,instrument,mic,currency) IS NOT DISTINCT FROM
         ROW($2::text,$3::text,$4::text::market.id_scheme,$5::text,$6::text,$7::text)",
        args,
    )?;
    Ok(SeriesId::new(id.try_get(0)?)?)
}

fn reference_series(
    tx: &mut Transaction<'_>,
    row: &Request,
    isin: &str,
    mic: &str,
) -> Result<i64, ResolveError> {
    let currency = row.currency.as_ref().map(|c| c.as_str());
    let notation = row.notation.map(Notation::code);
    let args: &[&(dyn postgres::types::ToSql + Sync)] =
        &[&row.feed.as_str(), &isin, &mic, &currency, &notation];
    tx.execute(
        "INSERT INTO ref.series (feed,isin,mic,currency,notation) VALUES ($1,$2,$3,$4,$5)
         ON CONFLICT DO NOTHING",
        args,
    )?;
    Ok(tx
        .query_one(
            "SELECT series_id FROM ref.series WHERE feed = $1 AND isin = $2 AND mic = $3
         AND currency IS NOT DISTINCT FROM $4 AND notation IS NOT DISTINCT FROM $5",
            args,
        )?
        .try_get(0)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use market_core::{
        Sha256,
        resolution::{Confidence, Model, Proposal, contract},
    };

    #[test]
    fn proposals_cannot_override_identifiers_or_settle_conventions() {
        let target = Target {
            instrument: InstrumentId::new(10).unwrap(),
            listing: Some(ListingId::new(20).unwrap()),
        };
        let mut row = contract::request(1).unwrap();
        let mut facts = Facts {
            candidates: vec![Candidate {
                target,
                exact: true,
                converted: false,
            }],
            ..Facts::default()
        };
        assert_eq!(facts.choose(&row).result, Ok(target));
        assert!(Confidence::from_thousandths(1001).is_none());
        let mut proposal = Proposal {
            target: Target {
                instrument: InstrumentId::new(11).unwrap(),
                ..target
            },
            confidence: Confidence::from_thousandths(999),
            model: Model {
                id: "example".into(),
                program_version: "1".into(),
                input_sha256: Sha256::from_bytes([1; 32]),
                raw_output: "11".into(),
            },
        };
        row.proposal = Some(proposal.clone());
        let conflict = facts.choose(&row);
        assert_eq!(conflict.result, Err(Hold::Contradiction));
        assert_eq!(conflict.alternatives.len(), 2);
        assert_eq!(conflict.alternatives[0].score, proposal.confidence);

        proposal.target = target;
        row.proposal = Some(proposal);
        let agreed = facts.choose(&row);
        assert_eq!(agreed.result, Ok(target));
        assert!(matches!(agreed.method, Method::Rule { .. }));

        facts.model_basis = true;
        facts.notation_convention = true;
        assert_eq!(facts.choose(&row).result, Err(Hold::Contradiction));
    }
}
