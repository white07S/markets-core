//! Mapping responses without a network client.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test helpers outside #[test] functions; a failure is a failed test"
)]

use std::time::Duration;

use market_core::{
    Isin,
    resolution::{InstrumentClass, NameAnswer, NameRecord, NamingSource},
};
use market_ingest::{HttpError, OPENFIGI_URL, OpenFigi, OpenFigiError, OpenFigiLimits};

const ISIN: &str = "QZ4417020139";
const OTHER: &str = "QZ6629051745";

fn isin(text: &str) -> Isin {
    Isin::parse(text).unwrap()
}

fn lookup(response: &str) -> Result<NameRecord, OpenFigiError> {
    let mut adapter = OpenFigi::new(OPENFIGI_URL, |url: &str, body: &[u8]| {
        assert_eq!(url, "https://api.openfigi.com/v3/mapping");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(body).map_err(|_| HttpError("invalid job".into()))?,
            serde_json::json!([{"idType":"ID_ISIN","idValue":ISIN}])
        );
        Ok(response.as_bytes().to_vec())
    });
    adapter.lookup(&isin(ISIN))
}

fn named(name: &str, class: InstrumentClass) -> NameAnswer {
    NameAnswer::Named {
        name: name.into(),
        class,
        passed_over: Vec::new(),
    }
}

#[test]
fn keeps_vendor_fields_as_evidence_only() {
    let body = r#"[{"data":[{"name":"Example","exchCode":"XA","figi":"ZZG000ALDM17","marketSector":"Equity","securityType2":"Common Stock"},{"name":"Example","marketSector":"Equity","securityType2":"Common Stock"}]}]"#;
    let record = lookup(body).unwrap();
    assert_eq!(record.answer, named("Example", InstrumentClass::ShareClass));
    assert_eq!(record.source, "openfigi");
    assert_eq!(record.record_key, "ID_ISIN:QZ4417020139");
    // The job's own answer, byte for byte, not the whole response.
    assert_eq!(record.content, &body.as_bytes()[1..body.len() - 1]);
}

