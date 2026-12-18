//! Mapping responses without a network client.

use market_core::{
    Isin,
    resolution::{NameRecord, NamingSource},
};
use market_ingest::{HttpError, OpenFigi, OpenFigiError};

fn lookup(response: &str) -> Result<NameRecord, OpenFigiError> {
    let mut adapter = OpenFigi(|url: &str, body: &[u8]| {
        assert_eq!(url, "https://api.openfigi.com/v3/mapping");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(body).map_err(|_| HttpError("invalid job".into()))?,
            serde_json::json!([{"idType":"ID_ISIN","idValue":"QZ4417020139"}])
        );
        Ok(response.as_bytes().to_vec())
    });
    adapter.lookup(&Isin::parse("QZ4417020139").map_err(|_| OpenFigiError::InvalidResponse)?)
}

#[test]
fn keeps_vendor_fields_as_evidence_only() {
    let body = r#"[{"data":[{"name":"Example","exchCode":"XA","figi":"ZZG000ALDM17"},{"name":"Example"}]}]"#;
    let record = lookup(body).unwrap();
    assert_eq!(record.name.as_deref(), Some("Example"));
    assert_eq!(record.source, "openfigi");
    assert_eq!(record.record_key, "ID_ISIN:QZ4417020139");
    assert_eq!(record.content, body.as_bytes());
}

#[test]
fn unknown_is_distinct_from_failed_or_inconsistent() {
    for body in [r#"[{"warning":"No identifier found."}]"#, r#"[{"data":[]}]"#] {
        assert_eq!(lookup(body).unwrap().name, None);
    }
    for body in [
        "",
        "[]",
        "[{},{}]",
        "[{}]",
        r#"[{"data":[{"name":" "}]}]"#,
        r#"[{"data":[{"name":"A"},{"name":"B"}]}]"#,
    ] {
        assert!(matches!(lookup(body), Err(OpenFigiError::InvalidResponse)));
    }
    assert!(matches!(
        lookup(r#"[{"error":"retry"}]"#),
        Err(OpenFigiError::Job)
    ));
    let mut offline = OpenFigi(|_: &str, _: &[u8]| Err(HttpError("offline".into())));
    assert!(matches!(
        offline.lookup(&Isin::parse("QZ4417020139").unwrap()),
        Err(OpenFigiError::Transport(_))
    ));
}
