//! The fundamentals in PostgreSQL: the schema, the universe, and one company's accounts at a time.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::{Mutex, PoisonError};

use jiff::civil::Date;
use postgres::{Client, Error, GenericClient};

use crate::accounts::{Accounts, Derivation};
use crate::metrics::METRICS;
use crate::normalize::Basis;

/// The source of US filings, in `ref.source`.
pub const SEC: &str = "sec-edgar";

const SCHEMA: &str = include_str!("../migrations/001_fundamentals.sql");
/// Changes of the schema since, each without effect where it is made already.
const CHANGES: [&str; 2] = [
    include_str!("../migrations/002_share_factor.sql"),
    include_str!("../migrations/003_released.sql"),
];
const UNIVERSE: &str = include_str!("universe.sql");

const SOURCES: &str = "INSERT INTO ref.source (source, kind, name, url) VALUES
    ('sec-edgar', 'registry', 'SEC EDGAR', 'https://www.sec.gov/search-filings/edgar-search-assistance/accessing-edgar-data'),
    ('iso10383', 'registry', 'ISO 10383 Market Identifier Codes', 'https://www.iso20022.org/market-identifier-codes'),
    ('nasdaq-screener', 'vendor', 'Nasdaq stock screener', 'https://www.nasdaq.com/market-activity/stocks/screener')
    ON CONFLICT (source) DO NOTHING";

/// The US markets a listing can be on: MIC, its operating MIC, name, as ISO 10383 gives them.
const VENUES: [(&str, &str, &str); 5] = [
    ("XNAS", "XNAS", "NASDAQ - ALL MARKETS"),
    ("XNYS", "XNYS", "NEW YORK STOCK EXCHANGE, INC."),
    ("XCBO", "XCBO", "CBOE GLOBAL MARKETS INC."),
    ("XASE", "XNYS", "NYSE AMERICAN LLC"),
    ("BATS", "XCBO", "CBOE BZX U.S. EQUITIES EXCHANGE"),
];

/// Creates the schema when it is missing, and brings the sources and metrics to this build's.
/// Needs the reference-data schema (`ref`) and its owner's rights.
///
/// # Errors
/// PostgreSQL refused.
pub fn migrate(client: &mut Client) -> Result<(), Error> {
    let mut tx = client.transaction()?;
    tx.batch_execute("SELECT pg_advisory_xact_lock(hashtextextended('market-fundamentals:migrate', 0))")?;
    let exists: bool = tx
        .query_one("SELECT to_regnamespace('fundamentals') IS NOT NULL", &[])?
        .try_get(0)?;
    if !exists {
        tx.batch_execute(SOURCES)?;
        tx.batch_execute(SCHEMA)?;
    }
    for change in CHANGES {
        tx.batch_execute(change)?;
    }
    for (ordinal, m) in (1_i16..).zip(METRICS) {
        let period = if m.instant { "instant" } else { "duration" };
        tx.execute(
            "INSERT INTO fundamentals.metric (metric, statement, period, additive, ordinal, description) VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (metric) DO UPDATE SET statement = excluded.statement, period = excluded.period, additive = excluded.additive,
                 ordinal = excluded.ordinal, description = excluded.description",
            &[&m.name, &m.statement, &period, &m.additive, &ordinal, &m.description],
        )?;
    }
    tx.batch_execute("DELETE FROM fundamentals.metric_tag")?;
    for m in METRICS {
        for (taxonomy, tag, tier, priority) in m.tags() {
            tx.execute(
                "INSERT INTO fundamentals.metric_tag (metric, taxonomy, tag, tier, priority) VALUES ($1, $2, $3, $4, $5)",
                &[&m.name, &taxonomy, &tag, &i16::from(tier), &i16::from(priority)],
            )?;
        }
    }
    // The API's login, where the store has one.
    tx.batch_execute(
        "DO $$ BEGIN
           IF EXISTS (SELECT FROM pg_roles WHERE rolname = 'markets_read') THEN
             GRANT USAGE ON SCHEMA fundamentals, ref TO markets_read;
             GRANT SELECT ON ALL TABLES IN SCHEMA fundamentals TO markets_read;
             GRANT SELECT ON ref.legal_entity, ref.entity_detail, ref.identifier, ref.instrument, ref.instrument_detail,
                 ref.instrument_party, ref.listing, ref.listing_period, ref.venue, ref.venue_detail TO markets_read;
           END IF; END $$",
    )?;
    tx.commit()
}

