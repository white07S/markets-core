//! The `FeedAdapter` contract, run against the DMD adapter over a scripted HTTP fake and against
//! an in-memory feed of the kind a scheduler test uses. No test touches the network.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test helpers outside #[test] functions; a failed unwrap or index is a failed test, and counts are small"
)]

use std::cell::RefCell;
use std::collections::BTreeMap;

use market_core::{FileName, FileVersionId};
use market_ingest::{
    Discovery, Dmd, DmdError, FeedAdapter, FileDate, FileError, HttpError, HttpGet, Listing, ParsedFile,
    dmd_feed, parse,
};

const API: &str = "https://dmd.example.com/api/web";
const PRE_FILE: &str = "XLON-pre-2026-01-05T10_00.csv";
const CSV: &str = "distributionTime;sourceVenue;instrumentId;instrumentIdentificationCode;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize\n\
2026-01-05T10:00:01Z;1;101;ZZ0000000016;10;5;11;5\n\
\n\
2026-01-05T10:00:02Z;1;101;;10;5;11;5\n";

/// Answers each URL from a script and records the URLs asked for.
struct Scripted {
    answers: BTreeMap<String, Result<Vec<u8>, HttpError>>,
    asked: RefCell<Vec<String>>,
}

impl Scripted {
    fn new(answers: &[(&str, Result<&[u8], &str>)]) -> Self {
        Self {
            answers: answers
                .iter()
                .map(|&(url, answer)| {
                    let answer = answer.map(<[u8]>::to_vec).map_err(|e| HttpError(e.to_owned()));
                    (url.to_owned(), answer)
                })
                .collect(),
            asked: RefCell::new(Vec::new()),
        }
    }
}

impl HttpGet for Scripted {
    fn get(&self, url: &str) -> Result<Vec<u8>, HttpError> {
        self.asked.borrow_mut().push(url.to_owned());
        self.answers
            .get(url)
            .cloned()
            .unwrap_or_else(|| Err(HttpError(format!("404 from {url}"))))
    }
}

fn catalogue() -> String {
    format!(
        r#"{{"result":{{"initialPayloadResponse":{{"fileDetails":{{
            "LSE Pre-Trade Documents":[
                {{"fileName":"{PRE_FILE}","fileKey":"k%3D1","fileDate":"2026-01-05"}},
                {{"fileName":"{PRE_FILE}","fileKey":"k%3D1","fileDate":"2026-01-05"}}
            ],
            "LSE Post-Trade Documents":[
                {{"fileName":"XLON-post-2026-01-05T10_00.csv","fileKey":"k2","fileDate":"2026-01-05"}}
            ]}}}}}}}}"#
    )
}

fn dmd(file: Result<&'static [u8], &'static str>) -> Dmd<Scripted> {
    let catalogue = catalogue();
    let http = Scripted::new(&[
        (&format!("{API}/files"), Ok(catalogue.as_bytes())),
        (
            &format!("{API}/download?fileName=k%3D1"),
            Ok(br#"{"result":{"preSignedUrl":"https://bucket.example.com/f?sig=secret"}}"#),
        ),
        ("https://bucket.example.com/f?sig=secret", file),
    ]);
    Dmd::new(&format!("{API}/"), &dmd_feed("lse-pre").unwrap(), http).unwrap()
}

/// An in-memory feed: lists its files and returns their bytes.
struct Memory {
    files: Vec<(Listing, Vec<u8>)>,
    feed: market_ingest::Feed,
}

#[derive(Debug)]
struct Missing;

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no such file")
    }
}

impl std::error::Error for Missing {}

impl FeedAdapter for Memory {
    type Error = Missing;

    fn discover(&self) -> Result<Discovery, Missing> {
        Ok(Discovery {
            listings: self.files.iter().map(|(listing, _)| listing.clone()).collect(),
            archives: 0,
        })
    }

    fn fetch(&self, listing: &Listing) -> Result<Vec<u8>, Missing> {
        self.files
            .iter()
            .find(|(l, _)| l == listing)
            .map(|(_, bytes)| bytes.clone())
            .ok_or(Missing)
    }

    fn parse(&self, _name: &FileName, version: FileVersionId, bytes: &[u8]) -> Result<ParsedFile, FileError> {
        parse(&self.feed, version, bytes)
    }
}

fn memory() -> Memory {
    Memory {
        files: vec![(
            Listing {
                name: FileName::parse(PRE_FILE).unwrap(),
                date: FileDate::parse("2026-01-05").unwrap(),
                key: "a".to_owned(),
            },
            CSV.as_bytes().to_vec(),
        )],
        feed: dmd_feed("lse-pre").unwrap().feed().unwrap(),
    }
}

