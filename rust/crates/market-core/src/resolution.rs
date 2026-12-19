//! Feed identity and provenance. Names can supply evidence but cannot establish a link.

use crate::{
    Currency, FeedId, InstrumentCode, InstrumentId, Isin, ListingId, Mic, Notation, ResolutionId, SeriesId,
    SeriesKey, SeriesKeyRule, Sha256, SourceRecordId, SourceRow, SourceVenue, UtcNanos, VenueBookId,
};

#[cfg(feature = "testing")]
pub mod contract;

/// A row to resolve, with explicit effective and knowledge clocks.
#[derive(Debug, Clone)]
pub struct Request {
    /// Provisional identity even when the feed's key is incomplete.
    pub source: SourceRow,
    /// The retrieved feed row in the evidence store.
    pub input: SourceRecordId,
    /// Feed that published the row.
    pub feed: FeedId,
    /// A missing book never switches a book feed to a different rule.
    pub key_rule: SeriesKeyRule,
    /// Source venue and book id, when both are present.
    pub book: Option<(SourceVenue, VenueBookId)>,
    /// Identifier as reported, including its scheme.
    pub instrument: Option<InstrumentCode>,
    /// Reported market, independent of the source venue.
    pub mic: Option<Mic>,
    /// None for a feed without a currency field, or a blank one. A report priced in percent of
    /// nominal is keyed without a currency; any other row without one has no key.
    pub currency: Option<Currency>,
    /// Not part of the event key.
    pub notation: Option<Notation>,
    /// Effective trade date in days since 1970-01-01.
    pub trade_day: i32,
    /// Reference facts visible at this instant.
    pub known_at: UtcNanos,
    /// Optional advice, never permission to override an identifier.
    pub proposal: Option<Proposal>,
}

impl Request {
    /// The feed's own identity, independent of reference data.
    #[must_use]
    pub fn series_key(&self) -> Option<SeriesKey> {
        let feed = self.feed.clone();
        Some(match self.key_rule {
            SeriesKeyRule::VenueBook => {
                let (source_venue, book) = self.book.clone()?;
                SeriesKey::VenueBook {
                    feed,
                    source_venue,
                    book,
                }
            }
            SeriesKeyRule::InstrumentMicCurrency => SeriesKey::InstrumentMicCurrency {
                feed,
                instrument: self.instrument.clone()?,
                mic: self.mic.clone()?,
                currency: match &self.currency {
                    Some(currency) => Some(currency.clone()),
                    None if crate::series::currency_optional(self.notation) => None,
                    None => return None,
                },
            },
        })
    }
}

/// A listing on its instrument, or just the instrument for an off-venue report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    /// Holder of the identifier.
    pub instrument: InstrumentId,
    /// Absent for XOFF and XXXX.
    pub listing: Option<ListingId>,
}

/// Exact thousandths in the closed interval [0, 1], as stored by the reference schema.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Confidence(u16);

impl Confidence {
    /// Refuses scores above one.
    #[must_use]
    pub const fn from_thousandths(value: u16) -> Option<Self> {
        if value <= 1000 { Some(Self(value)) } else { None }
    }

    /// The stored score multiplied by 1000.
    #[must_use]
    pub const fn thousandths(self) -> u16 {
        self.0
    }
}

/// Reproducible model provenance, including unsuccessful proposals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    /// Model identifier and version.
    pub id: String,
    /// Prompt or program version.
    pub program_version: String,
    /// Digest of the exact input.
    pub input_sha256: Sha256,
    /// Unedited response.
    pub raw_output: String,
}

/// A suggestion to check against the dated reference facts.
#[derive(Debug, Clone)]
pub struct Proposal {
    /// Suggested instrument and line.
    pub target: Target,
    /// Provenance of this suggestion.
    pub model: Model,
    /// Score if supplied.
    pub confidence: Option<Confidence>,
}

/// How a decision was made. A model in its basis also affects publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Method {
    /// Deterministic rule.
    Rule {
        /// Stable rule name.
        name: String,
        /// Rule revision.
        version: String,
    },
    /// Decision or held proposal of a model.
    Model(Model),
    /// A person's decision.
    Manual {
        /// Reviewer identifier.
        decided_by: String,
    },
}

/// Why the row needs further work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    /// Missing identifier, market or admitted line.
    NoCandidate,
    /// More than one compatible line.
    Ambiguous,
    /// An identifier, reference fact or feed field conflicts.
    Contradiction,
}

