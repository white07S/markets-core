//! What the health endpoints report: the engine's phase, and whether its last contact with the
//! database succeeded.
//!
//! - **Live** while no worker has failed: a failed worker stops the engine, so a supervisor that
//!   sees it not live should restart it.
//! - **Ready** once the start is complete and while the database answers: the schema was
//!   checked, the collector has recovered the landing area and finished its first round, the
//!   projector has projected the backlog it found (Q reached I once), and its last query
//!   succeeded. Not ready while starting, recovering or projecting that backlog, while stopping,
//!   or while the database is unreachable. A later lag is reported by the metrics (I − Q), not by
//!   readiness, so a busy engine is not taken out of service.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use market_ingest::{Report, Stage};

/// Where the engine is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    /// Waiting for the database and checking its schema.
    Starting = 0,
    /// The workers run.
    Running = 1,
    /// Asked to stop: finishing the current round and batch.
    Stopping = 2,
    /// A worker failed; the engine is stopping.
    Failed = 3,
}

/// The engine's health, shared by its threads.
#[derive(Debug, Default)]
pub struct Health {
    phase: AtomicU8,
    database: AtomicBool,
    recovered: AtomicBool,
    caught_up: AtomicBool,
}

/// One answer of a health endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answer {
    /// Healthy or not.
    pub ok: bool,
    /// A word on why, for the response body.
    pub reason: &'static str,
}

