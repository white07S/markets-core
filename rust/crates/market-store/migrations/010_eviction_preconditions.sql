-- What eviction checks besides the releases' files, and the way back (`markets-evict`,
-- docs/DESIGN.md section 9). The store owns these rules: `market.eviction_hold` says why a day
-- must stay, `market.evict_day` refuses such a day under its lock, and `market.restore_day`
-- puts an evicted day's rows back from its releases' files.

-- When the store recorded each release as verified, by the database's clock. A day is evicted
-- only once every release holding rows of it has been recorded for the overlap period. The
-- publisher cannot choose the time: it may insert only the release's batches and id.
ALTER TABLE ingestion.releases
    ADD COLUMN recorded_ns bigint NOT NULL
        DEFAULT (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000;
REVOKE INSERT ON ingestion.releases FROM markets_publish;
GRANT INSERT (last_batch, first_batch, release_id) ON ingestion.releases TO markets_publish;

-- The backup of the DuckLake catalog `markets-archive` made of a release, as uploaded: its
-- manifest's key and SHA-256. A day is evicted only while the release B names has one.
CREATE TABLE ingestion.catalog_backups (
    last_batch bigint PRIMARY KEY REFERENCES ingestion.releases,
    manifest_key text NOT NULL CHECK (manifest_key <> ''),
    manifest_sha256 text NOT NULL CHECK (manifest_sha256 ~ '^[0-9a-f]{64}$'),
    recorded_ns bigint NOT NULL
        DEFAULT (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000
);
GRANT SELECT ON ingestion.catalog_backups TO markets_ingest, markets_read, markets_publish, markets_evict;
GRANT INSERT (last_batch, manifest_key, manifest_sha256),
      UPDATE (manifest_key, manifest_sha256, recorded_ns) ON ingestion.catalog_backups TO markets_publish;

-- An evicted day can be restored (`market.restore_day`): its evictions then stay as a record,
-- marked with when, and with the ingestion head I at that moment. A day counts as evicted while
-- it has an eviction not restored. A restored day can be evicted again, under the same B too.
ALTER TABLE ingestion.evictions
    DROP CONSTRAINT evictions_pkey,
    ADD COLUMN eviction_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    ADD COLUMN restored_ns bigint,
    ADD COLUMN restored_at_batch bigint CHECK (restored_at_batch >= 0),
    ADD CHECK ((restored_ns IS NULL) = (restored_at_batch IS NULL));
CREATE UNIQUE INDEX evictions_in_force ON ingestion.evictions (day, through_batch) WHERE restored_ns IS NULL;

-- Where `markets-evict --restore` puts the rows it read back from a day's release files, in the
-- transaction that calls market.restore_day, which moves them into their tables. Every column
-- of every event table, and the table a row belongs to.
CREATE TABLE ingestion.restoring (LIKE market.late_events);
ALTER TABLE ingestion.restoring
    ALTER COLUMN stream DROP NOT NULL,
    ADD COLUMN table_name text NOT NULL CHECK (table_name IN ('quote_events', 'trade_reports', 'late_events'));
GRANT INSERT ON ingestion.restoring TO markets_evict;

-- Why UTC day `target_day` (days since 1970-01-01) must stay in the store, or NULL. What only the
-- store can tell, besides the releases' files (market.evict_day):
--
-- * the release B names has no recorded catalog backup;
-- * a release holding rows of the day was recorded as verified less than `overlap_days` ago;
-- * the day was restored, and the projector has not reached the ingestion head of that moment:
--   it may still need the day's rows for the batch that asked for the restore;
-- * an open reconciliation defect touches the day: a file version held for review whose logical
--   file has rows on the day (applying the review withdraws or releases them), an unresolved
--   identifier of a row of the day (the resolver reads that row), or a period of the day whose
--   coverage is expected or a gap (its files may still come).
--
-- Trade chains left orphan or unresolved do not keep a day: they are the feed's data as
-- observed and may never resolve. A later report that does resolve one stops the projector on
-- the evicted day, which is then restored.
CREATE FUNCTION market.eviction_hold(target_day integer, overlap_days integer) RETURNS text
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    start_at timestamptz := to_timestamp(target_day::bigint * 86400);
    end_at timestamptz := to_timestamp((target_day::bigint + 1) * 86400);
    now_ns bigint := (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000;
    head bigint;
    projected_head bigint;
    found text;
    found_id bigint;
BEGIN
    IF overlap_days IS NULL OR overlap_days < 1 THEN
        RAISE EXCEPTION 'the overlap period is a day at least, not %', coalesce(overlap_days::text, 'none')
            USING ERRCODE = 'invalid_parameter_value';
    END IF;
    SELECT verified, projected INTO head, projected_head FROM ingestion.heads;
    IF head IS NOT NULL AND NOT EXISTS (SELECT 1 FROM ingestion.catalog_backups b WHERE b.last_batch = head) THEN
        RETURN format('no catalog backup of the release B names (batch %s) is recorded; run markets-archive', head);
    END IF;
    SELECT r.release_id INTO found FROM ingestion.releases r
     WHERE r.recorded_ns > now_ns - overlap_days::bigint * 86400000000000
       AND (EXISTS (SELECT 1 FROM market.quote_events t
                     WHERE t.chunk_time >= start_at AND t.chunk_time < end_at
                       AND t.batch_id BETWEEN r.first_batch AND r.last_batch)
            OR EXISTS (SELECT 1 FROM market.trade_reports t
                        WHERE t.chunk_time >= start_at AND t.chunk_time < end_at
                          AND t.batch_id BETWEEN r.first_batch AND r.last_batch)
            OR EXISTS (SELECT 1 FROM market.late_events t
                        WHERE t.chunk_time >= start_at AND t.chunk_time < end_at
                          AND t.batch_id BETWEEN r.first_batch AND r.last_batch))
     ORDER BY r.last_batch LIMIT 1;
    IF found IS NOT NULL THEN
        RETURN format('release %s, which holds rows of the day, was verified less than the overlap period (%s days) ago',
                      found, overlap_days);
    END IF;
    SELECT max(e.restored_at_batch) INTO found_id FROM ingestion.evictions e WHERE e.day = target_day;
    IF found_id > coalesce(projected_head, 0) THEN
        RETURN format('the day was restored when batch %s was the last ingested, and the projector is at batch %s',
                      found_id, coalesce(projected_head::text, 'none'));
    END IF;
    SELECT u.file_version_id INTO found_id FROM market.uncounted_versions u
      JOIN ingestion.file_versions h ON h.file_version_id = u.file_version_id
     WHERE u.reason = 'held'
       AND EXISTS (
           SELECT 1 FROM ingestion.file_versions v
            WHERE v.feed_id = h.feed_id AND v.logical_name = h.logical_name
              AND (EXISTS (SELECT 1 FROM market.quote_events t
                            WHERE t.feed_id = v.feed_id AND t.chunk_time >= start_at AND t.chunk_time < end_at
                              AND t.file_version_id = v.file_version_id)
                   OR EXISTS (SELECT 1 FROM market.trade_reports t
                               WHERE t.feed_id = v.feed_id AND t.chunk_time >= start_at AND t.chunk_time < end_at
                                 AND t.file_version_id = v.file_version_id)
                   OR EXISTS (SELECT 1 FROM market.late_events t
                               WHERE t.feed_id = v.feed_id AND t.chunk_time >= start_at AND t.chunk_time < end_at
                                 AND t.file_version_id = v.file_version_id)))
     ORDER BY 1 LIMIT 1;
    IF found_id IS NOT NULL THEN
        RETURN format('file version %s is held for review, and its logical file has rows on the day', found_id);
    END IF;
    SELECT u.file_version_id INTO found_id FROM ingestion.unresolved_identifiers u
      JOIN ingestion.file_versions v ON v.file_version_id = u.file_version_id
     WHERE u.resolved_ns IS NULL
       AND (EXISTS (SELECT 1 FROM market.quote_events t
                     WHERE t.feed_id = v.feed_id AND t.chunk_time >= start_at AND t.chunk_time < end_at
                       AND t.file_version_id = u.file_version_id AND t.line = u.line)
            OR EXISTS (SELECT 1 FROM market.trade_reports t
                        WHERE t.feed_id = v.feed_id AND t.chunk_time >= start_at AND t.chunk_time < end_at
                          AND t.file_version_id = u.file_version_id AND t.line = u.line)
            OR EXISTS (SELECT 1 FROM market.late_events t
                        WHERE t.feed_id = v.feed_id AND t.chunk_time >= start_at AND t.chunk_time < end_at
                          AND t.file_version_id = u.file_version_id AND t.line = u.line))
     ORDER BY 1 LIMIT 1;
    IF found_id IS NOT NULL THEN
        RETURN format('file version %s has an unresolved identifier on a row of the day', found_id);
    END IF;
    SELECT format('%s from %s is %s', c.feed_id, c.starts_at AT TIME ZONE 'UTC', c.status) INTO found
      FROM ingestion.feed_coverage c
     WHERE c.status IN ('expected', 'gap') AND c.starts_at < end_at AND c.ends_at > start_at
     ORDER BY c.starts_at, c.feed_id LIMIT 1;
    IF found IS NOT NULL THEN
        RETURN format('the coverage of feed %s', found);
    END IF;
    RETURN NULL;
END $$;

-- market.evict_day of migration 9, which also refuses a day market.eviction_hold keeps, for the
-- caller's overlap period (a day at least).
DROP FUNCTION market.evict_day(integer, bigint);
CREATE FUNCTION market.evict_day(target_day integer, through bigint, overlap_days integer)
RETURNS TABLE (evicted_table text, evicted_rows bigint)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    -- Fixed instants: adding an interval follows the session's time zone.
    start_at timestamptz := to_timestamp(target_day::bigint * 86400);
    end_at timestamptz := to_timestamp((target_day::bigint + 1) * 86400);
    head bigint;
    now_ns bigint;
    tables text[] := ARRAY['quote_events', 'trade_reports', 'late_events'];
    counts bigint[] := '{}';
    newest bigint;
    total bigint;
    remaining boolean;
    -- A release whose recorded file of the day does not hold its rows of the day.
    differs bigint;
    filed bigint;
    held bigint;
    unretained text;
    hold text;
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'evict_day runs only in a READ COMMITTED transaction, not %',
            current_setting('transaction_isolation')
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    head := market.lock_for_eviction();
    now_ns := (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000;
    IF head IS DISTINCT FROM through THEN
        RAISE EXCEPTION 'B is batch %, not %: verify the day again', coalesce(head::text, 'none'), through
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    IF NOT EXISTS (SELECT 1 FROM ingestion.releases r WHERE r.last_batch = head) THEN
        RAISE EXCEPTION 'the releases up to B (batch %) are not recorded in the store; run markets-archive first', head
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    hold := market.eviction_hold(target_day, overlap_days);
    IF hold IS NOT NULL THEN
        RAISE EXCEPTION 'UTC day % stays: %', target_day, hold
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    FOR i IN 1 .. 3 LOOP
        EXECUTE format(
            'SELECT max(batch_id), count(*) FROM market.%I WHERE chunk_time >= $1 AND chunk_time < $2',
            tables[i])
            INTO newest, total USING start_at, end_at;
        IF newest > head THEN
            RAISE EXCEPTION 'UTC day % holds rows of batch % in market.%, after B (batch %)',
                target_day, newest, tables[i], head
                USING ERRCODE = 'object_not_in_prerequisite_state';
        END IF;
        -- Releases follow one another from batch 1 up to B, so each row is in one of them.
        EXECUTE format(
            'WITH batches AS (
                 SELECT batch_id, count(*) AS n FROM market.%I
                  WHERE chunk_time >= $1 AND chunk_time < $2 GROUP BY batch_id),
             stored AS (
                 SELECT r.last_batch, sum(b.n)::bigint AS n FROM batches b
                   JOIN ingestion.releases r ON b.batch_id BETWEEN r.first_batch AND r.last_batch
                  GROUP BY r.last_batch)
             SELECT s.last_batch, s.n, f.rows FROM stored s
               LEFT JOIN ingestion.release_files f
                 ON f.last_batch = s.last_batch AND f.table_name = $3 AND f.day = $4
              WHERE f.rows IS DISTINCT FROM s.n
              ORDER BY s.last_batch LIMIT 1',
            tables[i])
            INTO differs, held, filed USING start_at, end_at, tables[i], target_day;
        -- EXECUTE leaves FOUND alone; a release's last batch is never NULL.
        IF differs IS NOT NULL THEN
            RAISE EXCEPTION 'release ending at batch %: its file of market.% for UTC day % holds % rows, the store %',
                differs, tables[i], target_day, coalesce(filed::text, 'no file, so no'), held
                USING ERRCODE = 'object_not_in_prerequisite_state';
        END IF;
        -- Every file holding rows of the day keeps a version under retention, as recorded by
        -- the publisher, a day beyond now at least.
        EXECUTE format(
            'WITH batches AS (
                 SELECT DISTINCT batch_id FROM market.%I WHERE chunk_time >= $1 AND chunk_time < $2),
             held AS (
                 SELECT DISTINCT r.last_batch FROM batches b
                   JOIN ingestion.releases r ON b.batch_id BETWEEN r.first_batch AND r.last_batch)
             SELECT f.object_key FROM held h
               JOIN ingestion.release_files f
                 ON f.last_batch = h.last_batch AND f.table_name = $3 AND f.day = $4
              WHERE f.version_id IS NULL OR f.retained_until_ns < $5
              ORDER BY f.last_batch LIMIT 1',
            tables[i])
            INTO unretained USING start_at, end_at, tables[i], target_day, now_ns + 86400000000000;
        IF unretained IS NOT NULL THEN
            RAISE EXCEPTION '% has no object version recorded under Object Lock retention for a day at least; run markets-archive with archive.retain_days set',
                unretained
                USING ERRCODE = 'object_not_in_prerequisite_state';
        END IF;
        PERFORM public.drop_chunks(format('market.%I', tables[i])::regclass,
                                   older_than => end_at, newer_than => start_at);
        EXECUTE format(
            'SELECT EXISTS (SELECT 1 FROM market.%I WHERE chunk_time >= $1 AND chunk_time < $2)', tables[i])
            INTO remaining USING start_at, end_at;
        IF remaining THEN
            RAISE EXCEPTION 'market.% keeps rows of UTC day % in a chunk that is not that day''s alone',
                tables[i], target_day
                USING ERRCODE = 'object_not_in_prerequisite_state';
        END IF;
        counts := counts || total;
        evicted_table := tables[i];
        evicted_rows := total;
        RETURN NEXT;
    END LOOP;
    IF counts[1] + counts[2] + counts[3] = 0 THEN
        RAISE EXCEPTION 'UTC day % holds no event rows to evict', target_day
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    INSERT INTO ingestion.evictions (day, through_batch, evicted_ns, quote_rows, trade_rows, late_rows)
    VALUES (target_day, head, now_ns, counts[1], counts[2], counts[3]);
END $$;

-- Puts the event rows of evicted UTC day `target_day` back from `ingestion.restoring`, where the
-- caller (`markets-evict --restore`) has put the rows of the day's release files, and marks the
-- day's evictions restored; or refuses (SQLSTATE 55000) and changes nothing.
--
-- The day's evictions in force reach batch `through` (the highest B they record): the store
-- holds none of the day's rows up to it, and the release files of the day up to it hold all of
-- them. The staged rows must be of the day, of batches up to `through`, and as many per release
-- and table as the file that release recorded. The caller compares, before it commits, the
-- rows now in the store with the files it verified, series by series.
--
-- Under the eviction's lock on the release head, in READ COMMITTED as market.evict_day: no
-- reader is in a snapshot while the rows come back, and none starts one until they all have.
CREATE FUNCTION market.restore_day(target_day integer)
RETURNS TABLE (restored_table text, restored_rows bigint)
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
DECLARE
    start_at timestamptz := to_timestamp(target_day::bigint * 86400);
    end_at timestamptz := to_timestamp((target_day::bigint + 1) * 86400);
    tables text[] := ARRAY['quote_events', 'trade_reports', 'late_events'];
    through bigint;
    stored bigint;
    column_list text;
    n bigint;
    release_end bigint;
    which text;
    staged bigint;
    filed bigint;
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'restore_day runs only in a READ COMMITTED transaction, not %',
            current_setting('transaction_isolation')
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    PERFORM market.lock_for_eviction();
    SELECT max(e.through_batch) INTO through FROM ingestion.evictions e
     WHERE e.day = target_day AND e.restored_ns IS NULL;
    IF through IS NULL THEN
        RAISE EXCEPTION 'UTC day % is not evicted', target_day
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    FOR i IN 1 .. 3 LOOP
        EXECUTE format(
            'SELECT max(batch_id) FROM market.%I WHERE chunk_time >= $1 AND chunk_time < $2 AND batch_id <= $3',
            tables[i])
            INTO stored USING start_at, end_at, through;
        IF stored IS NOT NULL THEN
            RAISE EXCEPTION 'market.% holds rows of batch % on UTC day %, which its evictions up to batch % dropped',
                tables[i], stored, target_day, through
                USING ERRCODE = 'object_not_in_prerequisite_state';
        END IF;
    END LOOP;
    SELECT s.table_name INTO which FROM ingestion.restoring s
     WHERE s.chunk_time < start_at OR s.chunk_time >= end_at OR s.batch_id > through
        OR (s.table_name = 'late_events') <> (s.stream IS NOT NULL)
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'a row staged for market.% is not of UTC day % up to batch %', which, target_day, through
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    -- Releases follow one another from batch 1 up to B, so each staged row is in one of them.
    SELECT last_batch, table_name, s.n, f.rows INTO release_end, which, staged, filed
      FROM (SELECT r.last_batch, x.table_name, count(*) AS n FROM ingestion.restoring x
              JOIN ingestion.releases r ON x.batch_id BETWEEN r.first_batch AND r.last_batch
             GROUP BY 1, 2) s
      FULL JOIN (SELECT f.last_batch, f.table_name, f.rows FROM ingestion.release_files f
                  WHERE f.day = target_day AND f.last_batch <= through AND f.rows > 0) f
     USING (last_batch, table_name)
     WHERE s.n IS DISTINCT FROM f.rows
     ORDER BY 1, 2 LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION 'release ending at batch %: its file of market.% for UTC day % holds % rows, % are staged',
            release_end, which, target_day, coalesce(filed::text, 'no file, so no'), coalesce(staged, 0)
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    FOR i IN 1 .. 3 LOOP
        SELECT string_agg(quote_ident(a.attname), ', ' ORDER BY a.attnum) INTO column_list
          FROM pg_attribute a
         WHERE a.attrelid = format('market.%I', tables[i])::regclass AND a.attnum > 0 AND NOT a.attisdropped;
        EXECUTE format('INSERT INTO market.%I (%s) SELECT %s FROM ingestion.restoring WHERE table_name = $1',
                       tables[i], column_list, column_list)
            USING tables[i];
        GET DIAGNOSTICS n = ROW_COUNT;
        restored_table := tables[i];
        restored_rows := n;
        RETURN NEXT;
    END LOOP;
    DELETE FROM ingestion.restoring;
    UPDATE ingestion.evictions
       SET restored_ns = (extract(epoch FROM clock_timestamp()) * 1000000)::bigint * 1000,
           restored_at_batch = (SELECT coalesce(h.ingested, 0) FROM ingestion.heads h)
     WHERE day = target_day AND restored_ns IS NULL;
END $$;

REVOKE ALL ON FUNCTION market.eviction_hold(integer, integer) FROM PUBLIC;
REVOKE ALL ON FUNCTION market.evict_day(integer, bigint, integer) FROM PUBLIC;
REVOKE ALL ON FUNCTION market.restore_day(integer) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION market.eviction_hold(integer, integer), market.evict_day(integer, bigint, integer),
    market.restore_day(integer) TO markets_evict;