/// Why a universe was not recorded.
#[derive(Debug)]
pub enum UniverseError {
    /// PostgreSQL refused.
    Database(Error),
    /// A later day is recorded already: what a symbol was then cannot be undone.
    Earlier {
        /// The day given.
        observed: Date,
        /// The newest day recorded.
        newest: Date,
    },
}

impl From<Error> for UniverseError {
    fn from(error: Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for UniverseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => write!(f, "recording the universe: {error}"),
            Self::Earlier { observed, newest } => {
                write!(
                    f,
                    "the universe of {newest} is recorded: that of {observed} can no longer be"
                )
            }
        }
    }
}

impl std::error::Error for UniverseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Database(error) => Some(error),
            Self::Earlier { .. } => None,
        }
    }
}

/// Whether `mic` is a market a listing of `us-listed` can be on.
#[must_use]
pub fn is_market(mic: &str) -> bool {
    VENUES.iter().any(|(known, _, _)| *known == mic)
}

/// One symbol of a universe, its market and company known.
#[derive(Debug, Clone)]
pub struct Member {
    /// The screener's row.
    pub row: crate::screener::Row,
    /// The market it is listed on.
    pub mic: String,
    /// The SEC's key and name of its company, when the SEC maps the symbol.
    pub company: Option<(String, String)>,
}

