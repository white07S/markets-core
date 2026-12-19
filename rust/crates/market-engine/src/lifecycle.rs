//! Trade lifecycles under the rule `echo-tid-chain` v1: which reports of one transaction count
//! as a trade, and which were withdrawn, replaced or cannot be matched.
//!
//! The rule, for feeds whose corrections repeat the transaction identification code of the
//! report they change:
//!
//! - **Key**: (feed, transaction id). Reports without a transaction id cannot be corrected and
//!   are always [`TradeStatus::Effective`]; they never reach [`resolve`].
//! - **Order**: a chain's reports are applied in publication order (the [`OrderingKey`]), not in
//!   the order they arrived, so the result depends only on the set of reports held. A report
//!   that arrives late is placed where it was published and the whole chain is resolved again.
//! - **States**: no origin yet → live version → withdrawn → live again (an amendment), any
//!   number of times.
//! - **A cancellation** is accepted only when it repeats the live version on the whole line,
//!   apart from its publication and distribution times, its sequence and the lifecycle mark
//!   (`CANC` on the cancellation, `AMND` on an amended version) ([`same_line`]), the columns
//!   the event type does not hold included, through the line digest the parser computes. The version becomes [`TradeStatus::Cancelled`], the cancellation
//!   [`TradeStatus::Cancellation`].
//! - **An amendment** is a full new version and is accepted only after a cancellation (cancel
//!   and replace). It may move the trade to another time or series.
//! - **A supplement**: a plain report reusing the code is accepted only as the publication of
//!   deferred full details: the live version carries `VOLO` and states no quantity (volume
//!   omitted), the new report does not carry `VOLO` and states a quantity, and both agree on series, execution time and price. The live
//!   version becomes [`TradeStatus::Superseded`].
//! - **Orphans**: a correction before any original (in publication order) is
//!   [`TradeStatus::Orphan`]: kept as observed, excluded from totals, and resolved again when an
//!   older report arrives.
//! - **Anything else** is [`TradeStatus::Unresolved`] and changes nothing: a mismatch is left
//!   unresolved rather than guessed.
//!
//! [`OrderingKey`]: market_core::OrderingKey

use market_core::{Lifecycle, TradeEvent, TradeFields};

/// The rule's name, recorded with every status it decides.
pub const RULE_NAME: &str = "echo-tid-chain";

/// The rule's version.
pub const RULE_VERSION: u16 = 1;

/// What a report is in its chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TradeStatus {
    /// The live version of a trade: it counts in bars and totals.
    Effective,
    /// A version replaced by the publication of its deferred full details.
    Superseded,
    /// A version withdrawn by an accepted cancellation.
    Cancelled,
    /// An accepted cancellation; not a trade itself.
    Cancellation,
    /// A correction with no original among the reports held.
    Orphan,
    /// A report the rule cannot match without guessing.
    Unresolved,
}

impl TradeStatus {
    /// Every status, in code order.
    pub const ALL: [Self; 6] = [
        Self::Effective,
        Self::Superseded,
        Self::Cancelled,
        Self::Cancellation,
        Self::Orphan,
        Self::Unresolved,
    ];

    /// The stored code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Effective => "effective",
            Self::Superseded => "superseded",
            Self::Cancelled => "cancelled",
            Self::Cancellation => "cancellation",
            Self::Orphan => "orphan",
            Self::Unresolved => "unresolved",
        }
    }

    /// The status with this code.
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|status| status.code() == code)
    }
}

/// Where a chain stands after the reports applied so far: an index into the chain.
#[derive(Debug, Clone, Copy)]
enum Chain {
    /// No original seen yet.
    NoOrigin,
    /// This report is the live version.
    Live(usize),
    /// The last version was cancelled; an amendment may follow.
    Withdrawn,
}

