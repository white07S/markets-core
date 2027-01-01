//! The universe and a company's accounts in PostgreSQL, on made-up companies. Needs
//! `MARKETS_TEST_DATABASE_URL`, a server where a database may be created; skipped without it.
#![expect(clippy::unwrap_used, reason = "the helpers of these tests may panic")]

use std::env;

use jiff::civil::date;
use market_fundamentals::store::{self, Catalog, Member};
use market_fundamentals::{accounts, screener, sec};
use postgres::{Client, Config, NoTls};

/// A database of its own with the reference-data schema, dropped with the value.
struct Scratch(Config, &'static str);

impl Scratch {
    fn create(name: &'static str) -> Option<Self> {
        let Ok(url) = env::var("MARKETS_TEST_DATABASE_URL") else {
            eprintln!("skipped: MARKETS_TEST_DATABASE_URL is unset");
            return None;
        };
        let server: Config = url.parse().unwrap();
        server
            .connect(NoTls)
            .unwrap()
            .batch_execute(&format!("CREATE DATABASE {name}"))
            .unwrap();
        let scratch = Self(server, name);
        scratch
            .client()
            .batch_execute(include_str!("../../../../sql/reference_data.sql"))
            .unwrap();
        Some(scratch)
    }

    fn client(&self) -> Client {
        self.0.clone().dbname(self.1).connect(NoTls).unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = self
            .0
            .connect(NoTls)
            .and_then(|mut c| c.batch_execute(&format!("DROP DATABASE {} WITH (FORCE)", self.1)));
    }
}

const SCREENER: &str = r#"{"data":{"rows":[
  {"symbol":"ZZA","name":"Zephyr Example Inc. Class A Common Stock","country":"United States","ipoyear":"2001","industry":"Tools","sector":"Industrials"},
  {"symbol":"ZZA^B ","name":"Zephyr Example Inc. 5% Preferred Stock Series B","country":"United States","ipoyear":"","industry":"","sector":""},
  {"symbol":"ZZBK","name":"Example Savings Bank Common Stock","country":"United States","ipoyear":"","industry":"","sector":"Finance"}]}}"#;
const TICKERS: &str = r#"{"fields":["cik","name","ticker","exchange"],"data":[[99990001,"Zephyr Example Inc.","ZZA","NYSE"],[99990001,"Zephyr Example Inc.","ZZA-PB","NYSE"]]}"#;
const SUBMISSIONS: &str = r#"{"name":"Zephyr Example Inc.","fiscalYearEnd":"1231","filings":{"files":[],"recent":{
  "accessionNumber":["0099990001-25-000001","0099990001-24-000002"],"filingDate":["2025-02-10","2024-11-05"],"reportDate":["2024-12-31","2024-09-30"],
  "acceptanceDateTime":["2025-02-10T21:01:00.000Z","2024-11-05T21:01:00.000Z"],"form":["10-K","10-Q"],"items":["",""],"primaryDocument":["k.htm","q.htm"]}}}"#;

