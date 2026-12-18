//! Exercise the real migration and its roles on the disposable TimescaleDB service.

use std::{env, error::Error};

use market_core::{EstimateRule, UtcNanos};
use market_store::{MigrationError, migrate};
use postgres::{Client, NoTls, Transaction, error::SqlState};

type Result = std::result::Result<(), Box<dyn Error>>;

#[test]
fn timescaledb_migrations() -> Result {
    let url = match env::var("MARKETS_TEST_DATABASE_URL") {
        Ok(url) if !url.trim().is_empty() => url,
        Ok(_) => return Err("MARKETS_TEST_DATABASE_URL is empty".into()),
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping TimescaleDB tests: MARKETS_TEST_DATABASE_URL is unset");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let mut client = Client::connect(&url, NoTls)?;
    let mut tx = client.transaction()?;
    migrate(&mut tx)?;
    layout(&mut tx)?;
    ingest(&mut tx)?;
    migrate(&mut tx)?;
    check(
        &mut tx,
        "SELECT count(*) = 1 AND min(version) = 2 FROM ingestion.schema_version",
    )?;
    check(&mut tx, "SELECT count(*) = 4 FROM ingestion.source_rows")?;
    // Force conversion without waiting for a background job. Exercise the
    // same permission checks and drop path on the resulting columnstore chunk.
    tx.batch_execute(
        "DO $$
         DECLARE chunk regclass;
         BEGIN
             SELECT public.show_chunks('market.quote_events') INTO STRICT chunk;
             CALL public.convert_to_columnstore(chunk);
         END $$;",
    )?;
    check(&mut tx, "SELECT bid::text = '1.2300' FROM market.quote_events")?;
    privileges(&mut tx)?;
    history(&mut tx)?;
    tx.rollback()?;

    let mut tx = client.transaction()?;
    tx.batch_execute(include_str!("../../../../sql/schema.sql"))?;
    tx.batch_execute(include_str!("../../../../sql/reference_data.sql"))?;
    tx.batch_execute(
        "INSERT INTO public.schema_version(version) VALUES (10);
         CREATE SCHEMA IF NOT EXISTS serving;
         CREATE TABLE IF NOT EXISTS serving.feed_minute (feed text);
         CREATE ROLE markets_evict NOLOGIN;",
    )?;
    // A collision in the last migration file must roll back everything before it.
    assert!(matches!(migrate(&mut tx), Err(MigrationError::Database(e))
        if e.code() == Some(&SqlState::DUPLICATE_OBJECT)));
    check(
        &mut tx,
        "SELECT to_regnamespace('ingestion') IS NULL AND to_regnamespace('market') IS NULL",
    )?;
    tx.batch_execute("DROP ROLE markets_evict")?;
    migrate(&mut tx)?;
    check(&mut tx, "SELECT version = 10 FROM public.schema_version")?;
    check(
        &mut tx,
        "SELECT 'serving.feed_minute'::regclass <> 'serving_v2.feed_minute'::regclass",
    )?;
    tx.batch_execute("SET LOCAL ROLE markets_evict")?;
    refused(
        &mut tx,
        "SELECT market.drop_chunks('public.quotes', '2000-01-02', '2000-01-01')",
        &SqlState::INSUFFICIENT_PRIVILEGE,
    )?;
    tx.rollback()?;
    Ok(())
}

fn check(tx: &mut Transaction<'_>, sql: &str) -> Result {
    assert!(tx.query_one(sql, &[])?.try_get::<_, bool>(0)?, "{sql}");
    Ok(())
}

fn refused(tx: &mut Transaction<'_>, sql: &str, code: &SqlState) -> Result {
    let mut attempt = tx.transaction()?;
    let error = attempt
        .batch_execute(sql)
        .err()
        .ok_or_else(|| format!("statement should have failed: {sql}"))?;
    assert_eq!(error.code(), Some(code), "{sql}: {error:?}");
    attempt.rollback()?;
    Ok(())
}

fn layout(tx: &mut Transaction<'_>) -> Result {
    for sql in [
        "SELECT 'NaN'::market.amount",
        "SELECT '-Infinity'::market.amount",
        "SELECT 1e-29::market.amount",
        "SELECT 1e28::market.amount",
        "SELECT (-0.01)::market.quantity",
    ] {
        refused(tx, sql, &SqlState::CHECK_VIOLATION)?;
    }
    check(
        tx,
        "SELECT count(*) = 5 AND bool_and(compression_enabled)
               FROM timescaledb_information.hypertables WHERE hypertable_schema IN ('market', 'serving_v2')",
    )?;
    check(
        tx,
        "SELECT count(*) = 5 AND bool_and(time_interval = interval '1 day')
               FROM timescaledb_information.dimensions WHERE hypertable_schema IN ('market', 'serving_v2')",
    )?;
    check(
        tx,
        "SELECT count(*) = 5 FROM timescaledb_information.jobs
               WHERE hypertable_schema IN ('market', 'serving_v2') AND proc_name = 'policy_compression'",
    )?;
    check(
        tx,
        "SELECT count(*) = 9 FROM pg_tables WHERE schemaname = 'serving_v2'",
    )?;
    for ns in [i64::MIN, -1001, -1, 0, 999, 1001, i64::MAX] {
        let row = tx.query_one(
            "SELECT (extract(epoch FROM market.floor_micros($1)) * 1000000)::bigint",
            &[&ns],
        )?;
        assert_eq!(
            row.try_get::<_, i64>(0)?,
            UtcNanos::from_nanos(ns).floor_to_micros()
        );
    }
    Ok(())
}

fn ingest(tx: &mut Transaction<'_>) -> Result {
    tx.batch_execute("SET LOCAL ROLE markets_ingest")?;
    let rule = EstimateRule::DmdMinutePlusDelayV1;
    tx.execute(
        "INSERT INTO ingestion.file_versions
            (feed_id, logical_name, sha256, header, received_ns, available_ns, availability, rule_name, rule_version)
         VALUES ('example', 'minute', sha256('sample'), '{price}', 1001, 999, 'estimated', $1, $2)",
        &[&rule.name(), &i32::from(rule.version())],
    )?;
    tx.batch_execute(
        "INSERT INTO ref.event_series (feed_id, source_venue, book_id) VALUES ('example', 'venue', '001');
         INSERT INTO ref.event_series (feed_id, scheme, instrument, mic, currency)
             VALUES ('example', 'isin', 'QZ4417020139', 'ZXAA', 'GBX');
         INSERT INTO ingestion.batches VALUES (1, 1, 2000, 4, 0, 1);
         INSERT INTO market.quote_events
             (chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line,
              source_sequence, received_ns, distributed_ns, bid, bid_unit, bid_size)
             VALUES (market.floor_micros(-1), 1, 'example', 1, 1, 1, 'quote',
                     18446744073709551615, 1001, -1, 1.2300, 'book', 10);
         INSERT INTO market.trade_reports
             (chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line,
              received_ns, executed_ns, published_ns, lifecycle, flags, missing_price)
             VALUES ('epoch', 1, 'example', 2, 1, 2, 'report', 1001, -2, 12, 'new', '{}', 'PNDG'),
                    ('epoch', 1, 'example', 2, 1, 3, 'execution', 1001, 13, NULL, 'new', '{}', 'NOAP');
         INSERT INTO market.late_events
             (chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line,
              received_ns, published_ns, stream, lifecycle, transaction_id, flags, price, price_unit, notation)
             VALUES (market.floor_micros(1001), 1, 'example', 2, 1, 4294967295, 'late',
                     1001, -2000, 'trade', 'amend', '001', '{AMND}', -0.5, 'GBX', 'MONE');
         UPDATE ingestion.heads SET ingested = 1;
         INSERT INTO serving_v2.feed_day (feed_id, batch_id, pending, quotes, reports, series_count, day)
             VALUES ('example', 1, false, 1, 3, 2, '1970-01-01');",
    )?;
    check(
        tx,
        "SELECT bid::text = '1.2300' AND source_sequence = 18446744073709551615
                 AND available_ns = 999 AND rule_version = 1
               FROM market.quote_events JOIN ingestion.file_versions USING (file_version_id)",
    )?;
    check(
        tx,
        "SELECT published_ns IS NULL AND executed_ns = 13 FROM market.trade_reports WHERE line = 3",
    )?;
    refused(
        tx,
        "INSERT INTO ingestion.file_versions
        (feed_id, logical_name, sha256, header, received_ns, available_ns, availability)
        VALUES ('example', 'minute', sha256('sample'), '{}', 2000, 1500, 'observed')",
        &SqlState::UNIQUE_VIOLATION,
    )?;
    refused(tx, "INSERT INTO market.quote_events
        (chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line, received_ns, distributed_ns)
        VALUES ('epoch', 1, 'example', 1, 1, 5, 'wrong partition', 1001, -1)", &SqlState::CHECK_VIOLATION)?;
    refused(
        tx,
        "UPDATE ingestion.heads SET ingested = NULL, projected = 1",
        &SqlState::CHECK_VIOLATION,
    )?;
    tx.batch_execute("UPDATE ingestion.heads SET projected = 1; RESET ROLE")?;
    Ok(())
}

fn privileges(tx: &mut Transaction<'_>) -> Result {
    let drop_quote = "SELECT market.drop_chunks('market.quote_events', '1970-01-01 UTC', '1969-12-31 UTC')";
    let denied = &SqlState::INSUFFICIENT_PRIVILEGE;
    for role in [
        "markets_ingest",
        "markets_read",
        "markets_publish",
        "markets_evict",
    ] {
        tx.batch_execute(&format!("SET LOCAL ROLE {role}"))?;
        check(tx, "SELECT reports = 3 FROM serving_v2.feed_day")?;
        refused(tx, "DELETE FROM market.quote_events", denied)?;
        refused(
            tx,
            "SELECT public.drop_chunks('market.quote_events', older_than => timestamptz 'epoch')",
            denied,
        )?;
        if role != "markets_ingest" {
            refused(tx, "UPDATE ingestion.heads SET projected = NULL", denied)?;
            refused(tx, "DELETE FROM serving_v2.feed_day", denied)?;
        }
        if role == "markets_publish" {
            tx.batch_execute("UPDATE ingestion.heads SET verified = 1")?;
        } else {
            refused(tx, "UPDATE ingestion.heads SET verified = 1", denied)?;
        }
        if role == "markets_evict" {
            assert_eq!(tx.query(drop_quote, &[])?.len(), 1);
            check(tx, "SELECT count(*) = 0 FROM market.quote_events")?;
        } else {
            refused(tx, drop_quote, denied)?;
            check(tx, "SELECT count(*) = 1 FROM market.quote_events")?;
        }
        tx.batch_execute("RESET ROLE")?;
    }
    Ok(())
}

fn history(tx: &mut Transaction<'_>) -> Result {
    tx.batch_execute("INSERT INTO ingestion.schema_version VALUES (99, sha256('unknown'))")?;
    assert!(matches!(migrate(tx), Err(MigrationError::UnexpectedVersion(99))));
    tx.batch_execute(
        "DELETE FROM ingestion.schema_version WHERE version = 99;
                      UPDATE ingestion.schema_version SET checksum = sha256('changed')",
    )?;
    assert!(matches!(migrate(tx), Err(MigrationError::ChecksumMismatch(2))));
    Ok(())
}
