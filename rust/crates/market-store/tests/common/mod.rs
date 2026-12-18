use std::{env, error::Error};

use postgres::{Client, NoTls};

pub(super) fn database() -> Result<Option<Client>, Box<dyn Error>> {
    let url = match env::var("MARKETS_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url,
        Ok(_) => return Err("MARKETS_TEST_DATABASE_URL is empty".into()),
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping TimescaleDB tests: MARKETS_TEST_DATABASE_URL is unset");
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    Ok(Some(Client::connect(&url, NoTls)?))
}
