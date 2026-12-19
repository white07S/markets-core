//! PostgreSQL and TimescaleDB storage for the Rust event contract.

pub mod coverage;
pub mod digests;
pub mod ledger;
pub mod names;
mod numeric;
pub mod originals;
pub mod projector;
pub mod recent;
pub mod release;
pub mod resolver;

use std::fmt;

use postgres::GenericClient;

// Start at schema v2. The prototype tracks its own versions independently.
const MIGRATIONS: &[(i32, &str)] = &[
    (
        2,
        concat!(
            include_str!("../migrations/002_ledger.sql"),
            include_str!("../migrations/002_events.sql"),
            include_str!("../migrations/002_serving.sql"),
            include_str!("../migrations/002_roles.sql"),
        ),
    ),
    (3, include_str!("../migrations/003_ledger_writer.sql")),
    (4, include_str!("../migrations/004_projector.sql")),
    (5, include_str!("../migrations/005_schema_version_read.sql")),
    (6, include_str!("../migrations/006_query.sql")),
    (7, include_str!("../migrations/007_releases.sql")),
    (8, include_str!("../migrations/008_projector_increments.sql")),
    (9, include_str!("../migrations/009_eviction.sql")),
    (10, include_str!("../migrations/010_eviction_preconditions.sql")),
    (11, include_str!("../migrations/011_projector_revision.sql")),
    (12, include_str!("../migrations/012_series_without_currency.sql")),
    (13, include_str!("../migrations/013_original_uploads.sql")),
    (14, include_str!("../migrations/014_names.sql")),
];

/// The reference-data schema (`ref`: instruments, identifiers and the resolution record), applied
/// whole on every [`migrate`], before the versioned migrations: the file can run again without
/// harm, and changes on its own, so it is tracked by its SHA-256 alone
/// (`ingestion.reference_schema`), not as a numbered migration.
const REFERENCE_DATA: &str = include_str!("../../../../sql/reference_data.sql");

/// Why the store could not be brought to the supported schema.
#[derive(Debug)]
pub enum MigrationError {
    /// PostgreSQL rejected an operation or the connection failed.
    Database(postgres::Error),
    /// The database contains an unknown version or a gap in its history.
    UnexpectedVersion(i32),
    /// The applied SQL differs from the embedded migration.
    ChecksumMismatch(i32),
    /// This migration is not applied yet ([`verify`] only).
    Pending(i32),
    /// The reference-data schema applied is not this build's, or none is ([`verify`] only).
    ReferenceSchema,
}

impl From<postgres::Error> for MigrationError {
    fn from(error: postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(error) => write!(f, "migrating market store: {error}"),
            Self::UnexpectedVersion(v) => write!(f, "unexpected market store schema version {v}"),
            Self::ChecksumMismatch(v) => write!(f, "market store migration {v} changed after application"),
            Self::Pending(v) => write!(
                f,
                "market store migration {v} is not applied; run the migration first"
            ),
            Self::ReferenceSchema => f.write_str(
                "the store's reference-data schema (sql/reference_data.sql) is not this build's; run the migration first",
            ),
        }
    }
}

impl std::error::Error for MigrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::UnexpectedVersion(_)
            | Self::ChecksumMismatch(_)
            | Self::Pending(_)
            | Self::ReferenceSchema => None,
        }
    }
}