#[test]
fn unknown_is_distinct_from_failed_or_malformed() {
    for body in [r#"[{"warning":"No identifier found."}]"#, r#"[{"data":[]}]"#] {
        assert_eq!(lookup(body).unwrap().answer, NameAnswer::Unknown);
    }
    for body in ["", "[]", "[{},{}]", "[{}]", r#"[{"data":[{"name":" "}]}]"#] {
        assert!(
            matches!(lookup(body), Err(OpenFigiError::InvalidResponse)),
            "{body}"
        );
    }
    assert!(matches!(
        lookup(r#"[{"error":"retry"}]"#),
        Err(OpenFigiError::Job)
    ));
    let mut offline = OpenFigi::new(OPENFIGI_URL, |_: &str, _: &[u8]| Err(HttpError("offline".into())));
    assert!(matches!(
        offline.lookup(&isin(ISIN)),
        Err(OpenFigiError::Transport(_))
    ));
}

/// Listings that disagree on the name: the listing of the ISIN's home market, then London's,
/// then the first, as the Python collector chooses; the other names are kept.
#[test]
fn different_names_choose_the_home_market_then_london_then_the_first() {
    let chosen = |isin: &str, rows: &str| {
        let body = format!(r#"[{{"data":[{rows}]}}]"#);
        let mut adapter = OpenFigi::new(OPENFIGI_URL, |_: &str, _: &[u8]| Ok(body.as_bytes().to_vec()));
        adapter.lookup(&Isin::parse(isin).unwrap()).unwrap().answer
    };
    let named = |name: &str, others: &[&str]| NameAnswer::Named {
        name: name.into(),
        class: InstrumentClass::Other,
        passed_over: others.iter().map(|other| (*other).to_owned()).collect(),
    };
    // No home market for QZ: London's listing.
    assert_eq!(
        chosen(
            ISIN,
            r#"{"name":"B","exchCode":"US"},{"name":"A","exchCode":"LN"},{"name":"B"}"#
        ),
        named("A", &["B"])
    );
    // Neither: the first listing.
    assert_eq!(
        chosen(
            ISIN,
            r#"{"name":"B","exchCode":"GY"},{"name":"A","exchCode":"US"},{"name":"C"}"#
        ),
        named("B", &["A", "C"])
    );
    // A German ISIN: Xetra's listing (GY) before London's.
    assert_eq!(
        chosen(
            "DE0000000009",
            r#"{"name":"A","exchCode":"LN"},{"name":"B","exchCode":"GY"}"#
        ),
        named("B", &["A"])
    );
    assert_eq!(
        chosen(
            "US0000000002",
            r#"{"name":"A","exchCode":"LN"},{"name":"B","exchCode":"US"}"#
        ),
        named("B", &["A"])
    );
}

#[test]
fn the_class_is_what_every_listing_agrees_on() {
    let class = |rows: &str| match lookup(&format!(r#"[{{"data":[{rows}]}}]"#)).unwrap().answer {
        NameAnswer::Named { class, .. } => class,
        other @ (NameAnswer::Unknown | NameAnswer::Conflicting(_)) => panic!("{other:?}"),
    };
    let row = |sector: &str, kind: &str| {
        format!(r#"{{"name":"N","marketSector":"{sector}","securityType2":"{kind}"}}"#)
    };
    assert_eq!(class(&row("Equity", "Common Stock")), InstrumentClass::ShareClass);
    assert_eq!(class(&row("Equity", "Preference")), InstrumentClass::ShareClass);
    assert_eq!(class(&row("Equity", "Mutual Fund")), InstrumentClass::FundUnit);
    assert_eq!(class(&row("Corp", "Corp")), InstrumentClass::Debt);
    assert_eq!(class(&row("Govt", "Govt")), InstrumentClass::Debt);
    assert_eq!(class(&row("Index", "Index")), InstrumentClass::Index);
    assert_eq!(class(&row("Equity", "Option")), InstrumentClass::Other);
    assert_eq!(
        class(&row("Equity", "Depositary Receipt")),
        InstrumentClass::Other
    );
    assert_eq!(class(r#"{"name":"N"}"#), InstrumentClass::Other);
    let mixed = format!(
        "{},{}",
        row("Equity", "Common Stock"),
        row("Equity", "Mutual Fund")
    );
    assert_eq!(class(&mixed), InstrumentClass::Other);
}

/// Several ISINs in one request, one answer each in order; a failed job fails only its ISIN.
#[test]
fn many_isins_go_in_one_request() {
    let mut requests = 0;
    let mut adapter = OpenFigi::new("http://127.0.0.1:9/v3/mapping", |url: &str, body: &[u8]| {
        requests += 1;
        assert_eq!(url, "http://127.0.0.1:9/v3/mapping");
        let jobs: serde_json::Value = serde_json::from_slice(body).unwrap();
        assert_eq!(
            jobs,
            serde_json::json!([{"idType":"ID_ISIN","idValue":ISIN},{"idType":"ID_ISIN","idValue":OTHER}])
        );
        Ok(br#"[ {"data":[{"name":"Example"}]} , {"error":"Too many jobs"} ]"#.to_vec())
    });
    let answers = adapter.lookup_many(&[isin(ISIN), isin(OTHER)]).unwrap();
    drop(adapter);
    assert_eq!(requests, 1);
    let [first, second] = <[_; 2]>::try_from(answers).unwrap();
    let first = first.unwrap();
    assert_eq!(first.answer, named("Example", InstrumentClass::Other));
    assert_eq!(first.content, br#"{"data":[{"name":"Example"}]}"#);
    assert!(matches!(second, Err(OpenFigiError::Job)));

    // An answer count that does not match the jobs fails the request.
    let mut short = OpenFigi::new(OPENFIGI_URL, |_: &str, _: &[u8]| Ok(b"[{\"data\":[]}]".to_vec()));
    assert!(matches!(
        short.lookup_many(&[isin(ISIN), isin(OTHER)]),
        Err(OpenFigiError::InvalidResponse)
    ));
}

#[test]
fn the_limits_follow_the_key() {
    assert_eq!(
        OpenFigiLimits::new(false),
        OpenFigiLimits {
            batch: 10,
            interval: Duration::from_millis(2400)
        }
    );
    assert_eq!(
        OpenFigiLimits::new(true),
        OpenFigiLimits {
            batch: 100,
            interval: Duration::from_millis(240)
        }
    );
}
