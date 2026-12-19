//! One deterministic scrape, with a scripted ledger and an injected clock.

use std::{collections::BTreeMap, io};

use market_core::{BatchId, FeedId, UtcNanos};
use market_engine::{
    coverage::coverage_of,
    metrics::{FeedMetrics, HeadReader, ScrapeError, render},
};

struct Heads(Option<(Option<BatchId>, Option<BatchId>)>);

impl HeadReader for Heads {
    type Error = io::Error;

    fn heads(&mut self) -> io::Result<(Option<BatchId>, Option<BatchId>)> {
        self.0.take().ok_or_else(|| io::Error::other("no snapshot"))
    }
}

#[test]
fn a_scrape_reads_the_heads_once_and_groups_each_gauge_by_feed() {
    let mut heads = Heads(Some((
        Some(BatchId::new(8).unwrap()),
        Some(BatchId::new(3).unwrap()),
    )));
    let feeds = BTreeMap::from([
        (
            FeedId::parse("alpha").unwrap(),
            FeedMetrics {
                coverage: coverage_of([
                    (UtcNanos::from_nanos(0), true),
                    (UtcNanos::from_nanos(180_000_000_000), false),
                ]),
                rejections: 7,
                discovered_at: Some(UtcNanos::from_nanos(500_000_000)),
                queue_bytes: 4096,
                pending_originals: 3,
                oldest_pending_original: Some(UtcNanos::from_nanos(1_500_000_000)),
            },
        ),
        (FeedId::parse("beta-2").unwrap(), FeedMetrics::default()),
    ]);
    let text = render(&mut heads, UtcNanos::from_nanos(3_000_000_000), &feeds).unwrap();
    let mut lines = text.lines();
    for (name, alpha, beta) in [
        ("markets_discovery_lag_seconds", "2.5", "NaN"),
        ("markets_gaps", "1", "0"),
        ("markets_missing_minutes", "2", "0"),
        ("markets_rejections", "7", "0"),
        ("markets_queue_bytes", "4096", "0"),
        ("markets_originals_pending", "3", "0"),
        ("markets_originals_oldest_pending_seconds", "1.5", "0"),
        ("markets_projection_lag_batches", "5", "5"),
    ] {
        assert!(lines.next().unwrap().starts_with(&format!("# HELP {name} ")));
        assert_eq!(lines.next().unwrap(), format!("# TYPE {name} gauge"));
        assert_eq!(lines.next().unwrap(), format!("{name}{{feed=\"alpha\"}} {alpha}"));
        assert_eq!(lines.next().unwrap(), format!("{name}{{feed=\"beta-2\"}} {beta}"));
    }
    assert!(lines.next().is_none());
    assert!(text.ends_with('\n'));
}

#[test]
fn absent_heads_are_zero_but_inconsistent_or_unavailable_heads_fail_the_scrape() {
    let feeds = BTreeMap::from([(
        FeedId::parse("example").unwrap(),
        FeedMetrics {
            discovered_at: Some(UtcNanos::from_nanos(10_000_000_000)),
            ..FeedMetrics::default()
        },
    )]);
    let now = UtcNanos::from_nanos(0);
    let first = Some(BatchId::new(1).unwrap());
    for (pair, lag) in [((None, None), 0), ((first, None), 1), ((first, first), 0)] {
        let text = render(&mut Heads(Some(pair)), now, &feeds).unwrap();
        assert!(text.contains(&format!(
            "markets_projection_lag_batches{{feed=\"example\"}} {lag}\n"
        )));
        assert!(text.contains("markets_discovery_lag_seconds{feed=\"example\"} 0\n"));
    }
    assert!(matches!(
        render(&mut Heads(Some((None, first))), now, &feeds),
        Err(ScrapeError::InvalidHeads)
    ));
    assert!(matches!(
        render(&mut Heads(None), now, &feeds),
        Err(ScrapeError::Read(_))
    ));
}