/// The clauses written on `FeedAdapter`, for an adapter that lists one file whose bytes are `CSV`.
fn contract<A: FeedAdapter>(adapter: &A) {
    let listings = adapter.discover().unwrap().listings;
    for (i, listing) in listings.iter().enumerate() {
        assert!(
            !listings.iter().skip(i + 1).any(|other| other == listing),
            "listed twice: {listing:?}"
        );
    }
    let [listing] = listings.as_slice() else {
        panic!("one file expected: {listings:?}")
    };
    let bytes = adapter.fetch(listing).unwrap();
    assert_eq!(bytes, CSV.as_bytes());
    let version = FileVersionId::new(3).unwrap();
    let parsed = adapter.parse(&listing.name, version, &bytes).unwrap();
    assert_eq!(
        adapter.parse(&listing.name, version, &bytes).unwrap(),
        parsed,
        "deterministic"
    );
    // Two non-empty data lines: one event, one refused row; the empty line is neither.
    assert_eq!((parsed.events.len(), parsed.rejections.len()), (1, 1));
    assert_eq!(parsed.events[0].line().get(), 1);
    assert_eq!(parsed.rejections[0].line.get(), 3);
}

#[test]
fn the_dmd_adapter_keeps_the_contract() {
    let adapter = dmd(Ok(CSV.as_bytes()));
    contract(&adapter);
}

#[test]
fn the_in_memory_feed_keeps_the_contract() {
    contract(&memory());
}

#[test]
fn a_failed_or_empty_download_is_an_error_without_the_signed_query() {
    let listing = Listing {
        name: FileName::parse(PRE_FILE).unwrap(),
        date: FileDate::parse("2026-01-05").unwrap(),
        key: "k%3D1".to_owned(),
    };
    assert_eq!(
        dmd(Ok(b"")).fetch(&listing),
        Err(DmdError::Empty(listing.name.clone()))
    );
    let error = dmd(Err("503 from https://bucket.example.com/f"))
        .fetch(&listing)
        .unwrap_err();
    assert!(!error.to_string().contains("secret"), "{error}");
}

/// Review finding: a download response of the wrong shape is refused without quoting it, since
/// it may hold the signed link.
#[test]
fn a_malformed_download_response_does_not_quote_the_signed_link() {
    let listing = Listing {
        name: FileName::parse(PRE_FILE).unwrap(),
        date: FileDate::parse("2026-01-05").unwrap(),
        key: "k%3D1".to_owned(),
    };
    for body in [
        &br#"{"result":"https://bucket.example.com/f?sig=secret"}"#[..],
        br#"{"result":{"preSignedUrl":["https://bucket.example.com/f?sig=secret"]}}"#,
        br#"{"result":{"preSignedUrl":"https://bucket.example.com/f?sig=secret""#,
    ] {
        let http = Scripted::new(&[(&format!("{API}/download?fileName=k%3D1"), Ok(body))]);
        let adapter = Dmd::new(API, &dmd_feed("lse-pre").unwrap(), http).unwrap();
        let error = adapter.fetch(&listing).unwrap_err();
        assert!(matches!(error, DmdError::Response(_)), "{error:?}");
        assert!(!format!("{error} {error:?}").contains("secret"), "{error:?}");
    }
}

#[test]
fn the_download_asks_for_the_unescaped_key() {
    let adapter = dmd(Ok(CSV.as_bytes()));
    let listing = adapter.discover().unwrap().listings.remove(0);
    assert_eq!(listing.key, "k%3D1");
    adapter.fetch(&listing).unwrap();
}

#[test]
fn a_catalogue_that_is_not_the_expected_json_is_an_error() {
    let http = Scripted::new(&[(&format!("{API}/files"), Ok(br#"{"result":{}}"#))]);
    let adapter = Dmd::new(API, &dmd_feed("lse-pre").unwrap(), http).unwrap();
    assert!(matches!(adapter.discover(), Err(DmdError::Response(_))));
}

#[test]
fn a_catalogue_date_that_is_not_yyyy_mm_dd_is_an_error() {
    let catalogue = format!(
        r#"{{"result":{{"initialPayloadResponse":{{"fileDetails":{{"LSE Pre-Trade Documents":[
            {{"fileName":"{PRE_FILE}","fileKey":"k","fileDate":"../2026-01-05"}}]}}}}}}}}"#
    );
    let http = Scripted::new(&[(&format!("{API}/files"), Ok(catalogue.as_bytes()))]);
    let adapter = Dmd::new(API, &dmd_feed("lse-pre").unwrap(), http).unwrap();
    assert!(matches!(adapter.discover(), Err(DmdError::Date(date)) if date == "../2026-01-05"));
}

