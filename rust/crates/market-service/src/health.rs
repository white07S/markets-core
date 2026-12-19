//! What the health endpoints report: the engine's phase, and whether its last contact with the
//! database succeeded.
//!
//! - **Live** while no worker has failed: a failed worker stops the engine, so a supervisor that
//!   sees it not live should restart it.
//! - **Ready** while running and the database answers: the schema was checked, the workers run,
//!   and the projector's last query succeeded. Not ready while starting (waiting for the
//!   database), while stopping, or while the database is unreachable.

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
        assert!(health.ready().ok);
        health.set_phase(Phase::Stopping);
        assert_eq!(health.ready().reason, "stopping");
        assert!(health.live().ok);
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