/// An unresolved row remains identifiable and actionable even without a series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkItem {
    /// File and line to revisit.
    pub source: SourceRow,
    /// Provisional event identity when the feed key was complete.
    pub series: Option<SeriesId>,
    /// What prevented the link.
    pub reason: Hold,
}

/// A hold cannot carry a chosen instrument or line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// A supported association.
    Linked(SeriesId, Target),
    /// No association was made.
    Held(WorkItem),
}

/// A candidate considered but not selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alternative {
    /// Candidate identity.
    pub target: Target,
    /// Optional score for this candidate.
    pub score: Option<Confidence>,
    /// Why the resolver declined this candidate.
    pub rejected_because: String,
}

/// The recorded decision. The input itself is mandatory evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// Durable decision key.
    pub id: ResolutionId,
    /// When this decision was recorded.
    pub decided_at: UtcNanos,
    /// Recorded method.
    pub method: Method,
    /// Model decisions in the transitive basis, including this decision if made by a model.
    /// A nonempty list means the published method is model.
    pub models: Vec<ResolutionId>,
    /// Direct decisions relied upon.
    pub basis: Vec<ResolutionId>,
    /// Input source record.
    pub input: SourceRecordId,
    /// Reference records used to check the row.
    pub support: Vec<SourceRecordId>,
    /// Score, when the method gives one.
    pub confidence: Option<Confidence>,
    /// Rejected candidates, including conflicting proposals.
    pub alternatives: Vec<Alternative>,
    /// Association or pending work.
    pub outcome: Outcome,
}

/// Resolve one feed row. Keep the event id stable per complete key. Apply dated rules
/// first. Missing, ambiguous and contradictory matches create work. A conflicting
/// proposal stays held with its provenance. Record the decision and its effects together.
pub trait IdentifierResolver {
    /// Storage or input failure, distinct from a successful hold.
    type Error: std::error::Error;

    /// # Errors
    /// Returns an error when the decision could not be made or recorded.
    fn resolve(&mut self, row: &Request) -> Result<Decision, Self::Error>;
}

/// The class of instrument a naming service's answer describes, from the open list of
/// `ref.instrument_class`: only the classes a name lookup can tell apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstrumentClass {
    /// An equity share class.
    ShareClass,
    /// A debt issue or tranche.
    Debt,
    /// A unit or share class of a collective investment scheme.
    FundUnit,
    /// A referential instrument such as an index.
    Index,
    /// Anything else, or a class the answer does not settle.
    Other,
}

impl InstrumentClass {
    /// The class as `ref.instrument_class` names it.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::ShareClass => "share_class",
            Self::Debt => "debt",
            Self::FundUnit => "fund_unit",
            Self::Index => "index",
            Self::Other => "other",
        }
    }
}

/// What a naming service said about one ISIN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameAnswer {
    /// One name, and the class it describes.
    Named {
        /// The instrument's name.
        name: String,
        /// The class, `Other` where the answer does not settle it.
        class: InstrumentClass,
        /// Other names the answer gave, which the source's rule did not choose.
        passed_over: Vec<String>,
    },
    /// The service does not know the ISIN.
    Unknown,
    /// The service gave several different names; none is chosen.
    Conflicting(Vec<String>),
}

/// Evidence from a naming service. An unknown name still has a source record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameRecord {
    /// Provider code.
    pub source: String,
    /// Provider's key for the query.
    pub record_key: String,
    /// What the provider said.
    pub answer: NameAnswer,
    /// The provider's answer for this ISIN, as received, for the evidence store.
    pub content: Vec<u8>,
}

/// A naming service has no authority to assign an instrument or listing.
pub trait NamingSource {
    /// Transport, provider or response failure.
    type Error: std::error::Error;

    /// Look up an instrument name by exact ISIN.
    ///
    /// # Errors
    /// A failed lookup must remain distinguishable from a successful no-match.
    fn lookup(&mut self, isin: &Isin) -> Result<NameRecord, Self::Error>;

    /// Look up several ISINs in one request where the service takes several: one result per
    /// ISIN, in order. A service that takes one at a time keeps this default.
    ///
    /// # Errors
    /// The request as a whole failed; the inner errors are the ISINs whose own lookup failed.
    fn lookup_many(&mut self, isins: &[Isin]) -> Result<Vec<Result<NameRecord, Self::Error>>, Self::Error> {
        Ok(isins.iter().map(|isin| self.lookup(isin)).collect())
    }
}
