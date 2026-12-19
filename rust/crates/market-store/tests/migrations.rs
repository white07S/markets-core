//! Exercise the real migration and its roles on the disposable TimescaleDB service.

mod common;

use std::error::Error;

use market_core::{EstimateRule, UtcNanos};
use market_store::{MigrationError, migrate, verify};
use postgres::{Transaction, error::SqlState};

type Result = std::result::Result<(), Box<dyn Error>>;

#[test]
fn timescaledb_migrations() -> Result {
    let Some(mut client) = common::database()? else {
        return Ok(());
    };
    let mut tx = client.transaction()?;
    assert!(matches!(verify(&mut tx), Err(MigrationError::Pending(2))));
    migrate(&mut tx)?;
    verify(&mut tx)?;
    verify_refusals(&mut tx)?;
    layout(&mut tx)?;
    ingest(&mut tx)?;
    migrate(&mut tx)?;
    check(
        &mut tx,
        "SELECT count(*) = 7 AND min(version) = 2 AND max(version) = 8 FROM ingestion.schema_version",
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
    upgrade_from_v2(&mut client)?;
    upgrade_from_v7(&mut client)?;
    Ok(())
}

/// `verify` refuses a newer, a changed and a missing migration, and changes nothing.
fn verify_refusals(tx: &mut Transaction<'_>) -> Result {
    for (change, expected) in [
        (
            "INSERT INTO ingestion.schema_version VALUES (99, sha256('newer'))",
            "UnexpectedVersion(99)",
        ),
        (
            "UPDATE ingestion.schema_version SET checksum = sha256('changed') WHERE version = 3",
            "ChecksumMismatch(3)",
        ),
        (
            "DELETE FROM ingestion.schema_version WHERE version = 8",
            "Pending(8)",
        ),
    ] {
        let mut savepoint = tx.transaction()?;
        savepoint.batch_execute(change)?;
        let refused = verify(&mut savepoint).err().map(|error| format!("{error:?}"));
        assert_eq!(refused.as_deref(), Some(expected), "{change}");
        savepoint.rollback()?;
    }
    verify(tx)?;
    // Each group role can check the schema it works on: a program logs in with one of them.
    for role in [
        "markets_ingest",
        "markets_read",
        "markets_publish",
        "markets_evict",
    ] {
        let mut savepoint = tx.transaction()?;
        savepoint.batch_execute(&format!("SET LOCAL ROLE {role}"))?;
        verify(&mut savepoint).map_err(|error| format!("{role}: {error}"))?;
        savepoint.rollback()?;
    }
    Ok(())
}

/// A v2 store with a compressed trade chunk takes migration 3, which replaces the trade price
/// checks: a report without a price may then keep its unit and notation, and need not give a
/// reason.
fn upgrade_from_v2(client: &mut postgres::Client) -> Result {
    let v2 = concat!(
        include_str!("../migrations/002_ledger.sql"),
        include_str!("../migrations/002_events.sql"),
        include_str!("../migrations/002_serving.sql"),
        include_str!("../migrations/002_roles.sql"),
    );
    let mut tx = client.transaction()?;
    tx.batch_execute(
        "CREATE SCHEMA ingestion;
         CREATE TABLE ingestion.schema_version (
             version integer PRIMARY KEY,
             checksum bytea NOT NULL CHECK (octet_length(checksum) = 32)
         );",
    )?;
    tx.batch_execute(v2)?;
    tx.execute(
        "INSERT INTO ingestion.schema_version VALUES (2, sha256($1))",
        &[&v2.as_bytes()],
    )?;
    let report = |line: i64, price: &str, unit: &str, notation: &str, missing: &str| {
        format!(
            "INSERT INTO market.trade_reports
                (chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line,
                 received_ns, published_ns, lifecycle, flags, price, price_unit, notation, missing_price)
             VALUES ('epoch', 1, 'example', 1, 1, {line}, 'report', 1001, 0, 'new', '{{}}',
                     {price}, {unit}, {notation}, {missing})"
        )
    };
    tx.batch_execute(&format!(
        "INSERT INTO ingestion.file_versions
            (feed_id, logical_name, sha256, header, received_ns, available_ns, availability)
         VALUES ('example', 'post', sha256('post'), '{{}}', 1001, 1001, 'observed');
         INSERT INTO ref.event_series (feed_id, scheme, instrument, mic, currency)
             VALUES ('example', 'isin', 'QZ4417020139', 'ZXAA', 'EUR');
         INSERT INTO ingestion.batches VALUES (1, 1, 2000, 3, 0, 0);
         {};
         {};
         DO $$
         DECLARE chunk regclass;
         BEGIN
             SELECT public.show_chunks('market.trade_reports') INTO STRICT chunk;
             CALL public.convert_to_columnstore(chunk);
         END $$;",
        report(1, "1.5", "'EUR'", "'MONE'", "NULL"),
        report(2, "NULL", "NULL", "NULL", "'PNDG'"),
    ))?;
    // Refused by v2: a unit and notation without a price, and no reason.
    refused(
        &mut tx,
        &report(3, "NULL", "'EUR'", "'PERC'", "NULL"),
        &SqlState::CHECK_VIOLATION,
    )?;
    migrate(&mut tx)?;
    tx.batch_execute(&report(3, "NULL", "'EUR'", "'PERC'", "NULL"))?;
    tx.batch_execute(&report(4, "NULL", "'EUR'", "'PERC'", "'NOAP'"))?;
    // Still refused: both a price and a reason, and a price on a late quote row.
    refused(
        &mut tx,
        &report(5, "1", "'EUR'", "NULL", "'PNDG'"),
        &SqlState::CHECK_VIOLATION,
    )?;
    refused(
        &mut tx,
        "INSERT INTO market.late_events
            (chunk_time, batch_id, feed_id, series_id, file_version_id, line, raw_line,
             received_ns, distributed_ns, stream, price_unit)
         VALUES (market.floor_micros(1001), 1, 'example', 1, 1, 6, 'late', 1001, 0, 'quote', 'EUR')",
        &SqlState::CHECK_VIOLATION,
    )?;
    check(
        &mut tx,
        "SELECT count(*) = 4 AND count(*) FILTER (WHERE price IS NULL AND price_unit = 'EUR') = 2
           FROM market.trade_reports",
    )?;
    tx.rollback()?;
    Ok(())
}

/// A store at schema 7 with a projected day: migration 8 drops the foreign keys of the
/// projector's tables, from the chunks of bars that exist too, and counts the bars behind each
/// optional sum of the day breakdowns.
fn upgrade_from_v7(client: &mut postgres::Client) -> Result {
    let history: [(i32, &str); 6] = [
        (
            2,
            concat!(
                include_str!("../migrations/002_ledger.sql"),
                include_str!("../migrations/002_events.sql"),
                include_str!("../migrations/002_serving.sql"),
                include_str!("../migrations/002_roles.sql"),
            ),
        ),
        (3, include_str!("../migrations/003_ledger_writer.sql")),
        (4, include_str!("../migrations/004_projector.sql")),
        (5, include_str!("../migrations/005_schema_version_read.sql")),
        (6, include_str!("../migrations/006_query.sql")),
        (7, include_str!("../migrations/007_releases.sql")),
    ];
    let mut tx = client.transaction()?;
    tx.batch_execute(
        "CREATE SCHEMA ingestion;
         CREATE TABLE ingestion.schema_version (
             version integer PRIMARY KEY,
             checksum bytea NOT NULL CHECK (octet_length(checksum) = 32)
         );",
    )?;
    for (version, sql) in history {
        tx.batch_execute(sql)?;
        tx.execute(
            "INSERT INTO ingestion.schema_version VALUES ($1, sha256($2))",
            &[&version, &sql.as_bytes()],
        )?;
    }
    // Two bars of one day at ZXAA in EUR: one with a price, one without.
    tx.batch_execute(
        "INSERT INTO ingestion.file_versions
            (feed_id, logical_name, sha256, header, received_ns, available_ns, availability)
         VALUES ('example', 'post', sha256('post'), '{}', 1001, 1001, 'observed');
         INSERT INTO ref.event_series (feed_id, scheme, instrument, mic, currency)
             VALUES ('example', 'isin', 'QZ4417020139', 'ZXAA', 'EUR');
         INSERT INTO ingestion.batches VALUES (1, 1, 2000, 3, 0, 0);
         INSERT INTO serving_v2.trade_minute (minute, series_id, unit, notation, batch_id, first_ns, last_ns,
             open, high, low, close, execution_mic, reports, priced_first_ns, priced_last_ns, quantity,
             priced_quantity, price_quantity, cash_turnover, last_available_ns)
         VALUES ('2026-01-05 10:00Z', 1, 'EUR', 'MONE', 1, 0, 0, 2, 2, 2, 2, 'ZXAA', 1, 0, 0, 5, 5, 10, 10, 1001),
                ('2026-01-05 10:01Z', 1, 'EUR', 'MONE', 1, 0, 0, NULL, NULL, NULL, NULL, 'ZXAA', 1, NULL, NULL,
                 3, NULL, NULL, NULL, 1001);
         INSERT INTO serving_v2.venue_day (feed_id, batch_id, last_available_ns, pending, quotes, reports,
             series_count, day, unit, notation, quantity, priced_quantity, price_quantity, cash_turnover, mic)
         VALUES ('example', 1, 1001, false, 0, 2, 1, '2026-01-05', 'EUR', 'MONE', 8, 5, 10, 10, 'ZXAA');
         INSERT INTO serving_v2.currency_day (feed_id, batch_id, last_available_ns, pending, quotes, reports,
             series_count, day, unit, notation, quantity, priced_quantity, price_quantity, cash_turnover,
             currency)
         VALUES ('example', 1, 1001, false, 0, 2, 1, '2026-01-05', 'EUR', 'MONE', 8, 5, 10, 10, 'EUR');",
    )?;
    let foreign_keys = "SELECT count(*) FROM pg_catalog.pg_constraint c
          JOIN pg_catalog.pg_class r ON r.oid = c.conrelid
          JOIN pg_catalog.pg_namespace n ON n.oid = r.relnamespace
         WHERE c.contype = 'f'
           AND (format('%I.%I', n.nspname, r.relname) IN ('serving_v2.quote_minute', 'serving_v2.trade_minute',
                    'serving_v2.series_minute', 'serving_v2.latest_quote', 'serving_v2.latest_trade',
                    'market.trade_lifecycle')
                OR (n.nspname, r.relname) IN (SELECT chunk_schema, chunk_name FROM timescaledb_information.chunks
                                               WHERE hypertable_schema = 'serving_v2'))";
    let before: i64 = tx.query_one(foreign_keys, &[])?.try_get(0)?;
    assert_eq!(
        before, 18,
        "on the projector's six tables, and two on the one chunk of bars"
    );
    migrate(&mut tx)?;
    let after: i64 = tx.query_one(foreign_keys, &[])?.try_get(0)?;
    assert_eq!(after, 0);
    // The key, transaction ids, (series, at) and (series, bar time): the two redundant are gone.
    check(
        &mut tx,
        "SELECT count(*) = 4 FROM pg_catalog.pg_index WHERE indrelid = 'market.trade_lifecycle'::regclass",
    )?;
    for table in ["venue_day", "currency_day"] {
        check(
            &mut tx,
            &format!(
                "SELECT quantity_bars = 2 AND priced_quantity_bars = 1 AND price_quantity_bars = 1
                        AND cash_turnover_bars = 1
                   FROM serving_v2.{table}"
            ),
        )?;
        refused(
            &mut tx,
            &format!("UPDATE serving_v2.{table} SET priced_quantity_bars = 0"),
            &SqlState::CHECK_VIOLATION,
        )?;
    }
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
        "SELECT count(*) = 10 FROM pg_tables WHERE schemaname = 'serving_v2'",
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
        let record =
            "INSERT INTO ingestion.releases (last_batch, first_batch, release_id) VALUES (1, 1, 'r1')";
        if role == "markets_publish" {
            // B moves only to a release the store records (migration 7).
            refused(
                tx,
                "UPDATE ingestion.heads SET verified = 1",
                &SqlState::RAISE_EXCEPTION,
            )?;
            tx.batch_execute(record)?;
            tx.batch_execute("UPDATE ingestion.heads SET verified = 1")?;
        } else {
            refused(tx, record, denied)?;
            refused(tx, "UPDATE ingestion.heads SET verified = 1", denied)?;
        }
        // Chunks are dropped only through market.evict_day (migration 8), by the eviction role.
        refused(tx, drop_quote, denied)?;
        if role == "markets_evict" {
            evict(tx)?;
        } else {
            refused(tx, EVICT_QUOTE_DAY, denied)?;
            check(tx, "SELECT count(*) = 1 FROM market.quote_events")?;
        }
        tx.batch_execute("RESET ROLE")?;
    }
    Ok(())
}

