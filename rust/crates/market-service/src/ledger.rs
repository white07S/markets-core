//! The scheduler's [`Ledger`] port over the batch ledger of `market-store`.
//!
//! Each call takes a session from a small pool (one per parse worker at most stays open), and a
//! session that failed is dropped rather than returned, so the next call connects afresh: a
//! restarted database costs one failed commit, which the scheduler retries from the landing area.
//!
//! What it adds to the store's ledger: the file version's availability (observed at the listing
//! the scheduler saw, otherwise estimated by the DMD rule; [`market_ingest::dmd_availability`]),
//! and each event's raw line, cut from the bytes the scheduler parsed.

use std::fmt;
use std::sync::{Condvar, Mutex, PoisonError};

use market_core::{FileVersion, FileVersionKey, LineNumber, ReceivedAt};
use market_ingest::{Commit, FileError, Ledger, Opened, Outcome, Version};
use market_store::ledger::{self, Content, File, LedgerError, Row};
use postgres::Client;

use crate::database::{ConnectError, Database};

/// Why the ledger could not be used; the scheduler retries the file at its next round.
#[derive(Debug)]
pub enum Error {
    /// No session could be opened.
    Connect(ConnectError),
    /// The batch ledger refused or failed; after a database error the commit may have been
    /// applied, which the retry finds out.
    Ledger(LedgerError),
    /// The bytes parsed are not text: the parser would have refused them, so this is a defect.
    NotText(FileError),
    /// The bytes parsed have no line for an event: the parser and [`market_ingest::lines`]
    /// disagree, which is a defect.
    NoLine(LineNumber),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(error) => write!(f, "connecting to the database: {error}"),
            Self::Ledger(error) => f.write_str(&crate::describe(error)),
            Self::NotText(error) => write!(f, "reading the raw lines: {error}"),
            Self::NoLine(line) => write!(f, "no raw line {} for an event", line.get()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(error) => Some(error),
            Self::Ledger(error) => Some(error),
            Self::NotText(error) => Some(error),
            Self::NoLine(_) => None,
        }
    }
}

/// The batch ledger of the store, for the scheduler.
pub struct StoreLedger<'a> {
    database: &'a Database,
    idle: Mutex<Vec<Client>>,
    committed: &'a Committed,
}

/// Rings when a commit applied a batch, so the projector need not wait for its next poll.
#[derive(Debug, Default)]
pub struct Committed {
    rung: Mutex<bool>,
    changed: Condvar,
}

impl Committed {
    /// Says a batch was committed.
    pub fn ring(&self) {
        *self.rung.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.changed.notify_all();
    }

    /// Waits up to `pause` for a ring, and clears it.
    pub fn wait(&self, pause: std::time::Duration) {
        let rung = self.rung.lock().unwrap_or_else(PoisonError::into_inner);
        let (mut rung, _) = self
            .changed
            .wait_timeout_while(rung, pause, |rung| !*rung)
            .unwrap_or_else(PoisonError::into_inner);
        *rung = false;
    }
}

impl fmt::Debug for StoreLedger<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreLedger").finish_non_exhaustive()
    }
}

impl<'a> StoreLedger<'a> {
    /// The ledger of `database`; it connects on first use. Each applied batch rings `committed`.
    #[must_use]
    pub const fn new(database: &'a Database, committed: &'a Committed) -> Self {
        Self {
            database,
            idle: Mutex::new(Vec::new()),
            committed,
        }
    }

    /// Runs `work` on a pooled session; the session goes back to the pool only if it succeeded.
    fn with_client<T>(&self, work: impl FnOnce(&mut Client) -> Result<T, LedgerError>) -> Result<T, Error> {
        let idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let mut client = match idle {
            Some(client) if !client.is_closed() => client,
            Some(_) | None => self.database.connect().map_err(Error::Connect)?,
        };
        let result = work(&mut client).map_err(Error::Ledger)?;
        self.idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(client);
        Ok(result)
    }
}

impl Ledger for StoreLedger<'_> {
    type Error = Error;

    /// The committed state of `key`, or a freshly reserved id. The store registers the version,
    /// with its received time, when it commits it; until then a repeat reserves another id,
    /// which leaves a harmless gap.
    fn open(&self, key: &FileVersionKey, _received: ReceivedAt) -> Result<Opened, Error> {
        Ok(match self.with_client(|client| ledger::open(client, key))? {
            ledger::Opened::Committed(_) => Opened::Committed,
            ledger::Opened::Pending(id) => Opened::Pending(id),
        })
    }

    fn commit(&self, version: &Version<'_>, outcome: Outcome<'_>) -> Result<Commit, Error> {
        let file_version = FileVersion {
            id: version.id,
            key: version.key.clone(),
            received: version.received,
            available: market_ingest::dmd_availability(&version.key.name, version.listed, version.received),
        };
        let committed = match outcome {
            Outcome::Refused(error) => {
                let reason = error.to_string();
                let file = File {
                    version: &file_version,
                    landed_on: Some(version.date),
                    header: &[],
                    content: Content::Refused { reason: &reason },
                };
                self.with_client(|client| ledger::commit(client, &file))?
            }
            Outcome::Parsed(parsed) => {
                let lines = market_ingest::lines(version.bytes).map_err(Error::NotText)?;
                let rows = parsed
                    .events
                    .iter()
                    .map(|event| {
                        let line = event.source().line;
                        let raw = usize::try_from(line.get())
                            .ok()
                            .and_then(|index| lines.get(index))
                            .ok_or(Error::NoLine(line))?;
                        Ok(Row { event, raw })
                    })
                    .collect::<Result<Vec<_>, Error>>()?;
                let rejections = parsed.rejection_counts();
                let file = File {
                    version: &file_version,
                    landed_on: Some(version.date),
                    header: &parsed.header,
                    content: Content::Parsed {
                        rows: &rows,
                        rejections: &rejections,
                    },
                };
                self.with_client(|client| ledger::commit(client, &file))?
            }
        };
        Ok(match committed {
            ledger::Commit::Applied { batch, late } => {
                if let Some(batch) = batch {
                    tracing::info!(
                        feed = %version.key.feed,
                        file = %version.key.name,
                        batch = batch.get(),
                        late,
                        "committed"
                    );
                    self.committed.ring();
                } else {
                    tracing::warn!(
                        feed = %version.key.feed,
                        file = %version.key.name,
                        "quarantined: the file as a whole was refused"
                    );
                }
                Commit::Applied
            }
            ledger::Commit::AlreadyCommitted(_) => Commit::AlreadyCommitted,
        })
    }
}
