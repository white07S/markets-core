//! The configuration files of the repository, read by the Rust collector as the Python programs
//! read them (`python/tests/test_settings.py` checks the same files against the schema).
#![allow(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] functions; a failed unwrap is a failed test"
)]

use std::path::{Path, PathBuf};
use std::time::Duration;

use market_collector::Settings;

fn repository(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..").join(path)
}

#[test]
fn the_full_example_sets_the_collectors_options() {
    let settings = Settings::load(&repository("examples/full.toml"), None).unwrap();
    let ids: Vec<&str> = settings.feeds.iter().map(|f| f.id).collect();
    assert_eq!(ids, ["lse-pre", "lse-post", "trq-uk-pre", "trq-uk-post"]);
    assert_eq!(settings.round, Duration::from_secs(60));
    assert_eq!(settings.limits.downloads.get(), 2);
    assert_eq!(settings.limits.parse_workers.get(), 1);
    assert_eq!(settings.limits.queue_files.get(), 32);
    assert_eq!(settings.limits.queue_bytes.get(), 128 << 20);
    assert_eq!(settings.limits.waiting_bytes.get(), 1024 << 20);
    assert_eq!(
        settings.user_agent,
        "example-collector/1.0 (+https://example.com/contact)"
    );
    assert_eq!(settings.dmd_url, "http://feed.example.com:8080/api/web");
    assert_eq!(settings.originals_dir, Path::new("/srv/markets/originals"));
}

#[test]
fn every_example_and_smoke_configuration_loads() {
    for path in [
        "examples/minimal.toml",
        "examples/compose.toml",
        "ci/smoke/bundled-db.toml",
        "ci/smoke/external-db.toml",
    ] {
        Settings::load(&repository(path), None).unwrap();
    }
}