#[test]
fn daily_archives_are_counted_and_not_listed() {
    let catalogue = r#"{"result":{"initialPayloadResponse":{"fileDetails":{"LSE Pre-Trade Documents":[
        {"fileName":"XLON-pre-2026-01-05.csv.gz","fileKey":"a1","fileDate":"2026-01-05"},
        {"fileName":"XLON-pre-2026-01-05T10_00.csv","fileKey":"m1","fileDate":"2026-01-05"},
        {"fileName":"XLON-pre-2026-01-06T09_00.csv","fileKey":"m2","fileDate":"2026-01-06"},
        {"fileName":"XLON-pre-2026-01-06.csv.gz","fileKey":"a2","fileDate":"2026-01-06"}
    ]}}}}"#;
    let http = Scripted::new(&[(&format!("{API}/files"), Ok(catalogue.as_bytes()))]);
    let adapter = Dmd::new(API, &dmd_feed("lse-pre").unwrap(), http).unwrap();
    let discovery = adapter.discover().unwrap();
    let names: Vec<&str> = discovery.listings.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(
        names,
        ["XLON-pre-2026-01-05T10_00.csv", "XLON-pre-2026-01-06T09_00.csv"]
    );
    assert_eq!(discovery.archives, 2);
}

/// Only `<MIC>-<pre|post>-<YYYY-MM-DD>.csv.gz` is an archive; any other compressed name is
/// listed, so the parser refuses it visibly.
#[test]
fn only_a_daily_archive_name_is_left_out() {
    let catalogue = r#"{"result":{"initialPayloadResponse":{"fileDetails":{"LSE Pre-Trade Documents":[
        {"fileName":"XLON-pre-2026-01-05.csv.gz","fileKey":"a1","fileDate":"2026-01-05"},
        {"fileName":"XLON-pre-2026-01-05T10_01.csv.gz","fileKey":"g1","fileDate":"2026-01-05"},
        {"fileName":"notes.gz","fileKey":"g2","fileDate":"2026-01-05"},
        {"fileName":"XLON-pre-2026-02-30.csv.gz","fileKey":"g3","fileDate":"2026-01-05"}
    ]}}}}"#;
    let http = Scripted::new(&[(&format!("{API}/files"), Ok(catalogue.as_bytes()))]);
    let adapter = Dmd::new(API, &dmd_feed("lse-pre").unwrap(), http).unwrap();
    let discovery = adapter.discover().unwrap();
    let names: Vec<&str> = discovery.listings.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "XLON-pre-2026-01-05T10_01.csv.gz",
            "notes.gz",
            "XLON-pre-2026-02-30.csv.gz"
        ]
    );
    assert_eq!(discovery.archives, 1);
}

#[test]
fn the_dmd_adapter_parses_only_minute_files_of_its_kind() {
    let adapter = dmd(Ok(CSV.as_bytes()));
    let version = FileVersionId::new(1).unwrap();
    for name in ["XLON-post-2026-01-05T10_00.csv", "XLON-pre-2026-01-05.csv.gz"] {
        assert_eq!(
            adapter.parse(&FileName::parse(name).unwrap(), version, CSV.as_bytes()),
            Err(FileError::Name(name.to_owned()))
        );
    }
}

/// Review finding: every DMD feed reads the layout it publishes. Turquoise Europe post-trade
/// files carry the EU heading, which has no book id.
#[test]
fn every_dmd_feed_reads_the_layout_it_publishes() {
    const PRE: &str = "distributionTime;instrumentId;sourceVenue;bidLimitPrice;bidLimitSize;offerLimitPrice;offerLimitSize;instrumentIdentificationCode";
    const UK: &str = "distributionTime;sourceVenue;instrumentId;transactionIdentificationCode;mifidPrice;mifidQuantity;tradingDateAndTime;instrumentIdentificationCodeType;instrumentIdentificationCode;priceNotation;priceCurrency;notionalAmount;notionalCurrency;venueOfExecution;publicationDateAndTime;mifidFlags";
    const EU: &str = "Trading date and time;Instrument identification code;Price;Price currency;Price notation;Quantity;Venue of execution;Publication date and time;Venue of Publication;Transaction identification code;Flags;Trading systems";
    let version = FileVersionId::new(1).unwrap();
    for (id, header) in [
        ("lse-pre", PRE),
        ("trq-uk-pre", PRE),
        ("trq-eu-pre", PRE),
        ("lse-post", UK),
        ("trq-uk-post", UK),
        ("echo-uk-post", UK),
        ("trq-eu-post", EU),
        ("echo-eu-post", EU),
    ] {
        let feed = dmd_feed(id).unwrap().feed().unwrap();
        assert!(
            parse(&feed, version, header.as_bytes()).is_ok(),
            "{id}: {:?}",
            parse(&feed, version, header.as_bytes())
        );
    }
}
