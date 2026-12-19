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
    let env = |name: &str| (name == "MARKETS_DATABASE_PASSWORD").then(|| "example".to_owned());
    let settings = Settings::load(&repository("examples/full.toml"), None, env).unwrap();
    assert_eq!(settings.listen.to_string(), "0.0.0.0:9100");
    assert_eq!(settings.database.get_dbname(), Some("markets"));
    assert_eq!(
        settings.database.get_ssl_mode(),
        postgres::config::SslMode::Require
    );
    assert_eq!(settings.database.get_password(), Some(&b"example"[..]));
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