/// The quote of 1969-12-31 (UTC day -1) is batch 1's, of the release ending at 1 (B), recorded
/// with no file: eviction refuses the day until the release records the file holding it.
const EVICT_QUOTE_DAY: &str = "SELECT * FROM market.evict_day(-1, 1, '[]')";

/// `market.evict_day(-1, through, files)` with one attested file: `sha256` and a retention
/// `retained_days` from now.
fn evict_attested(through: i64, sha256: &str, retained_days: i64) -> String {
    format!(
        "SELECT * FROM market.evict_day(-1, {through}, jsonb_build_array(jsonb_build_object(
             'object_key', 'archive/data/quote_events/example.parquet', 'sha256', '{sha256}',
             'retained_until_ns', (extract(epoch FROM now()) * 1e9)::bigint + {retained_days} * 86400000000000)))"
    )
}

fn evict(tx: &mut Transaction<'_>) -> Result {
    let refusal = &SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE;
    let zeros = "0".repeat(64);
    refused(tx, EVICT_QUOTE_DAY, refusal)?;
    // B is batch 1, not 2.
    refused(tx, &evict_attested(2, &zeros, 2), refusal)?;
    tx.batch_execute(
        "RESET ROLE;
         INSERT INTO ingestion.release_files (last_batch, table_name, day, object_key, rows, bytes, sha256)
             VALUES (1, 'quote_events', -1, 'archive/data/quote_events/example.parquet', 1, 10, repeat('0', 64));
         SET LOCAL ROLE markets_evict",
    )?;
    // A direct call that attests nothing, another SHA-256 or too short a retention drops nothing:
    // the store cannot see the object, so the caller must say what it verified.
    refused(tx, EVICT_QUOTE_DAY, refusal)?;
    refused(tx, &evict_attested(1, &"1".repeat(64), 2), refusal)?;
    refused(tx, &evict_attested(1, &zeros, 0), refusal)?;
    refused(tx, "SELECT * FROM market.evict_day(-1, 1, '{}')", refusal)?;
    check(tx, "SELECT count(*) = 1 FROM market.quote_events")?;
    let dropped: Vec<(String, i64)> = tx
        .query(&evict_attested(1, &zeros, 2), &[])?
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect();
    assert_eq!(
        dropped,
        [
            ("quote_events".to_owned(), 1),
            ("trade_reports".to_owned(), 0),
            ("late_events".to_owned(), 0)
        ]
    );
    check(tx, "SELECT count(*) = 0 FROM market.quote_events")?;
    check(
        tx,
        "SELECT (day, through_batch, quote_rows, trade_rows, late_rows) = (-1, 1, 1, 0, 0)
                AND files -> 0 ->> 'sha256' = repeat('0', 64)
           FROM ingestion.evictions",
    )?;
    // Nothing is left to evict on that day; the trades of 1 January have no file yet.
    refused(tx, &evict_attested(1, &zeros, 2), refusal)?;
    refused(tx, "SELECT * FROM market.evict_day(0, 1, '[]')", refusal)?;
    check(tx, "SELECT count(*) = 2 FROM market.trade_reports")?;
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
