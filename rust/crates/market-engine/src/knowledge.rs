//! Point-in-time knowledge: which file versions count in an answer given as of a batch and a
//! knowledge cutoff, and the statuses the trade reports they hold resolve to.
//!
//! An answer has two clocks (see `docs/DESIGN.md`, sections 3 and 8):
//!
//! - **the system's**: the batches committed up to a head `upto`, and the reviews of replaced
//!   files that count by then. Pinning `upto` makes an answer reproducible.
//! - **the market's**: the knowledge cutoff, an instant. A row counts only when its file version
//!   was available (`available_at`) by then, so a decision at time t never sees a row it could
//!   not have used. Corrections are resolved over the rows that count, so a cancellation
//!   published after the cutoff does not withdraw a trade before it.
//!
//! **Versions.** One version of a logical file counts at a time, as the projector keeps it: the
//! first version committed counts; a later one is held until a review names it the replacement
//! of another, which it then withdraws. Here a review is in force when it counts by `upto` and
//! its replacement was available by the cutoff: before that the version it replaces is what
//! could be used. With no cutoff this is the projector's rule, so its serving tables at head Q
//! equal an answer computed here as of Q.
//!
//! **Estimates.** An availability estimated by a rule (`dmd-minute-plus-delay`) is when the file
//! should have been listed; a later listing cannot be excluded. [`Estimates`] says whether a
//! cutoff admits such a row by its estimate or only rows whose availability was observed.

use std::collections::BTreeMap;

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

/// A review: `replacement` replaces `previous`, two versions of one logical file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Review {
    /// The version replaced.
    pub previous: FileVersionId,
    /// The version that replaces it.
    pub replacement: FileVersionId,
    /// The batch from which the review counts; `None` when it counts from the start.
    pub effective: Option<BatchId>,
    /// When the replacement became available.
    pub replacement_available: AvailableAt,
}

impl Review {
    /// Whether the review counts as of `upto`, under `knowledge`.
    #[must_use]
    pub const fn in_force(&self, upto: BatchId, knowledge: &Knowledge) -> bool {
        let counted = match self.effective {
            Some(effective) => effective.get() <= upto.get(),
            None => true,
        };
        counted && knowledge.admits(self.replacement_available)
    }
}

/// What decides whether a committed file version counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionRecord {
    /// The version.
    pub id: FileVersionId,
    /// When it became available.
    pub available: AvailableAt,
    /// Whether no other version of its logical file was committed in an earlier batch.
    pub first_of_file: bool,
    /// The review naming it the replacement of another version, if any.
    pub replaces: Option<Review>,
    /// The review naming another version its replacement, if any.
    pub replaced_by: Option<Review>,
}

impl VersionRecord {
    /// Whether the version's rows count as of `upto` under `knowledge`: it was available, it is
    /// the first of its file or a replacement in force, and no review in force replaces it.
    #[must_use]
    pub fn counts(&self, upto: BatchId, knowledge: &Knowledge) -> bool {
        let in_force =
            |review: &Option<Review>| review.is_some_and(|review| review.in_force(upto, knowledge));
        knowledge.admits(self.available)
            && (self.first_of_file || in_force(&self.replaces))
            && !in_force(&self.replaced_by)
    }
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
