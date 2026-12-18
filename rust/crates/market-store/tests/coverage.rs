//! Coverage and freshness under the read-only role, on the migrated store.

mod common;

use std::{collections::BTreeMap, error::Error};

use market_core::{BatchId, FeedId, UtcNanos};
use market_engine::{
    coverage::{Coverage, Gap},
    metrics::{HeadReader, render},
};
use market_ingest::{FeedUsage, FileDate};
use market_store::{coverage::Reader, migrate};

#[test]
fn only_committed_files_of_the_feed_and_utc_day_count() -> Result<(), Box<dyn Error>> {
    let Some(mut client) = common::database()? else {
        return Ok(());
    };
    let mut tx = client.transaction()?;
    migrate(&mut tx)?;
    tx.batch_execute("SET LOCAL ROLE markets_read")?;
    assert_eq!(Reader(&mut tx).heads()?, (None, None));
    tx.batch_execute(
        "SET LOCAL ROLE markets_ingest;
         INSERT INTO ingestion.file_versions
             (feed_id, logical_name, sha256, header, received_ns, available_ns, availability)
         VALUES
             ('alpha','ZXAA-pre-2026-01-05T10_00.csv',sha256('a'),'{price}',1,1,'observed'),
             ('alpha','ZXAA-pre-2026-01-05T10_01.csv',sha256('b'),'{price}',2,2,'observed'),
             ('alpha','ZXAA-pre-2026-01-05T10_04.csv',sha256('c'),'{price}',3,3,'observed'),
             ('alpha','ZXAA-pre-2026-01-05T10_04.csv',sha256('d'),'{price}',4,4,'observed'),
             ('alpha','ZXAA-pre-2026-01-06T10_02.csv',sha256('e'),'{price}',5,5,'observed'),
             ('beta','ZXAA-pre-2026-01-05T10_03.csv',sha256('f'),'{price}',6,6,'observed'),
             ('alpha','ZXAA-pre-2026-01-05T10_02.csv',sha256('g'),'{}',7,7,'observed'),
             ('alpha','ZXAA-pre-2026-01-05T10_03.csv',sha256('h'),'{price}',8,8,'observed');
         INSERT INTO ingestion.batches
             (batch_id, file_version_id, committed_ns, accepted, rejected, late)
         VALUES (1,1,1,5,1,0), (2,2,2,0,0,0), (3,3,3,0,3,0), (4,4,4,0,0,0),
                (5,5,5,2,9,0), (6,6,6,0,7,0), (7,7,7,0,0,0);
         UPDATE ingestion.heads SET ingested = 7, projected = 3;
         SET LOCAL ROLE markets_read;",
    )?;
    let mut reader = Reader(&mut tx);
    let feed = FeedId::parse("alpha")?;
    let live = FeedUsage {
        discovered_at: Some(UtcNanos::from_nanos(0)),
        queue_bytes: 123,
    };
    assert_eq!(reader.heads()?, (Some(BatchId::new(7)?), Some(BatchId::new(3)?)));
    let sample = reader.feed_day(&feed, FileDate::parse("2026-01-05")?, live)?;
    // Header only at 10:01. All rows rejected at 10:04, even though a
    // second version has no lines. Neither quarantine nor a pending version fills a gap.
    assert_eq!(
        sample.coverage,
        Coverage {
            first: Some(600),
            last: Some(604),
            expected: 5,
            seen: 2,
            empty: 1,
            missing: 2,
            gaps: vec![Gap { from: 602, to: 603 }],
        }
    );
    assert_eq!(sample.rejections, 4);
    let absent = reader.feed_day(&feed, FileDate::parse("2026-01-07")?, live)?;
    assert_eq!(absent.coverage, Coverage::default());
    assert_eq!(absent.rejections, 0);
    let text = render(
        &mut reader,
        UtcNanos::from_nanos(2_000_000_000),
        &BTreeMap::from([(feed, sample)]),
    )?;
    assert!(text.contains("markets_queue_bytes{feed=\"alpha\"} 123\n"));
    assert!(text.contains("markets_discovery_lag_seconds{feed=\"alpha\"} 2\n"));
    assert!(text.contains("markets_projection_lag_batches{feed=\"alpha\"} 4\n"));
    tx.rollback()?;
    Ok(())
}
