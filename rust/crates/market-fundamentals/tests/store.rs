//! The universe and a company's accounts in PostgreSQL, on made-up companies. Needs
//! `MARKETS_TEST_DATABASE_URL`, a server where a database may be created; skipped without it.
#![expect(clippy::unwrap_used, reason = "the helpers of these tests may panic")]

use std::env;
use std::sync::{Mutex, PoisonError};

use jiff::civil::date;
use market_fundamentals::store::{self, Catalog, Member, Reading, UniverseError, Which};
use market_fundamentals::{accounts, screener, sec};
use postgres::{Client, Config, NoTls};

/// A database of its own with the reference-data schema, dropped with the value.
struct Scratch(Config, &'static str);

/// The reference-data schema creates a role, which every database of the server shares: two tests
/// applying it at once would meet on that role.
static APPLYING: Mutex<()> = Mutex::new(());

impl Scratch {
    fn create(name: &'static str) -> Option<Self> {
        let _turn = APPLYING.lock().unwrap_or_else(PoisonError::into_inner);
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
        ]}}}},"Assets":{{"label":null,"units":{{"USD":[{{"end":"2025-03-31","val":901,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"}},{{"end":"2024-12-31","val":900,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"}}]}}}}}}}}}}"#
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
    load_as(client, body, true);
}

fn load_as(client: &mut Client, body: &str, fetched: bool) {
    let which = Which::Only(vec!["0099990001".to_owned()]);
    let company = store::companies(client, &which, 9).unwrap().remove(0);
    let facts = sec::company_facts(body.as_bytes()).unwrap();
    let submissions: sec::Submissions = serde_json::from_str(SUBMISSIONS).unwrap();
    let filings = submissions.filings.recent.filings().collect();
    let reading = Reading {
        accounts: accounts::read(&facts, &submissions, filings),
        labels: facts
            .facts
            .iter()
            .flat_map(|(t, c)| {
                c.iter()
                    .map(move |(tag, x)| ((t.as_str(), tag.as_str()), x.label.as_deref()))
            })
            .collect(),
        year_end: Some("1231"),
        digest: "0".repeat(64),
        fetched,
    };
    let catalog = Catalog::read(client).unwrap();
    store::store(client, &catalog, &company, &reading).unwrap();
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

    // Read from the kept files, the source itself was not looked at: due at the next refresh, and
    // not before one is asked for.
    let due = |client: &mut Client, days| store::companies(client, &Which::Due(days), 9).unwrap().len();
    assert_eq!(due(&mut client, None), 1);
    load_as(&mut client, &facts(""), false);
    assert_eq!((due(&mut client, None), due(&mut client, Some(1))), (0, 1));
    load(&mut client, &facts(""));
    assert_eq!((due(&mut client, None), due(&mut client, Some(1))), (0, 0));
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
        "5 2"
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
        "6"
    );
}

