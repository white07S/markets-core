//! OpenFIGI v3 mapping. Exchange codes and tickers remain vendor evidence.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use market_core::{
    Isin,
    resolution::{InstrumentClass, NameAnswer, NameRecord, NamingSource},
};
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::HttpError;

/// The mapping endpoint asked unless another is configured.
pub const OPENFIGI_URL: &str = "https://api.openfigi.com/v3/mapping";

/// How many ISINs one request may carry, and how long to leave between two requests, to stay
/// within OpenFIGI's published limits: 25 requests a minute of 10 jobs each without an API key,
/// 25 requests in 6 seconds of 100 jobs each with one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenFigiLimits {
    /// Jobs (ISINs) per request.
    pub batch: usize,
    /// The pause between the starts of two requests.
    pub interval: Duration,
}

impl OpenFigiLimits {
    /// The limits with an API key (`keyed`) or without one.
    #[must_use]
    pub const fn new(keyed: bool) -> Self {
        if keyed {
            Self {
                batch: 100,
                interval: Duration::from_millis(240),
            }
        } else {
            Self {
                batch: 10,
                interval: Duration::from_millis(2400),
            }
        }
    }
}

/// ISINs to names through the mapping API, many jobs per request. `post` posts the JSON body to
/// the URL and returns a successful response's bytes; it applies authentication (the
/// `X-OPENFIGI-APIKEY` header) and time-outs, and keeps credentials out of its errors. The
/// caller paces requests ([`OpenFigiLimits`]).
pub struct OpenFigi<F> {
    url: String,
    post: F,
}

impl<F> OpenFigi<F> {
    /// The adapter for the mapping endpoint at `url` ([`OPENFIGI_URL`] for OpenFIGI's own).
    pub fn new(url: impl Into<String>, post: F) -> Self {
        Self {
            url: url.into(),
            post,
        }
    }
}

/// A failed mapping must remain eligible for retry.
#[derive(Debug)]
pub enum OpenFigiError {
    /// HTTP request failed.
    Transport(HttpError),
    /// The provider failed the job.
    Job,
    /// Missing or malformed answer.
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
    #[serde(rename = "exchCode")]
    exch_code: Option<String>,
    #[serde(rename = "marketSector")]
    market_sector: Option<String>,
    #[serde(rename = "securityType2")]
    security_type: Option<String>,
}

/// OpenFIGI's exchange code of an ISIN's home market, by the ISIN's country (its first two
/// letters): the listing whose name is chosen when listings disagree. The Python collector's
/// table (`markets_core.names.HOME`).
const HOME: [(&str, &str); 24] = [
    ("US", "US"),
    ("GB", "LN"),
    ("IE", "LN"),
    ("JE", "LN"),
    ("GG", "LN"),
    ("IM", "LN"),
    ("DE", "GY"),
    ("FR", "FP"),
    ("NL", "NA"),
    ("ES", "SM"),
    ("IT", "IM"),
    ("CH", "SW"),
    ("SE", "SS"),
    ("DK", "DC"),
    ("NO", "NO"),
    ("FI", "FH"),
    ("BE", "BB"),
    ("AT", "AV"),
    ("PT", "PL"),
    ("PL", "PW"),
    ("JP", "JT"),
    ("CA", "CN"),
    ("AU", "AT"),
    ("LU", "LN"),
];