fn facts(restated: &str) -> String {
    format!(
        r#"{{"cik":99990001,"entityName":"Zephyr Example Inc.","facts":{{"us-gaap":{{"Revenues":{{"label":"Revenues","description":null,"units":{{"USD":[
        {{"start":"2024-01-01","end":"2024-09-30","val":300,"accn":"0099990001-24-000002","fy":2024,"fp":"Q3","form":"10-Q","filed":"2024-11-05"}},
        {{"start":"2024-07-01","end":"2024-09-30","val":110,"accn":"0099990001-24-000002","fy":2024,"fp":"Q3","form":"10-Q","filed":"2024-11-05"}},
        {{"start":"2024-01-01","end":"2024-12-31","val":425.5,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"}}{restated}
        ]}}}},"Assets":{{"label":null,"units":{{"USD":[{{"end":"2024-12-31","val":900,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"}}]}}}}}}}}}}"#
    )
}

fn members() -> Vec<Member> {
    let tickers = sec::tickers(TICKERS.as_bytes()).unwrap();
    screener::parse(SCREENER.as_bytes())
        .unwrap()
        .into_iter()
        .map(|row| {
            let company = screener::sec_tickers(&row.symbol)
                .iter()
                .find_map(|t| tickers.get(t))
                .map(|r| (r.cik.clone(), r.name.clone()));
            Member {
                row,
                mic: "XNYS".to_owned(),
                company,
            }
        })
        .collect()
}

fn load(client: &mut Client, body: &str) {
    let company = store::due(client, &["0099990001".to_owned()], None, 9)
        .unwrap()
        .remove(0);
    let facts = sec::company_facts(body.as_bytes()).unwrap();
    let submissions: sec::Submissions = serde_json::from_str(SUBMISSIONS).unwrap();
    let read = accounts::read(
        &facts,
        &submissions,
        submissions.filings.recent.filings().collect(),
    );
    let labels = facts
        .facts
        .iter()
        .flat_map(|(t, c)| {
            c.iter()
                .map(move |(tag, x)| ((t.as_str(), tag.as_str()), x.label.as_deref()))
        })
        .collect();
    store::store(
        client,
        &Catalog::default(),
        &company,
        &read,
        &labels,
        Some("1231"),
        &"0".repeat(64),
    )
    .unwrap();
}

fn text(client: &mut Client, sql: &str) -> String {
    client
        .query_one(sql, &[])
        .unwrap()
        .get::<_, Option<String>>(0)
        .unwrap_or_default()
}

const FIGURES: &str = "SELECT string_agg(concat_ws(' ', basis, metric, fiscal_year, fiscal_quarter, value, derivation, known_at AT TIME ZONE 'UTC'), E'\n'
    ORDER BY metric, basis, fiscal_quarter) FROM fundamentals.period_value";

#[test]
fn a_universe_and_a_company_are_recorded_once_and_restated_in_place() {
    let Some(scratch) = Scratch::create("fundamentals_store_test") else {
        return;
    };
    let mut client = scratch.client();
    store::migrate(&mut client).unwrap();
    store::migrate(&mut client).unwrap();
    let day = date(2025, 3, 3);
    let digests = ("1".repeat(64), "2".repeat(64));
    for observed in [day, day, date(2025, 3, 4)] {
        store::record_universe(&mut client, &members(), observed, (&digests.0, &digests.1)).unwrap();
    }
    // Two symbols of one company, and a bank the SEC does not map.
    let seen = "SELECT concat_ws(' ', count(*), count(DISTINCT listing_id), count(DISTINCT p.entity_id), min(first_seen), max(last_seen), string_agg(kind, ',' ORDER BY symbol))
                  FROM fundamentals.universe_member m JOIN ref.listing l USING (listing_id) LEFT JOIN ref.instrument_party p USING (instrument_id)";
    assert_eq!(
        text(&mut client, seen),
        "3 3 1 2025-03-03 2025-03-04 common,preferred,common"
    );
    assert_eq!(
        text(&mut client, "SELECT count(*)::text FROM ref.legal_entity"),
        "1"
    );

    load(&mut client, &facts(""));
    let first = "first revenue 2024 0 425.5 reported 2025-02-10 21:01:00\nfirst revenue 2024 3 110 reported 2024-11-05 21:01:00\nfirst revenue 2024 4 125.5 subtracted 2025-02-10 21:01:00";
    let all = format!(
        "first assets 2024 4 900 reported 2025-02-10 21:01:00\nlatest assets 2024 4 900 reported 2025-02-10 21:01:00\n{first}\n{}",
        first.replace("first", "latest")
    );
    assert_eq!(text(&mut client, FIGURES), all);
    load(&mut client, &facts(""));
    assert_eq!(text(&mut client, FIGURES), all);
    assert_eq!(
        text(
            &mut client,
            "SELECT concat_ws(' ', (SELECT count(*) FROM fundamentals.fact), (SELECT count(*) FROM fundamentals.filing))"
        ),
        "4 2"
    );

    // A later filing restates the third quarter: both values stay, each on its basis. Its
    // submissions do not list it yet, so it counts as known from the end of the day it was filed.
    load(
        &mut client,
        &facts(
            r#",{"start":"2024-07-01","end":"2024-09-30","val":108,"accn":"0099990001-25-000009","fy":2025,"fp":"Q3","form":"10-Q","filed":"2025-11-04"}"#,
        ),
    );
    let now = text(&mut client, FIGURES);
    assert!(
        now.contains("first revenue 2024 3 110 reported 2024-11-05 21:01:00"),
        "{now}"
    );
    assert!(
        now.contains("latest revenue 2024 3 108 reported 2025-11-05 00:00:00"),
        "{now}"
    );
    assert_eq!(
        text(&mut client, "SELECT count(*)::text FROM fundamentals.fact"),
        "5"
    );
}