/// A text for `COPY`'s text format.
fn field(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn optional(text: Option<&str>) -> String {
    text.map_or_else(|| "\\N".to_owned(), field)
}

/// Records the universe `us-listed` as observed on a day, in one transaction: its companies,
/// securities and listings with the decisions behind them. Recording the same day again changes
/// nothing. A symbol that passed to another company or market gets a new listing and its old one
/// ends; so does, after a week, the listing of a symbol no longer there. `digests` are the SHA-256 of the screener's and the ticker map's bytes.
///
/// # Errors
/// PostgreSQL refused; nothing is then recorded.
pub fn record_universe(
    client: &mut Client,
    members: &[Member],
    observed: Date,
    digests: (&str, &str),
) -> Result<(), UniverseError> {
    let mut tx = client.transaction()?;
    tx.batch_execute("SELECT pg_advisory_xact_lock(hashtextextended('market-fundamentals:universe', 0))")?;
    let newest: Option<Date> = tx
        .query_one(
            "SELECT max(last_seen) FROM fundamentals.universe_member WHERE universe = 'us-listed'",
            &[],
        )?
        .try_get(0)?;
    if let Some(newest) = newest.filter(|newest| *newest > observed) {
        return Err(UniverseError::Earlier { observed, newest });
    }
    for (mic, operating, name) in VENUES {
        let kind = if mic == operating { "OPRT" } else { "SGMT" };
        tx.execute(
            "WITH venue AS (INSERT INTO ref.venue (mic, mic_type) VALUES ($1, $2) ON CONFLICT (mic) DO NOTHING RETURNING venue_id),
                  record AS (INSERT INTO ref.source_record (source, record_key, retrieved_at, content)
                             SELECT 'iso10383', $1, now(), jsonb_build_object('mic', $1::text, 'operating_mic', $3::text, 'type', $2::text, 'name', $4::text, 'country', 'US')
                               FROM venue RETURNING source_record_id)
             SELECT FROM record",
            &[&mic, &kind, &operating, &name],
        )?;
        tx.execute(
            "WITH bare AS (SELECT v.venue_id, v.mic_type FROM ref.venue v WHERE v.mic = $1
                              AND NOT EXISTS (SELECT FROM ref.venue_detail d WHERE d.venue_id = v.venue_id AND upper_inf(d.known))),
                  decision AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome)
                               SELECT 'venue', jsonb_build_object('mic', $1::text), 'rule', 'mic-list', '1', 'linked' FROM bare RETURNING resolution_id)
             SELECT FROM decision",
            &[&mic],
        )?;
        tx.execute(
            "INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
             SELECT r.resolution_id, (SELECT max(source_record_id) FROM ref.source_record WHERE source = 'iso10383' AND record_key = $1)
               FROM ref.resolution r
              WHERE r.rule_name = 'mic-list' AND r.subject->>'mic' = $1 AND r.recorded_xact = pg_current_xact_id()",
            &[&mic],
        )?;
        tx.execute(
            "INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, country, resolution_id)
             SELECT v.venue_id, v.mic_type, CASE WHEN v.mic_type = 'SGMT' THEN (SELECT venue_id FROM ref.venue WHERE mic = $2) END, $3, 'US', r.resolution_id
               FROM ref.venue v JOIN ref.resolution r ON r.rule_name = 'mic-list' AND r.subject->>'mic' = v.mic AND r.recorded_xact = pg_current_xact_id()
              WHERE v.mic = $1",
            &[&mic, &operating, &name],
        )?;
    }
    tx.batch_execute(
        "INSERT INTO fundamentals.universe (universe, country, source, description)
         VALUES ('us-listed', 'US', 'nasdaq-screener', 'Every stock listed on a US exchange, as Nasdaq''s screener gives them')
         ON CONFLICT (universe) DO NOTHING;
         CREATE TEMP TABLE evidence (source text, source_record_id bigint) ON COMMIT DROP;
         CREATE TEMP TABLE incoming (symbol text PRIMARY KEY, name text, kind text, class text, currency text, country_name text, sector text,
             industry text, ipo_year smallint, mic text, cik text, company text) ON COMMIT DROP",
    )?;
    for (source, key, digest) in [
        ("nasdaq-screener", "stocks", digests.0),
        (SEC, "company_tickers_exchange", digests.1),
    ] {
        tx.execute(
            "WITH r AS (INSERT INTO ref.source_record (source, record_key, retrieved_at, content_sha256) VALUES ($1, $2, now(), $3) RETURNING source_record_id)
             INSERT INTO evidence SELECT $1, source_record_id FROM r",
            &[&source, &key, &digest],
        )?;
    }
    let mut copy = String::new();
    for m in members {
        let r = &m.row;
        let year = r.ipo_year.map_or_else(|| "\\N".to_owned(), |y| y.to_string());
        let (cik, company) = m
            .company
            .as_ref()
            .map_or((None, None), |(c, n)| (Some(c.as_str()), Some(n.as_str())));
        let _ = writeln!(
            copy,
            "{}\t{}\t{}\t{}\tUSD\t{}\t{}\t{}\t{year}\t{}\t{}\t{}",
            field(&r.symbol),
            field(&r.name),
            r.kind.code(),
            r.kind.class(),
            optional(r.country.as_deref()),
            optional(r.sector.as_deref()),
            optional(r.industry.as_deref()),
            field(&m.mic),
            optional(cik),
            optional(company)
        );
    }
    copy_text(&mut tx, "COPY incoming FROM STDIN", &copy)?;
    tx.batch_execute("ANALYZE incoming")?;
    tx.batch_execute(
        &UNIVERSE
            .replace("$observed$", &format!("'{observed}'"))
            .replace("$universe$", "'us-listed'"),
    )?;
    tx.commit()?;
    Ok(())
}

fn copy_text(client: &mut impl GenericClient, sql: &str, text: &str) -> Result<(), Error> {
    let mut writer = client.copy_in(sql)?;
    // A refused write is reported by `finish`, with the server's reason.
    let _ = writer.write_all(text.as_bytes());
    writer.finish().map(drop)
}

/// A company to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Company {
    /// The SEC's key, ten digits.
    pub cik: String,
    /// Our id.
    pub entity: i64,
}

/// Which companies to load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Which {
    /// Those never loaded, those that failed fewer than five times, and with a number of days
    /// those last looked at longer ago, or never (rebuilt from the kept files only).
    Due(Option<i32>),
    /// Every one.
    All,
    /// These, by their ten-digit keys.
    Only(Vec<String>),
}