impl Health {
    /// Moves to `phase`. A failure is final: nothing moves the engine out of it.
    pub fn set_phase(&self, phase: Phase) {
        let _ = self
            .phase
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |now| {
                (now != Phase::Failed as u8).then_some(phase as u8)
            });
    }

    /// The current phase.
    #[must_use]
    pub fn phase(&self) -> Phase {
        match self.phase.load(Ordering::SeqCst) {
            0 => Phase::Starting,
            1 => Phase::Running,
            2 => Phase::Stopping,
            _ => Phase::Failed,
        }
    }

    /// Records whether the last query to the database succeeded.
    pub fn set_database(&self, answered: bool) {
        self.database.store(answered, Ordering::SeqCst);
    }

    /// Takes a collector round's report: recovery is complete at the first round that ends with
    /// nothing queued or being committed and no file left to retry (no failure to land, recover
    /// or commit one). A round whose files are still being committed does not count.
    pub fn round_done(&self, report: &Report) {
        let unfinished = report
            .failures
            .iter()
            .any(|failure| matches!(failure.stage, Stage::Land | Stage::Recover | Stage::Ledger));
        if report.queue.files == 0 && !unfinished {
            self.recovered.store(true, Ordering::SeqCst);
        }
    }

    /// Whether recovery is complete; read before a projector step, for [`Health::up_to_date`].
    #[must_use]
    pub fn recovered(&self) -> bool {
        self.recovered.load(Ordering::SeqCst)
    }

    /// Records that a projector step found Q = I. It counts as the backlog projected only if the
    /// step began after recovery was complete (`recovered_before`): a step that began earlier
    /// may have run before the recovered files were committed.
    pub fn up_to_date(&self, recovered_before: bool) {
        if recovered_before {
            self.caught_up.store(true, Ordering::SeqCst);
        }
    }

    /// Whether the start is complete: the landing area recovered and the backlog it left
    /// projected. Until then the store's coverage and heads are those of before the restart, so
    /// freshness is not reported.
    #[must_use]
    pub fn started(&self) -> bool {
        self.caught_up.load(Ordering::SeqCst)
    }

    /// Whether `/metrics` may report: freshness (discovery lag, gaps) only once the committed
    /// state is recovered; before, kept files not yet committed would show as missing.
    ///
    /// # Errors
    /// Why not, for the 503's body.
    pub fn scrape(&self) -> Result<(), String> {
        match self.phase() {
            Phase::Starting => Err("starting".to_owned()),
            // In every later phase: a stop asked for during recovery leaves it incomplete.
            Phase::Running | Phase::Stopping | Phase::Failed if !self.started() => {
                Err("recovering".to_owned())
            }
            Phase::Running | Phase::Stopping | Phase::Failed => Ok(()),
        }
    }

    /// The liveness answer.
    #[must_use]
    pub fn live(&self) -> Answer {
        match self.phase() {
            Phase::Failed => Answer {
                ok: false,
                reason: "failed",
            },
            Phase::Starting | Phase::Running | Phase::Stopping => Answer {
                ok: true,
                reason: "live",
            },
        }
    }

    /// The readiness answer.
    #[must_use]
    pub fn ready(&self) -> Answer {
        let not = |reason| Answer { ok: false, reason };
        match self.phase() {
            Phase::Starting => not("starting"),
            Phase::Stopping => not("stopping"),
            Phase::Failed => not("failed"),
            Phase::Running if !self.database.load(Ordering::SeqCst) => not("database unavailable"),
            Phase::Running if !self.recovered.load(Ordering::SeqCst) => not("recovering"),
            Phase::Running if !self.caught_up.load(Ordering::SeqCst) => not("projecting the backlog"),
            Phase::Running => Answer {
                ok: true,
                reason: "ready",
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use market_core::FeedId;
    use market_ingest::{Failure, Report, Stage};

    use super::{Health, Phase};

    #[test]
    fn ready_only_while_running_with_the_database() {
        let health = Health::default();
        assert_eq!(health.ready().reason, "starting");
        assert!(health.live().ok);
        health.set_phase(Phase::Running);
        assert_eq!(health.ready().reason, "database unavailable");
        health.set_database(true);
        health.round_done(&Report::default());
        health.up_to_date(true);
        assert!(health.ready().ok);
        health.set_phase(Phase::Stopping);
        assert_eq!(health.ready().reason, "stopping");
        assert!(health.live().ok);
    }

    #[test]
    fn not_ready_until_recovered_and_the_backlog_is_projected() {
        let health = Health::default();
        health.set_phase(Phase::Running);
        health.set_database(true);
        assert_eq!(health.ready().reason, "recovering");
        health.round_done(&Report::default());
        assert_eq!(health.ready().reason, "projecting the backlog");
        assert!(!health.started());
        health.up_to_date(health.recovered());
        assert!(health.ready().ok);
        assert!(health.started());
        // Both are once per start: a later lag is the metrics' business, not readiness's.
        health.set_database(false);
        assert_eq!(health.ready().reason, "database unavailable");
    }

    /// The race of a restart with a kept file not yet committed and Q = I: the projector finds
    /// itself up to date before the file commits, and the collector's first round ends while the
    /// file is still being committed. Neither makes the engine ready.
    #[test]
    fn a_restart_is_not_ready_before_its_recovered_files_are_committed_and_projected() {
        let health = Health::default();
        health.set_phase(Phase::Running);
        health.set_database(true);
        // The projector's step began before recovery was complete.
        let before = health.recovered();
        let mut round = Report::default();
        round.queue.files = 1;
        health.round_done(&round);
        health.up_to_date(before);
        assert_eq!(health.ready().reason, "recovering");
        // The commit failed: the file waits for the next round.
        round.queue.files = 0;
        round.failures.push(Failure {
            feed: FeedId::parse("example-pre").unwrap(),
            name: None,
            stage: Stage::Ledger,
            message: "database unreachable".to_owned(),
        });
        health.round_done(&round);
        assert_eq!(health.ready().reason, "recovering");
        // Committed at the next round: recovered, but the earlier step does not count.
        health.round_done(&Report::default());
        health.up_to_date(before);
        assert_eq!(health.ready().reason, "projecting the backlog");
        health.up_to_date(health.recovered());
        assert!(health.ready().ok);
    }

    /// Asked to stop (or failed) before recovery was complete, the engine still serves its
    /// endpoints while it finishes its round: no freshness yet.
    #[test]
    fn metrics_wait_for_recovery_whatever_the_phase() {
        let health = Health::default();
        assert_eq!(health.scrape(), Err("starting".to_owned()));
        health.set_phase(Phase::Running);
        health.set_database(true);
        assert_eq!(health.scrape(), Err("recovering".to_owned()));
        health.set_phase(Phase::Stopping);
        assert_eq!(health.scrape(), Err("recovering".to_owned()));
        health.set_phase(Phase::Failed);
        assert_eq!(health.scrape(), Err("recovering".to_owned()));

        let health = Health::default();
        health.set_phase(Phase::Running);
        health.set_database(true);
        health.round_done(&Report::default());
        health.up_to_date(health.recovered());
        assert_eq!(health.scrape(), Ok(()));
        health.set_phase(Phase::Stopping);
        assert_eq!(
            health.scrape(),
            Ok(()),
            "recovered: the last scrapes of a stop report"
        );
    }

    #[test]
    fn a_failure_is_final() {
        let health = Health::default();
        health.set_phase(Phase::Failed);
        health.set_phase(Phase::Stopping);
        assert_eq!(health.phase(), Phase::Failed);
        assert!(!health.live().ok);
        assert!(!health.ready().ok);
    }
}
