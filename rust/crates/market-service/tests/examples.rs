//! The configuration files of the repository, read by the engine as the Python programs read
//! them (`python/tests/test_settings.py` checks the same files against the schema), and the
//! Compose smoke test's stand-in feed, which the engine must take in without a refused row.
#![allow(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] functions; a failed unwrap is a failed test"
)]

use std::fs;
use std::path::{Path, PathBuf};

use market_core::FileVersionId;
use market_service::Settings;

fn repository(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(path)
}

#[test]
fn the_full_example_sets_the_engines_options() {
    let env = |name: &str| match name {
        "MARKETS_DATABASE_PASSWORD" => Some("example".to_owned()),
        "S3_ACCESS_KEY_ID" => Some("example-access".to_owned()),
        "S3_SECRET_ACCESS_KEY" => Some("example-secret".to_owned()),
        "OPENFIGI_API_KEY" => Some("example-key".to_owned()),
        _ => None,
    };
    let settings = Settings::load(&repository("examples/full.toml"), None, env).unwrap();
    // [s3], with the keys from the variables it names: the bucket originals are uploaded to.
    let s3 = settings.s3.as_ref().unwrap();
    assert_eq!(
        (s3.endpoint.as_str(), s3.bucket.as_str(), s3.region.as_str()),
        ("https://storage.example.com", "example-originals", "us-east-1")
    );
    assert_eq!(
        (s3.access_key_id.as_str(), s3.secret_access_key.as_str()),
        ("example-access", "example-secret")
    );
    assert_eq!(settings.names.url, "https://openfigi.example.com/v3/mapping");
    assert_eq!(settings.names.key.as_deref(), Some("example-key"));
    assert_eq!(settings.listen.to_string(), "0.0.0.0:9100");
    assert_eq!(settings.database.get_dbname(), Some("markets"));
    assert_eq!(
        settings.database.get_ssl_mode(),
        postgres::config::SslMode::Require
    );
    assert_eq!(settings.database.get_password(), Some(&b"example"[..]));
    let debug = format!("{settings:?}");
    assert!(
        !debug.contains("example-secret") && !debug.contains("example-access"),
        "{debug}"
    );
    // database.ca_file, read at start: its one certificate is the only root.
    assert_eq!(settings.database_ca.map(|roots| roots.len()), Some(1));
    // Without the variable it names, it is refused.
    let error = Settings::load(&repository("examples/full.toml"), None, |_| None).unwrap_err();
    assert!(error.0.contains("database.password_env"), "{error}");
}

#[test]
fn every_example_and_smoke_configuration_loads() {
    for path in [
        "examples/minimal.toml",
        "examples/compose.toml",
        "ci/smoke/bundled-db.toml",
        "ci/smoke/external-db.toml",
    ] {
        Settings::load(&repository(path), None, |_| None).unwrap();
    }
    let compose = Settings::load(&repository("examples/compose.toml"), None, |_| None).unwrap();
    assert_eq!(compose.listen.to_string(), "0.0.0.0:8100");
    assert_eq!(compose.names.url, "https://api.openfigi.com/v3/mapping");
    assert_eq!(compose.names.key, None);
    // The smoke test appends ci/smoke/s3.toml where the profile s3 runs.
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("markets.toml");
    let text = [
        fs::read_to_string(repository("ci/smoke/bundled-db.toml")).unwrap(),
        fs::read_to_string(repository("ci/smoke/s3.toml")).unwrap(),
    ]
    .concat();
    fs::write(&config, text).unwrap();
    let keys = |name: &str| name.starts_with("S3_").then(|| "smoke".to_owned());
    let with_s3 = Settings::load(&config, None, keys).unwrap();
    assert_eq!(with_s3.s3.unwrap().endpoint, "http://s3:7070");
}

#[test]
fn the_smoke_feed_parses_without_a_refused_row() {
    for (feed, name) in [
        ("lse-pre", "XLON-pre-2026-01-05T10_00.csv"),
        ("lse-post", "XLON-post-2026-01-05T10_01.csv"),
    ] {
        let bytes = fs::read(repository("ci/smoke/feed").join(name)).unwrap();
        let feed = market_ingest::dmd_feed(feed).unwrap().feed().unwrap();
        let parsed = market_ingest::parse(&feed, FileVersionId::new(1).unwrap(), &bytes).unwrap();
        assert!(!parsed.events.is_empty(), "{name}: {:?}", parsed.rejections);
        assert!(parsed.rejections.is_empty(), "{name}: {:?}", parsed.rejections);
    }
}

#[test]
fn a_ca_file_is_read_at_start_and_refused_naming_the_option() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("markets.toml");
    let load = |url: &str, ca: &str| {
        fs::write(
            &config,
            format!("[database]\nurl = \"{url}\"\nca_file = \"{ca}\"\n"),
        )
        .unwrap();
        Settings::load(&config, None, |_| None).map_err(|error| error.0)
    };
    let url = "postgresql://markets@db.example.com/markets";
    fs::copy(repository("examples/database-ca.pem"), dir.path().join("ca.pem")).unwrap();
    // Relative to the configuration file.
    assert_eq!(load(url, "ca.pem").unwrap().database_ca.unwrap().len(), 1);
    fs::write(dir.path().join("empty.pem"), "no certificate here\n").unwrap();
    fs::write(
        dir.path().join("broken.pem"),
        "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
    )
    .unwrap();
    for (url, ca, says) in [
        (url, "missing.pem", "database.ca_file: cannot read "),
        (url, "empty.pem", "database.ca_file: "),
        (url, "broken.pem", "database.ca_file: "),
        (
            "postgresql://markets@db.example.com/markets?sslmode=disable",
            "ca.pem",
            "database.ca_file: needs TLS",
        ),
    ] {
        let error = load(url, ca).unwrap_err();
        assert!(error.contains(says), "{ca}: {error}");
    }
}
