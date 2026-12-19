use std::{env, error::Error};

use market_store::migrate;
use postgres::{Client, Config, NoTls};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// The roles the migration creates; a scratch database drops them with itself.
const ROLES: [&str; 4] = [
    "markets_ingest",
    "markets_read",
    "markets_publish",
    "markets_evict",
];

#[allow(dead_code, reason = "not every test binary uses every helper")]
pub(super) fn config() -> Result<Option<Config>> {
    let url = match env::var("MARKETS_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url,
        Ok(_) => return Err("MARKETS_TEST_DATABASE_URL is empty".into()),
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping TimescaleDB tests: MARKETS_TEST_DATABASE_URL is unset");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(url.parse()?))
}

#[allow(dead_code, reason = "not every test binary uses every helper")]
pub(super) fn database() -> Result<Option<Client>> {
    Ok(config()?.map(|config| config.connect(NoTls)).transpose()?)
}

/// A migrated database of its own, for suites that need committed transactions. It is dropped,
/// with the roles the migration created, when the value is.
#[allow(dead_code, reason = "not every test binary uses every helper")]
pub(super) struct Scratch {
    server: Client,
    config: Config,
    database: &'static str,
}

#[allow(dead_code, reason = "not every test binary uses every helper")]
impl Scratch {
    /// Creates and migrates `database`; `None` without a test database URL. Refuses a cluster
    /// where the markets_* roles exist, and a database of that name that exists already.
    pub(super) fn create(database: &'static str) -> Result<Option<Self>> {
        let Some(scratch) = Self::empty(database)? else {
            return Ok(None);
        };
        migrate(&mut scratch.admin()?)?;
        Ok(Some(scratch))
    }

    /// As [`Scratch::create`], without migrating: the caller brings the schema.
    pub(super) fn empty(database: &'static str) -> Result<Option<Self>> {
        let Some(server_config) = config()? else {
            return Ok(None);
        };
        let mut server = server_config.connect(NoTls)?;
        let taken: i64 = server
            .query_one(
                "SELECT count(*) FROM pg_roles WHERE rolname = ANY($1)",
                &[&ROLES.as_slice()],
            )?
            .get(0);
        if taken > 0 {
            return Err(
                "a scratch database creates the markets_* roles; run it on a cluster without them".into(),
            );
        }
        // Fails if the database exists: never take over, or later drop, one this suite did
        // not create.
        server.batch_execute(&format!("CREATE DATABASE {database}"))?;
        let mut config = server_config;
        config.dbname(database);
        Ok(Some(Self {
            server,
            config,
            database,
        }))
    }

    /// A superuser session in the scratch database.
    pub(super) fn admin(&self) -> Result<Client> {
        Ok(self.config.connect(NoTls)?)
    }

    /// A session with the ingestion role only.
    pub(super) fn writer(&self) -> Result<Client> {
        let mut client = self.admin()?;
        client.batch_execute("SET ROLE markets_ingest")?;
        Ok(client)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let database = format!("DROP DATABASE IF EXISTS {} WITH (FORCE)", self.database);
        let roles = format!("DROP ROLE IF EXISTS {}", ROLES.join(", "));
        for cleanup in [database, roles] {
            if let Err(error) = self.server.batch_execute(&cleanup) {
                eprintln!("could not clean up the scratch database: {cleanup}: {error}");
            }
        }
    }
}