/// The companies to load, those longest not looked at first.
///
/// # Errors
/// PostgreSQL refused.
pub fn companies(client: &mut Client, which: &Which, limit: i64) -> Result<Vec<Company>, Error> {
    let (all, days, only): (bool, Option<i32>, &[String]) = match which {
        Which::Due(days) => (false, *days, &[]),
        Which::All => (true, None, &[]),
        Which::Only(keys) => (false, None, keys),
    };
    client
        .query(
            "SELECT source_key, entity_id FROM fundamentals.reporter
              WHERE source = $1 AND CASE WHEN $5 THEN true WHEN cardinality($2::text[]) > 0 THEN source_key = ANY ($2)
                    ELSE state = 'pending' OR (state = 'failed' AND attempts < 5)
                         OR ($3::integer IS NOT NULL AND (checked_at IS NULL OR checked_at < now() - make_interval(days => $3))) END
              ORDER BY checked_at NULLS FIRST, source_key LIMIT $4",
            &[&SEC, &only, &days, &limit, &all],
        )?
        .iter()
        .map(|row| {
            Ok(Company {
                cik: row.try_get(0)?,
                entity: row.try_get(1)?,
            })
        })
        .collect()
}

/// The ids of concepts and units, shared by the workers. New ones are committed on their own, so
/// that two companies' transactions never wait for each other over a tag.
#[derive(Debug)]
pub struct Catalog {
    concepts: Mutex<BTreeMap<(String, String), i32>>,
    units: Mutex<BTreeMap<String, i32>>,
}

impl Catalog {
    /// The ids there are. An insert that meets a row already there uses up an id all the same,
    /// so only what is missing is ever inserted.
    ///
    /// # Errors
    /// PostgreSQL refused.
    pub fn read(client: &mut Client) -> Result<Self, Error> {
        let concepts = client
            .query("SELECT taxonomy, tag, concept_id FROM fundamentals.concept", &[])?
            .iter()
            .map(|row| Ok(((row.try_get(0)?, row.try_get(1)?), row.try_get(2)?)))
            .collect::<Result<_, Error>>()?;
        let units = client
            .query("SELECT unit, unit_id FROM fundamentals.unit", &[])?
            .iter()
            .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
            .collect::<Result<_, Error>>()?;
        Ok(Self {
            concepts: Mutex::new(concepts),
            units: Mutex::new(units),
        })
    }

    fn concept(
        &self,
        client: &mut Client,
        wanted: &BTreeMap<(&str, &str), Option<&str>>,
    ) -> Result<BTreeMap<(String, String), i32>, Error> {
        let mut known = self.concepts.lock().unwrap_or_else(PoisonError::into_inner);
        let mut ids = BTreeMap::new();
        for (&(taxonomy, tag), label) in wanted {
            let key = (taxonomy.to_owned(), tag.to_owned());
            let id = if let Some(&id) = known.get(&key) {
                id
            } else {
                let id = client
                    .query_one(
                        "INSERT INTO fundamentals.concept (taxonomy, tag, label) VALUES ($1, $2, $3)
                         ON CONFLICT (taxonomy, tag) DO UPDATE SET label = coalesce(fundamentals.concept.label, excluded.label) RETURNING concept_id",
                        &[&taxonomy, &tag, label],
                    )?
                    .try_get(0)?;
                known.insert(key.clone(), id);
                id
            };
            ids.insert(key, id);
        }
        Ok(ids)
    }

    fn unit(&self, client: &mut Client, wanted: &BTreeSet<&str>) -> Result<BTreeMap<String, i32>, Error> {
        let mut known = self.units.lock().unwrap_or_else(PoisonError::into_inner);
        let mut ids = BTreeMap::new();
        for &unit in wanted {
            let id = if let Some(&id) = known.get(unit) {
                id
            } else {
                let id = client
                    .query_one(
                        "INSERT INTO fundamentals.unit (unit) VALUES ($1) ON CONFLICT (unit) DO UPDATE SET unit = excluded.unit RETURNING unit_id",
                        &[&unit],
                    )?
                    .try_get(0)?;
                known.insert(unit.to_owned(), id);
                id
            };
            ids.insert(unit.to_owned(), id);
        }
        Ok(ids)
    }
}

/// What was read of a company, to store.
#[derive(Debug)]
pub struct Reading<'a> {
    /// Its accounts.
    pub accounts: Accounts<'a>,
    /// Each concept's label.
    pub labels: BTreeMap<(&'a str, &'a str), Option<&'a str>>,
    /// The last day of its fiscal year (`MMDD`), as its source states it.
    pub year_end: Option<&'a str>,
    /// The SHA-256 of its facts file.
    pub digest: String,
    /// Whether its files were just fetched, rather than read from the kept copies: only then
    /// has the source been looked at.
    pub fetched: bool,
}

