//! Point-in-time knowledge: which file versions count in an answer given as of a batch and a
//! knowledge cutoff, and the statuses the trade reports they hold resolve to.
//!
//! An answer has two clocks (see `docs/DESIGN.md`, sections 3 and 8):
//!
//! - **the system's**: a [`Revision`], the batches committed up to a head and the reviews of
//!   replaced files recorded by then. Pinning it makes an answer reproducible.
//! - **the market's**: the knowledge cutoff, an instant. A row counts only when its file version
//!   was available (`available_at`) by then, so a decision at time t never sees a row it could
//!   not have used. Corrections are resolved over the rows that count, so a cancellation
//!   published after the cutoff does not withdraw a trade before it.
//!
//! **Versions.** One version of a logical file counts at a time, as the projector keeps it: the
//! first version committed counts; a later one is held until a review names it the replacement
//! of another, which it then withdraws. Here the reviews that count link versions into chains,
//! and each chain counts its last version available by the cutoff ([`counted`]): before a
//! replacement was available, the version it replaces is what could be used. With no cutoff
//! this is the projector's rule, so its serving tables equal an answer computed here.
//!
//! **Estimates.** An availability estimated by a rule (`dmd-minute-plus-delay`) is when the file
//! should have been listed; a later listing cannot be excluded. [`Estimates`] says whether a
//! cutoff admits such a row by its estimate or only rows whose availability was observed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use market_core::{AvailableAt, BatchId, FeedId, FileVersionId, SeriesId, TradeEvent, UtcNanos};

use crate::lifecycle::{self, TradeStatus};

/// How a knowledge cutoff treats an availability estimated by a rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Estimates {
    /// The estimate counts as the availability: the row is admitted when the estimate is not
    /// after the cutoff. The estimate may be early.
    Admit,
    /// Only an observed availability admits a row: rows whose availability is estimated are
    /// left out at any cutoff.
    Exclude,
}

/// A knowledge cutoff: the instant, inclusive, and how estimates count.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cutoff {
    /// Rows available at this instant or before count.
    pub at: UtcNanos,
    /// How an estimated availability counts.
    pub estimates: Estimates,
}

/// What an answer may know of the market.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Knowledge {
    /// Every row committed, whenever it became available.
    Latest,
    /// Only rows available by the cutoff.
    Cutoff(Cutoff),
}

impl Knowledge {
    /// Whether a row of a file version available at `available` counts.
    #[must_use]
    pub const fn admits(&self, available: AvailableAt) -> bool {
        match self {
            Self::Latest => true,
            Self::Cutoff(cutoff) => {
                available.at.nanos() <= cutoff.at.nanos()
                    && match cutoff.estimates {
                        Estimates::Admit => true,
                        Estimates::Exclude => !available.is_estimate(),
                    }
            }
        }
    }

    /// Whether every one of a set of file versions counts, given the latest of their
    /// availabilities and whether any of them is estimated; `None` for an empty set.
    #[must_use]
    pub const fn admits_all(&self, latest: Option<UtcNanos>, any_estimated: bool) -> bool {
        match (self, latest) {
            (Self::Latest, _) | (Self::Cutoff(_), None) => true,
            (Self::Cutoff(cutoff), Some(latest)) => {
                latest.nanos() <= cutoff.at.nanos()
                    && match cutoff.estimates {
                        Estimates::Admit => true,
                        Estimates::Exclude => !any_estimated,
                    }
            }
        }
    }
}

/// The state an answer is as of: the batches committed up to `batch`, and the first `reviews`
/// reviews recorded. A review recorded while the ingestion head is at a batch counts from that
/// batch, so the batch alone does not fix which reviews an answer saw; the pair does, forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Revision {
    /// The last batch included.
    pub batch: BatchId,
    /// How many reviews were recorded, in the order they committed.
    pub reviews: u64,
}

/// A review: `replacement` replaces `previous`, two versions of one logical file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Review {
    /// The version replaced.
    pub previous: FileVersionId,
    /// The version that replaces it.
    pub replacement: FileVersionId,
    /// The batch from which the review counts; `None` when it counts from the start.
    pub effective: Option<BatchId>,
    /// Its place in the order reviews were recorded, from 1.
    pub sequence: u64,
}

impl Review {
    /// Whether the review counts as of `revision`: it was recorded by then and counts from a
    /// batch it includes.
    #[must_use]
    pub const fn counts_at(&self, revision: Revision) -> bool {
        let from_batch = match self.effective {
            Some(effective) => effective.get() <= revision.batch.get(),
            None => true,
        };
        from_batch && self.sequence <= revision.reviews
    }
}

