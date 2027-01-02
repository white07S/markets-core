//! The SEC's JSON files: the ticker map, a company's submissions and its company facts.

use std::collections::BTreeMap;

use jiff::civil::Date;
use serde::{Deserialize, Deserializer};
use serde_json::value::RawValue;

/// A ticker's company, as the SEC maps it today.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registrant {
    /// The Central Index Key, ten digits.
    pub cik: String,
    /// The company's name.
    pub name: String,
    /// The exchange, as worded there.
    pub exchange: Option<String>,
}

/// Ten digits with leading zeros, as `ref.identifier` keeps a CIK.
#[must_use]
pub fn cik(number: u64) -> String {
    format!("{number:010}")
}

#[derive(Deserialize)]
struct TickerMap {
    fields: Vec<String>,
    data: Vec<(u64, String, String, Option<String>)>,
}

/// Reads `company_tickers_exchange.json`, by ticker. The first row of a ticker wins.
///
/// # Errors
/// The bytes are not that file, or its columns are not the four expected, in order.
pub fn tickers(bytes: &[u8]) -> Result<BTreeMap<String, Registrant>, serde_json::Error> {
    use serde::de::Error as _;
    let map: TickerMap = serde_json::from_slice(bytes)?;
    if map.fields != ["cik", "name", "ticker", "exchange"] {
        return Err(serde_json::Error::custom(format!(
            "unexpected columns {:?}",
            map.fields
        )));
    }
    let mut by_ticker = BTreeMap::new();
    for (number, name, ticker, exchange) in map.data {
        by_ticker.entry(ticker).or_insert(Registrant {
            cik: cik(number),
            name,
            exchange,
        });
    }
    Ok(by_ticker)
}

/// What `submissions/CIK….json` says of a company.
#[derive(Debug, Deserialize)]
pub struct Submissions {
    /// Its name.
    pub name: String,
    /// The last day of its fiscal year, `MMDD`.
    #[serde(rename = "fiscalYearEnd", default)]
    pub fiscal_year_end: Option<String>,
    /// Its filings.
    pub filings: Filings,
}

/// The newest filings, and the files that hold the older ones.
#[derive(Debug, Deserialize)]
pub struct Filings {
    /// At least the last year, or the last thousand.
    pub recent: Columns,
    /// Older pages.
    #[serde(default)]
    pub files: Vec<Page>,
}

/// A page of older filings.
#[derive(Debug, Deserialize)]
pub struct Page {
    /// Its file name, beside the company's.
    pub name: String,
    /// The day of its newest filing.
    #[serde(rename = "filingTo")]
    pub to: Date,
}

impl Page {
    /// Whether the page is named as the company's own pages are. The name comes from the server
    /// and becomes part of a path here, so no other is asked for.
    #[must_use]
    pub fn is_of(&self, cik: &str) -> bool {
        self.name
            .strip_prefix("CIK")
            .and_then(|rest| rest.strip_prefix(cik))
            .and_then(|rest| rest.strip_prefix("-submissions-"))
            .and_then(|rest| rest.strip_suffix(".json"))
            .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
    }
}

/// Filings as columns: equal positions belong to one filing.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[expect(missing_docs, reason = "the SEC's own column names")]
pub struct Columns {
    pub accession_number: Vec<String>,
    pub filing_date: Vec<Date>,
    pub report_date: Vec<String>,
    pub acceptance_date_time: Vec<String>,
    pub form: Vec<String>,
    pub items: Vec<String>,
    pub primary_document: Vec<String>,
}

/// One filing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filing {
    /// The accession number.
    pub accession: String,
    /// The form type.
    pub form: String,
    /// The day it was filed.
    pub filed: Date,
    /// The period it reports on.
    pub report_date: Option<Date>,
    /// When the SEC accepted it (RFC 3339), when its submissions say.
    pub accepted: Option<String>,
    /// The items of an 8-K.
    pub items: Option<String>,
    /// Its main document's file name.
    pub document: Option<String>,
}

impl Filing {
    /// Whether it announces results: item 2.02 of an 8-K.
    #[must_use]
    pub fn announces_results(&self) -> bool {
        self.items
            .as_deref()
            .is_some_and(|items| items.split(',').any(|item| item.trim() == "2.02"))
    }
}

impl Columns {
    /// The filings. Columns of unequal length end at the shortest.
    pub fn filings(&self) -> impl Iterator<Item = Filing> + '_ {
        let given = |text: &String| (!text.is_empty()).then(|| text.clone());
        self.accession_number
            .iter()
            .zip(&self.filing_date)
            .zip(&self.report_date)
            .zip(&self.acceptance_date_time)
            .zip(&self.form)
            .zip(&self.items)
            .zip(&self.primary_document)
            .map(
                move |((((((accession, filed), report), accepted), form), items), document)| Filing {
                    accession: accession.clone(),
                    form: form.clone(),
                    filed: *filed,
                    report_date: report.parse().ok(),
                    accepted: given(accepted),
                    items: given(items),
                    document: given(document),
                },
            )
    }
}

/// Whether the figures of a filing of this form are a company's periodic accounts.
#[must_use]
pub fn is_periodic(form: &str) -> bool {
    ["10-K", "10-Q", "20-F", "40-F", "6-K"]
        .iter()
        .any(|f| form.starts_with(f))
}

/// Whether the form is an annual report.
#[must_use]
pub fn is_annual(form: &str) -> bool {
    ["10-K", "20-F", "40-F"].iter().any(|f| form.starts_with(f))
}

/// What `companyfacts/CIK….json` holds: taxonomy, tag, unit, values.
#[derive(Debug, Default, Deserialize)]
pub struct CompanyFacts<'a> {
    /// Facts by taxonomy and tag.
    #[serde(borrow, default)]
    pub facts: BTreeMap<String, BTreeMap<String, Concept<'a>>>,
}

/// One tag.
#[derive(Debug, Deserialize)]
pub struct Concept<'a> {
    /// Its label.
    #[serde(default)]
    pub label: Option<String>,
    /// Its values by unit.
    #[serde(borrow)]
    pub units: BTreeMap<String, Vec<Fact<'a>>>,
}

/// One value as filed.
#[derive(Debug, Deserialize)]
pub struct Fact<'a> {
    /// The first day; absent for a balance at a date.
    #[serde(default)]
    pub start: Option<Date>,
    /// The last day.
    pub end: Date,
    /// The number exactly as the SEC writes it.
    #[serde(borrow, rename = "val", deserialize_with = "number")]
    pub value: &'a str,
    /// The filing's accession number.
    #[serde(rename = "accn")]
    pub accession: &'a str,
    /// The filing's form.
    pub form: &'a str,
    /// The day it was filed.
    pub filed: Date,
}

fn number<'de, D: Deserializer<'de>>(from: D) -> Result<&'de str, D::Error> {
    <&RawValue>::deserialize(from).map(RawValue::get)
}

/// Reads a company's facts.
///
/// # Errors
/// The bytes are not that file.
pub fn company_facts(bytes: &[u8]) -> Result<CompanyFacts<'_>, serde_json::Error> {
    serde_json::from_slice(bytes)
}