#[test]
fn a_symbol_that_changes_company_or_market_or_leaves_ends_its_listing() {
    let Some(scratch) = Scratch::create("fundamentals_universe_test") else {
        return;
    };
    let mut client = scratch.client();
    store::migrate(&mut client).unwrap();
    let digests = ("1".repeat(64), "2".repeat(64));
    let digests = (digests.0.as_str(), digests.1.as_str());
    let first = members();
    for day in [date(2025, 3, 3), date(2025, 3, 4)] {
        store::record_universe(&mut client, &first, day, digests).unwrap();
    }
    // ZZA passes to another registrant, ZZBK moves to Nasdaq, and the preferred is gone.
    let later: Vec<Member> = first
        .iter()
        .filter(|m| m.row.symbol != "ZZA^B")
        .cloned()
        .map(|mut m| {
            if m.row.symbol == "ZZA" {
                m.company = Some(("0099990002".to_owned(), "Second Example Corp".to_owned()));
            } else {
                m.mic = "XNAS".to_owned();
            }
            m
        })
        .collect();
    let lines = "SELECT string_agg(concat_ws(' ', d.value, v.mic, p.valid, p.end_reason), E'\n' ORDER BY d.value, p.valid)
        FROM ref.listing_period p JOIN ref.listing l USING (listing_id) JOIN ref.venue v USING (venue_id)
        JOIN ref.identifier d ON d.listing_id = p.listing_id AND d.scheme = 'ticker' AND upper_inf(d.known) AND d.valid = p.valid
       WHERE upper_inf(p.known)";
    for _ in 0..2 {
        store::record_universe(&mut client, &later, date(2025, 3, 20), digests).unwrap();
        assert_eq!(
            text(&mut client, lines),
            "ZZA XNYS [2025-03-03,2025-03-20) other\nZZA XNYS [2025-03-20,)\nZZA^B XNYS [2025-03-03,2025-03-05)\n\
             ZZBK XNYS [2025-03-03,2025-03-20) moved\nZZBK XNAS [2025-03-20,)"
        );
    }
    // The bank's security is the same one on its new market; the new registrant's is another.
    let count =
        "SELECT concat_ws(' ', (SELECT count(*) FROM ref.instrument), (SELECT count(*) FROM ref.listing))";
    assert_eq!(text(&mut client, count), "4 5");
    let issuer = "SELECT string_agg(c.value, ',') FROM fundamentals.universe_member m JOIN ref.listing l USING (listing_id)
        JOIN ref.instrument_party i USING (instrument_id) JOIN ref.identifier c ON c.entity_id = i.entity_id AND c.scheme = 'cik'
       WHERE m.symbol = 'ZZA' AND m.last_seen = '2025-03-20'";
    assert_eq!(text(&mut client, issuer), "0099990002");
    let earlier = store::record_universe(&mut client, &first, date(2025, 3, 5), digests);
    assert!(matches!(earlier, Err(UniverseError::Earlier { .. })));
    // Back after its gap: the same security on a new line.
    store::record_universe(&mut client, &first[1..2], date(2025, 3, 21), digests).unwrap();
    assert_eq!(text(&mut client, count), "4 6");
}

const SPLIT: &str = r#"{"cik":99990001,"entityName":"Zephyr Example Inc.","facts":{"us-gaap":{
  "EarningsPerShareDiluted":{"label":null,"units":{"USD/shares":[
    {"start":"2024-07-01","end":"2024-09-30","val":3.00,"accn":"0099990001-24-000002","fy":2024,"fp":"Q3","form":"10-Q","filed":"2024-11-05"},
    {"start":"2024-07-01","end":"2024-09-30","val":1.00,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"},
    {"start":"2024-01-01","end":"2024-12-31","val":4.10,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"}]}},
  "WeightedAverageNumberOfDilutedSharesOutstanding":{"label":null,"units":{"shares":[
    {"start":"2024-07-01","end":"2024-09-30","val":50,"accn":"0099990001-24-000002","fy":2024,"fp":"Q3","form":"10-Q","filed":"2024-11-05"},
    {"start":"2024-07-01","end":"2024-09-30","val":150,"accn":"0099990001-25-000001","fy":2024,"fp":"FY","form":"10-K","filed":"2025-02-10"}]}},
  "NetIncomeLoss":{"label":null,"units":{"USD":[
    {"start":"2024-07-01","end":"2024-09-30","val":150,"accn":"0099990001-24-000002","fy":2024,"fp":"Q3","form":"10-Q","filed":"2024-11-05"}]}}}}}"#;

#[test]
fn figures_per_share_carry_the_factor_of_later_splits() {
    let Some(scratch) = Scratch::create("fundamentals_split_test") else {
        return;
    };
    let mut client = scratch.client();
    store::migrate(&mut client).unwrap();
    let digests = ("1".repeat(64), "2".repeat(64));
    store::record_universe(
        &mut client,
        &members(),
        date(2025, 3, 3),
        (&digests.0, &digests.1),
    )
    .unwrap();
    load(&mut client, SPLIT);
    let figures = "SELECT string_agg(concat_ws(' ', metric, basis, value, coalesce(share_factor::text, '-')), ', ' ORDER BY metric, basis)
                     FROM fundamentals.period_value WHERE fiscal_quarter = 3";
    assert_eq!(
        text(&mut client, figures),
        "eps_diluted first 3.00 3, eps_diluted latest 1.00 1, net_income first 150 -, net_income latest 150 -, \
         shares_diluted first 50 3, shares_diluted latest 150 1"
    );
    // How a figure was had is one of four ways.
    let mut derive = |how: &str| {
        let sql =
            format!("UPDATE fundamentals.period_value SET derivation = '{how}' WHERE metric = 'eps_diluted'");
        client.execute(&sql, &[]).is_ok()
    };
    assert!(derive("released") && derive("estimated"));
    assert!(!derive("guessed"));
}