/// What decides whether a file version counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRecord {
    /// The version.
    pub id: FileVersionId,
    /// When it became available.
    pub available: AvailableAt,
    /// Whether it has a batch and no other version of its logical file was committed in an
    /// earlier one.
    pub first_of_file: bool,
    /// The review naming it the replacement of another version, if any.
    pub replaces: Option<Review>,
    /// The review naming another version its replacement, if any.
    pub replaced_by: Option<Review>,
}

/// A version a replacement chain needs was not given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MissingVersion(pub FileVersionId);

impl fmt::Display for MissingVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "file version {} of a replacement chain was not read",
            self.0.get()
        )
    }
}

impl std::error::Error for MissingVersion {}

/// The versions among `versions` whose rows count as of `revision` under `knowledge`, with
/// their availability.
///
/// The reviews that count at `revision` link the versions of a logical file into chains, each
/// starting at a version no counted review replaces. Only a chain that starts at the first
/// version of its file counts, and it counts one version at most: its last that was available.
/// A chain starting anywhere else holds versions not yet reviewed into the file's chain, so
/// none of them counts, and two versions of one file never count at once, whatever order the
/// reviews were recorded in. Before a replacement was available, the version it replaces is
/// what could be used; and a version left out (an estimate excluded) is passed over. The store
/// keeps one chain per logical file from its first version (store migration 6), so with
/// [`Knowledge::Latest`] this is the projector's rule.
///
/// `versions` must hold every version of the chains of the ones asked about.
///
/// # Errors
/// [`MissingVersion`] when a chain leads to a version not given.
pub fn counted(
    versions: &[VersionRecord],
    revision: Revision,
    knowledge: &Knowledge,
) -> Result<BTreeMap<FileVersionId, AvailableAt>, MissingVersion> {
    let by_id: BTreeMap<FileVersionId, &VersionRecord> =
        versions.iter().map(|version| (version.id, version)).collect();
    let counts = |review: &Option<Review>| review.filter(|review| review.counts_at(revision));
    let mut counted = BTreeMap::new();
    for start in versions {
        if !start.first_of_file || counts(&start.replaces).is_some() {
            continue;
        }
        let mut chosen = None;
        let mut visited = BTreeSet::new();
        let mut current = Some(*start);
        while let Some(version) = current {
            if !visited.insert(version.id) {
                break;
            }
            if knowledge.admits(version.available) {
                chosen = Some(version);
            }
            current = match counts(&version.replaced_by) {
                Some(review) => Some(
                    **by_id
                        .get(&review.replacement)
                        .ok_or(MissingVersion(review.replacement))?,
                ),
                None => None,
            };
        }
        if let Some(version) = chosen {
            counted.insert(version.id, version.available);
        }
    }
    Ok(counted)
}

/// An event as recorded: its series and the batch that committed it.
#[derive(Debug, Clone, PartialEq)]
pub struct Recorded<E> {
    /// The event.
    pub event: E,
    /// Its series.
    pub series: SeriesId,
    /// The batch that committed it.
    pub batch: BatchId,
}

/// The status of each report, in the order given, under `echo-tid-chain` v1: reports are
/// grouped into chains by feed and transaction id, and each chain is resolved over the reports
/// given. A report without a transaction id is effective. Give only the reports that count, and
/// every report of their chains that counts, so a correction is applied exactly when it is known.
#[must_use]
pub fn statuses(reports: &[&TradeEvent]) -> Vec<TradeStatus> {
    let mut chains: BTreeMap<(&FeedId, &str), Vec<usize>> = BTreeMap::new();
    for (index, report) in reports.iter().enumerate() {
        let fields = report.fields();
        if let Some(id) = &fields.transaction_id {
            chains
                .entry((fields.series.feed(), id.as_str()))
                .or_default()
                .push(index);
        }
    }
    let mut statuses = vec![TradeStatus::Effective; reports.len()];
    for members in chains.values() {
        let chain: Vec<&TradeEvent> = members
            .iter()
            .filter_map(|&index| reports.get(index).copied())
            .collect();
        for (&index, status) in members.iter().zip(lifecycle::resolve(&chain)) {
            if let Some(slot) = statuses.get_mut(index) {
                *slot = status;
            }
        }
    }
    statuses
}