/// The status of every report of one chain, in the order given. The reports must share a feed
/// and a transaction id; their order in the slice does not matter.
#[must_use]
pub fn resolve(chain: &[&TradeEvent]) -> Vec<TradeStatus> {
    let mut order: Vec<usize> = (0..chain.len()).collect();
    order.sort_by_key(|&index| chain.get(index).map(|report| report.ordering_key()));
    let mut statuses = vec![TradeStatus::Unresolved; chain.len()];
    let mut state = Chain::NoOrigin;
    for index in order {
        let Some(report) = chain.get(index) else {
            continue;
        };
        let fields = report.fields();
        let (next, status) = match (state, fields.lifecycle) {
            (Chain::NoOrigin, Lifecycle::New) => (Chain::Live(index), TradeStatus::Effective),
            (Chain::NoOrigin, Lifecycle::Cancel | Lifecycle::Amend | Lifecycle::Supplement) => {
                (state, TradeStatus::Orphan)
            }
            (Chain::Live(live), Lifecycle::Cancel) => match chain.get(live) {
                Some(version) if same_line(version.fields(), fields) => {
                    set(&mut statuses, live, TradeStatus::Cancelled);
                    (Chain::Withdrawn, TradeStatus::Cancellation)
                }
                Some(_) | None => (state, TradeStatus::Unresolved),
            },
            (Chain::Live(live), Lifecycle::New | Lifecycle::Supplement) => match chain.get(live) {
                Some(version) if completes(version.fields(), fields) => {
                    set(&mut statuses, live, TradeStatus::Superseded);
                    (Chain::Live(index), TradeStatus::Effective)
                }
                Some(_) | None => (state, TradeStatus::Unresolved),
            },
            (Chain::Withdrawn, Lifecycle::Amend) => (Chain::Live(index), TradeStatus::Effective),
            (Chain::Live(_), Lifecycle::Amend)
            | (Chain::Withdrawn, Lifecycle::New | Lifecycle::Cancel | Lifecycle::Supplement) => {
                (state, TradeStatus::Unresolved)
            }
        };
        set(&mut statuses, index, status);
        state = next;
    }
    statuses
}

fn set(statuses: &mut [TradeStatus], index: usize, status: TradeStatus) {
    if let Some(slot) = statuses.get_mut(index) {
        *slot = status;
    }
}

/// Whether `cancel` repeats `version` on the whole line, apart from the publication and
/// distribution times, the source's sequence, the row itself and the lifecycle marks: `CANC`, and
/// `AMND` when the version withdrawn is an amendment (a report cannot carry both).
///
/// The fields held are compared, and so is each report's line digest, which covers the columns
/// they do not hold; a report without a digest repeats nothing.
#[must_use]
pub fn same_line(version: &TradeFields, cancel: &TradeFields) -> bool {
    let without_cancel = |fields: &TradeFields| {
        fields
            .flags
            .iter()
            .filter(|flag| !matches!(flag.as_str(), "CANC" | "AMND"))
            .cloned()
            .collect::<Vec<_>>()
    };
    version.line_digest.is_some()
        && version.line_digest == cancel.line_digest
        && version.series == cancel.series
        && version.instrument == cancel.instrument
        && version.executed == cancel.executed
        && version.price == cancel.price
        && version.quantity == cancel.quantity
        && version.notional == cancel.notional
        && version.execution_venue == cancel.execution_venue
        && version.transaction_id == cancel.transaction_id
        && without_cancel(version) == without_cancel(cancel)
}

/// Whether `full` publishes the deferred full details of `omitted`: `omitted` carries `VOLO` and
/// states no quantity, `full` does not carry `VOLO` and states one, and both agree on series, execution time and price.
fn completes(omitted: &TradeFields, full: &TradeFields) -> bool {
    omitted.flags.contains("VOLO")
        && omitted.quantity.is_none()
        && !full.flags.contains("VOLO")
        && full.quantity.is_some()
        && omitted.series == full.series
        && omitted.executed == full.executed
        && omitted.price == full.price
}