/// Apply pending migrations under a transaction-scoped lock. Run explicitly as the
/// migration owner. On a connection, commit synchronously before returning. Inside
/// a transaction, release a savepoint and leave the final commit to the caller.
///
/// The reference-data schema ([`REFERENCE_DATA`]) is applied first, every time, and its SHA-256
/// recorded: it needs PostgreSQL 17 or later, the `btree_gist` extension, and the right to
/// create the role `ref_writer` when it is missing.
///
/// # Errors
/// Refuses unknown or changed history. A lost commit response leaves the outcome
/// unknown. It is safe to reconnect and run the same migrations again.
pub fn migrate(client: &mut impl GenericClient) -> Result<(), MigrationError> {
    let mut tx = client.transaction()?;
    tx.batch_execute(
        "SET LOCAL synchronous_commit = on;
         SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtextextended('market-store:migrate', 0));
         CREATE SCHEMA IF NOT EXISTS ingestion;
         CREATE TABLE IF NOT EXISTS ingestion.schema_version (
             version integer PRIMARY KEY,
             checksum bytea NOT NULL CHECK (octet_length(checksum) = 32)
         );
         CREATE TABLE IF NOT EXISTS ingestion.reference_schema (
             only_row boolean PRIMARY KEY DEFAULT true CHECK (only_row),
             checksum bytea NOT NULL CHECK (octet_length(checksum) = 32)
         );",
    )?;
    let history = tx.query(
        "SELECT version, checksum FROM ingestion.schema_version ORDER BY version",
        &[],
    )?;
    // Check the whole history before changing anything.
    let mut applied = history.iter();
    let mut pending = Vec::new();
    for &(version, sql) in MIGRATIONS {
        let checksum = checksum(&mut tx, sql)?;
        if let Some(row) = applied.next() {
            let stored: i32 = row.try_get(0)?;
            if stored != version {
                return Err(MigrationError::UnexpectedVersion(stored));
            }
            if row.try_get::<_, Vec<u8>>(1)? != checksum {
                return Err(MigrationError::ChecksumMismatch(version));
            }
        } else {
            pending.push((version, sql, checksum));
        }
    }
    if let Some(row) = applied.next() {
        return Err(MigrationError::UnexpectedVersion(row.try_get(0)?));
    }
    tx.batch_execute(REFERENCE_DATA)?;
    let reference = checksum(&mut tx, REFERENCE_DATA)?;
    tx.execute(
        "INSERT INTO ingestion.reference_schema (checksum) VALUES ($1)
         ON CONFLICT (only_row) DO UPDATE SET checksum = excluded.checksum",
        &[&reference],
    )?;
    for (version, sql, checksum) in pending {
        tx.batch_execute(sql)?;
        tx.execute(
            "INSERT INTO ingestion.schema_version (version, checksum) VALUES ($1, $2)",
            &[&version, &checksum],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn checksum(client: &mut impl GenericClient, sql: &str) -> Result<Vec<u8>, MigrationError> {
    Ok(client
        .query_one("SELECT pg_catalog.sha256($1)", &[&sql.as_bytes()])?
        .try_get(0)?)
}

/// Checks, without changing anything, that the store's schema is exactly the one this build
/// migrates to: every embedded migration applied with its SHA-256, and nothing newer. For a
/// program that writes to the store, at start, under its own login.
///
/// # Errors
/// [`MigrationError::Pending`] for the first migration not applied (an empty store included),
/// [`MigrationError::UnexpectedVersion`] for an unknown or newer one,
/// [`MigrationError::ChecksumMismatch`] for a changed one, [`MigrationError::ReferenceSchema`]
/// when the reference-data schema recorded is not this build's, and [`MigrationError::Database`]
/// when the history cannot be read.
pub fn verify(client: &mut impl GenericClient) -> Result<(), MigrationError> {
    let exists: bool = client
        .query_one(
            "SELECT pg_catalog.to_regclass('ingestion.schema_version') IS NOT NULL",
            &[],
        )?
        .try_get(0)?;
    let history = if exists {
        client.query(
            "SELECT version, checksum FROM ingestion.schema_version ORDER BY version",
            &[],
        )?
    } else {
        Vec::new()
    };
    let mut applied = history.iter();
    for &(version, sql) in MIGRATIONS {
        let Some(row) = applied.next() else {
            return Err(MigrationError::Pending(version));
        };
        let stored: i32 = row.try_get(0)?;
        if stored != version {
            return Err(MigrationError::UnexpectedVersion(stored));
        }
        if row.try_get::<_, Vec<u8>>(1)? != checksum(client, sql)? {
            return Err(MigrationError::ChecksumMismatch(version));
        }
    }
    if let Some(row) = applied.next() {
        return Err(MigrationError::UnexpectedVersion(row.try_get(0)?));
    }
    // The table exists wherever migration 14 is applied, which the loop above required.
    let reference = client.query_opt("SELECT checksum FROM ingestion.reference_schema", &[])?;
    match reference {
        Some(row) if row.try_get::<_, Vec<u8>>(0)? == checksum(client, REFERENCE_DATA)? => Ok(()),
        Some(_) | None => Err(MigrationError::ReferenceSchema),
    }
}
