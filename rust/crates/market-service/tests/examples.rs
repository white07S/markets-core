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