/// The rule `openfigi-isin-name` version 2's reading of one job's answer: one name when every
/// listing gives the same; otherwise the name of the home market's listing, then London's, then
/// the first listing's, the others kept as passed over.
fn answer(isin: &Isin, raw: &RawValue) -> Result<NameAnswer, OpenFigiError> {
    let answer: Answer = serde_json::from_str(raw.get()).map_err(|_| OpenFigiError::InvalidResponse)?;
    if answer.error.is_some() {
        return Err(OpenFigiError::Job);
    }
    match (answer.data, answer.warning) {
        (None, Some(warning)) if !warning.trim().is_empty() => Ok(NameAnswer::Unknown),
        (Some(rows), None) => {
            if rows.iter().any(|row| row.name.trim().is_empty()) {
                return Err(OpenFigiError::InvalidResponse);
            }
            let country = isin.as_str().get(..2).unwrap_or_default();
            let home = HOME
                .iter()
                .find(|(code, _)| *code == country)
                .map(|(_, exchange)| *exchange);
            let on = |exchange: Option<&str>| {
                exchange
                    .and_then(|exchange| rows.iter().find(|row| row.exch_code.as_deref() == Some(exchange)))
            };
            let Some(chosen) = on(home).or_else(|| on(Some("LN"))).or_else(|| rows.first()) else {
                return Ok(NameAnswer::Unknown);
            };
            let passed_over: BTreeSet<&str> = rows
                .iter()
                .map(|row| row.name.as_str())
                .filter(|name| *name != chosen.name)
                .collect();
            Ok(NameAnswer::Named {
                name: chosen.name.clone(),
                class: class(&rows),
                passed_over: passed_over.into_iter().map(str::to_owned).collect(),
            })
        }
        _ => Err(OpenFigiError::InvalidResponse),
    }
}

/// The class every listing agrees on, from OpenFIGI's market sector and security type; `Other`
/// where they disagree or the pair says nothing this list knows. Options, futures, warrants and
/// depositary receipts are `Other`: their own classes need terms a name lookup does not give.
fn class(rows: &[Mapping]) -> InstrumentClass {
    let mut classes =
        rows.iter().map(
            |row| match (row.market_sector.as_deref(), row.security_type.as_deref()) {
                (Some("Corp" | "Govt" | "Muni" | "Mtge" | "M-Mkt"), _) => InstrumentClass::Debt,
                (Some("Index"), _) => InstrumentClass::Index,
                (Some("Equity"), Some("Common Stock" | "Preference")) => InstrumentClass::ShareClass,
                (Some("Equity"), Some("Mutual Fund")) => InstrumentClass::FundUnit,
                _ => InstrumentClass::Other,
            },
        );
    let first = classes.next().unwrap_or(InstrumentClass::Other);
    if classes.all(|other| other == first) {
        first
    } else {
        InstrumentClass::Other
    }
}

impl<F> NamingSource for OpenFigi<F>
where
    F: FnMut(&str, &[u8]) -> Result<Vec<u8>, HttpError>,
{
    type Error = OpenFigiError;

    fn lookup(&mut self, isin: &Isin) -> Result<NameRecord, Self::Error> {
        let mut answers = self.lookup_many(std::slice::from_ref(isin))?.into_iter();
        match (answers.next(), answers.next()) {
            (Some(answer), None) => answer,
            _ => Err(OpenFigiError::InvalidResponse),
        }
    }

    fn lookup_many(&mut self, isins: &[Isin]) -> Result<Vec<Result<NameRecord, Self::Error>>, Self::Error> {
        let jobs: Vec<_> = isins
            .iter()
            .map(|isin| serde_json::json!({"idType": "ID_ISIN", "idValue": isin.as_str()}))
            .collect();
        let body = serde_json::Value::Array(jobs).to_string();
        let content = (self.post)(&self.url, body.as_bytes()).map_err(OpenFigiError::Transport)?;
        // One answer per job, in order; each is kept as it was received.
        let answers: Vec<&RawValue> =
            serde_json::from_slice(&content).map_err(|_| OpenFigiError::InvalidResponse)?;
        if answers.len() != isins.len() {
            return Err(OpenFigiError::InvalidResponse);
        }
        Ok(isins
            .iter()
            .zip(answers)
            .map(|(isin, raw)| {
                Ok(NameRecord {
                    source: "openfigi".into(),
                    record_key: format!("ID_ISIN:{isin}"),
                    answer: answer(isin, raw)?,
                    content: raw.get().as_bytes().to_vec(),
                })
            })
            .collect())
    }
}