/// Stores a company's accounts in one transaction: filings and facts not there yet are added, its
/// figures are replaced.
///
/// # Errors
/// PostgreSQL refused; the company is then as it was.
pub fn store(
    client: &mut Client,
    catalog: &Catalog,
    company: &Company,
    reading: &Reading<'_>,
) -> Result<(), Error> {
    let accounts = &reading.accounts;
    let concepts = catalog.concept(client, &reading.labels)?;
    let mut wanted: BTreeSet<&str> = accounts.facts.iter().map(|f| f.unit).collect();
    wanted.extend(accounts.figures.iter().map(|f| f.unit.as_str()));
    let units = catalog.unit(client, &wanted)?;
    let concept = |taxonomy: &str, tag: &str| concepts.get(&(taxonomy.to_owned(), tag.to_owned())).copied();

    let mut tx = client.transaction()?;
    let filings = &accounts.filings;
    let urls: Vec<Option<String>> = filings
        .iter()
        .map(|f| {
            let number = company.cik.trim_start_matches('0');
            f.document.as_ref().map(|d| {
                format!(
                    "https://www.sec.gov/Archives/edgar/data/{number}/{}/{d}",
                    f.accession.replace('-', "")
                )
            })
        })
        .collect();
    tx.execute(
        "INSERT INTO fundamentals.filing (source, source_key, entity_id, form, report_date, filed_on, accepted_at, items, document_url)
         SELECT $1, key, $2, form, report, filed, accepted::timestamptz, items, url
           FROM unnest($3::text[], $4::text[], $5::date[], $6::date[], $7::text[], $8::text[], $9::text[]) AS f(key, form, report, filed, accepted, items, url)
         ON CONFLICT (source, source_key, entity_id) DO UPDATE SET report_date = coalesce(excluded.report_date, fundamentals.filing.report_date),
             accepted_at = coalesce(excluded.accepted_at, fundamentals.filing.accepted_at),
             document_url = coalesce(excluded.document_url, fundamentals.filing.document_url)
          WHERE fundamentals.filing.accepted_at IS NULL AND excluded.accepted_at IS NOT NULL",
        &[&SEC, &company.entity,
          &filings.iter().map(|f| f.accession.as_str()).collect::<Vec<_>>(), &filings.iter().map(|f| f.form.as_str()).collect::<Vec<_>>(),
          &filings.iter().map(|f| f.report_date).collect::<Vec<_>>(), &filings.iter().map(|f| f.filed).collect::<Vec<_>>(),
          &filings.iter().map(|f| f.accepted.as_deref()).collect::<Vec<_>>(), &filings.iter().map(|f| f.items.as_deref()).collect::<Vec<_>>(), &urls],
    )?;
    tx.batch_execute(
        "CREATE TEMP TABLE IF NOT EXISTS staged_filing (rank integer, key text) ON COMMIT DELETE ROWS;
         CREATE TEMP TABLE IF NOT EXISTS staged_fact (concept_id integer, unit_id integer, period_start date, period_end date, rank integer, value numeric) ON COMMIT DELETE ROWS;
         CREATE TEMP TABLE IF NOT EXISTS staged_figure (basis text, fiscal_year smallint, fiscal_quarter smallint, metric text, period_start date, period_end date,
             unit_id integer, value numeric, concept_id integer, rank integer, prior_rank integer, share_factor numeric, derivation text) ON COMMIT DELETE ROWS",
    )?;
    let mut text = String::new();
    for (rank, filing) in filings.iter().enumerate() {
        let _ = writeln!(text, "{rank}\t{}", field(&filing.accession));
    }
    copy_text(&mut tx, "COPY staged_filing FROM STDIN", &text)?;
    let day = |date: Option<Date>| date.map_or_else(|| "\\N".to_owned(), |d| d.to_string());
    text.clear();
    for f in &accounts.facts {
        if let (Some(concept), Some(unit)) = (concept(f.concept.0, f.concept.1), units.get(f.unit)) {
            let _ = writeln!(
                text,
                "{concept}\t{unit}\t{}\t{}\t{}\t{}",
                day(f.start),
                f.end,
                f.filing,
                field(f.value)
            );
        }
    }
    copy_text(&mut tx, "COPY staged_fact FROM STDIN", &text)?;
    text.clear();
    for served in &accounts.figures {
        let (m, f) = (served.metric, &served.figure);
        let tag = m.tags().find(|&(_, _, tier, priority)| (tier, priority) == f.tag);
        if let (Some(unit), Some(concept)) = (
            units.get(served.unit.as_str()),
            tag.and_then(|(taxonomy, tag, _, _)| concept(taxonomy, tag)),
        ) {
            let basis = if served.basis == Basis::First {
                "first"
            } else {
                "latest"
            };
            let prior = f
                .subtracted
                .map_or_else(|| "\\N".to_owned(), |rank| rank.to_string());
            let derivation = match served.derivation {
                Derivation::Reported => "reported",
                Derivation::Subtracted => "subtracted",
                Derivation::Released => "released",
                Derivation::Estimated => "estimated",
            };
            let factor = served
                .share_factor
                .map_or_else(|| "\\N".to_owned(), |factor| factor.to_string());
            let _ = writeln!(
                text,
                "{basis}\t{}\t{}\t{}\t{}\t{}\t{unit}\t{}\t{concept}\t{}\t{prior}\t{factor}\t{derivation}",
                f.year,
                f.quarter,
                m.name,
                day(f.start),
                f.end,
                f.value,
                f.filing
            );
        }
    }
    copy_text(&mut tx, "COPY staged_figure FROM STDIN", &text)?;
    tx.execute(
        "INSERT INTO fundamentals.fact (entity_id, concept_id, unit_id, period_start, period_end, filing_id, value)
         SELECT $1, s.concept_id, s.unit_id, s.period_start, s.period_end, f.filing_id, s.value
           FROM staged_fact s JOIN staged_filing k USING (rank)
           JOIN fundamentals.filing f ON f.source = $2 AND f.source_key = k.key AND f.entity_id = $1
         ON CONFLICT DO NOTHING",
        &[&company.entity, &SEC],
    )?;
    tx.execute(
        "DELETE FROM fundamentals.period_value WHERE entity_id = $1",
        &[&company.entity],
    )?;
    // Without the time of acceptance, a filing counts as known from the end of its day.
    tx.execute(
        "WITH filed AS (SELECT k.rank, f.filing_id, coalesce(f.accepted_at, (f.filed_on + 1)::timestamp AT TIME ZONE 'UTC') AS known_at
                          FROM staged_filing k JOIN fundamentals.filing f ON f.source = $2 AND f.source_key = k.key AND f.entity_id = $1)
         INSERT INTO fundamentals.period_value (entity_id, basis, fiscal_year, fiscal_quarter, metric, period_start, period_end, unit_id, value,
                                                derivation, concept_id, filing_id, prior_filing_id, known_at, share_factor)
         SELECT $1, s.basis, s.fiscal_year, s.fiscal_quarter, s.metric, s.period_start, s.period_end, s.unit_id, s.value,
                s.derivation, s.concept_id, f.filing_id, p.filing_id, greatest(f.known_at, p.known_at), s.share_factor
           FROM staged_figure s JOIN filed f USING (rank) LEFT JOIN filed p ON p.rank = s.prior_rank",
        &[&company.entity, &SEC],
    )?;
    let state = if accounts.facts.is_empty() {
        "no_data"
    } else {
        "loaded"
    };
    let year_end = reading
        .year_end
        .filter(|t| t.len() == 4 && t.bytes().all(|b| b.is_ascii_digit()));
    tx.execute(
        "UPDATE fundamentals.reporter SET state = $3, reporting_currency = $4, fiscal_year_end = $5, content_sha256 = $6, checked_at = CASE WHEN $7 THEN now() ELSE checked_at END, loaded_at = now(),
                attempts = 0, last_error = NULL WHERE source = $1 AND source_key = $2",
        &[&SEC, &company.cik, &state, &accounts.currency, &year_end, &reading.digest, &reading.fetched],
    )?;
    tx.commit()
}

/// Records that a company's load failed.
///
/// # Errors
/// PostgreSQL refused.
pub fn failed(client: &mut Client, company: &Company, why: &str) -> Result<(), Error> {
    client
        .execute(
            "UPDATE fundamentals.reporter SET state = CASE WHEN state = 'loaded' THEN state ELSE 'failed' END, attempts = attempts + 1, last_error = $3, checked_at = now()
              WHERE source = $1 AND source_key = $2",
            &[&SEC, &company.cik, &why],
        )
        .map(drop)
}
