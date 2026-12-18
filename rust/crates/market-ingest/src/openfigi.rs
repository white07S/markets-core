//! OpenFIGI v3 mapping. Exchange codes and tickers remain vendor evidence.

use std::fmt;

use market_core::{
    Isin,
    resolution::{NameRecord, NamingSource},
};
use serde::Deserialize;

use crate::HttpError;

/// One ISIN per mapping job. The caller posts JSON, applies authentication and
/// rate limits, and returns only successful HTTP bodies. Keep credentials out of errors.
pub struct OpenFigi<F>(pub F);

/// A failed mapping must remain eligible for retry.
#[derive(Debug)]
pub enum OpenFigiError {
    /// HTTP request failed.
    Transport(HttpError),
    /// The provider failed the job.
    Job,
    /// Missing, malformed or conflicting answer.
    InvalidResponse,
}

impl fmt::Display for OpenFigiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(error) => write!(f, "OpenFIGI request failed: {error}"),
            Self::Job => f.write_str("OpenFIGI mapping job failed"),
            Self::InvalidResponse => f.write_str("invalid OpenFIGI mapping answer"),
        }
    }
}

impl std::error::Error for OpenFigiError {}

#[derive(Deserialize)]
struct Answer {
    data: Option<Vec<Mapping>>,
    warning: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Mapping {
    name: String,
}

impl<F> NamingSource for OpenFigi<F>
where
    F: FnMut(&str, &[u8]) -> Result<Vec<u8>, HttpError>,
{
    type Error = OpenFigiError;

    fn lookup(&mut self, isin: &Isin) -> Result<NameRecord, Self::Error> {
        let job = serde_json::json!([{"idType": "ID_ISIN", "idValue": isin.as_str()}]);
        let content = (self.0)("https://api.openfigi.com/v3/mapping", job.to_string().as_bytes())
            .map_err(OpenFigiError::Transport)?;
        let [answer]: [Answer; 1] =
            serde_json::from_slice(&content).map_err(|_| OpenFigiError::InvalidResponse)?;
        if answer.error.is_some() {
            return Err(OpenFigiError::Job);
        }
        let name = match (answer.data, answer.warning) {
            (None, Some(warning)) if !warning.trim().is_empty() => None,
            (Some(rows), None) => {
                let mut names = rows.into_iter().map(|row| row.name);
                let first = names.next();
                if let Some(name) = &first
                    && (name.trim().is_empty() || names.any(|other| other != *name))
                {
                    return Err(OpenFigiError::InvalidResponse);
                }
                first
            }
            _ => return Err(OpenFigiError::InvalidResponse),
        };
        Ok(NameRecord {
            source: "openfigi".into(),
            record_key: format!("ID_ISIN:{isin}"),
            name,
            content,
        })
    }
}
