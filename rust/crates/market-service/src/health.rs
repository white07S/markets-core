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

    /// Records that the collector recovered the landing area and finished its first round.
    pub fn set_recovered(&self) {
        self.recovered.store(true, Ordering::SeqCst);
    }

    /// Records that the projector reached I once since the start.
    pub fn set_caught_up(&self) {
        self.caught_up.store(true, Ordering::SeqCst);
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
    use super::{Health, Phase};

    #[test]
    fn ready_only_while_running_with_the_database() {
        let health = Health::default();
        assert_eq!(health.ready().reason, "starting");
        assert!(health.live().ok);
        health.set_phase(Phase::Running);
        assert_eq!(health.ready().reason, "database unavailable");
        health.set_database(true);
        health.set_recovered();
        health.set_caught_up();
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
        health.set_recovered();
        assert_eq!(health.ready().reason, "projecting the backlog");
        health.set_caught_up();
        assert!(health.ready().ok);
        // Both are once per start: a later lag is the metrics' business, not readiness's.
        health.set_database(false);
        assert_eq!(health.ready().reason, "database unavailable");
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
