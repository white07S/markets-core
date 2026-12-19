-- Eviction (`markets-evict`, docs/DESIGN.md section 9): the event rows of one UTC day leave the
-- store once the verified releases up to the release head B hold every one of them. The trade
-- lifecycle, the file versions, the reviews and the serving tables stay.

-- One row per eviction of a day. `through_batch` is B when the day was dropped: every row of the
-- day was in a batch up to it, and in the file its release recorded for the day. A later batch
-- may add rows to an evicted day again (a correction routed there); they stay until a release
-- holds them and the day is evicted again. The highest `through_batch` is how far the store no
-- longer holds every row of its batches: a reader that needs those batches reads the archive.
CREATE TABLE ingestion.evictions (
    day integer NOT NULL,
    through_batch bigint NOT NULL REFERENCES ingestion.releases,
    evicted_ns bigint NOT NULL,
    quote_rows bigint NOT NULL CHECK (quote_rows >= 0),
    trade_rows bigint NOT NULL CHECK (trade_rows >= 0),
    late_rows bigint NOT NULL CHECK (late_rows >= 0),
    -- What the caller attested for each release file of the day: its object, SHA-256 and the
    -- instant until which the object store retains it (see market.evict_day).
    files jsonb NOT NULL,
    PRIMARY KEY (day, through_batch),
    CHECK (quote_rows + trade_rows + late_rows > 0)
);

-- Takes the release head's row, exclusively, until the transaction ends, and returns B. Every
-- reader of the recent store takes ACCESS SHARE on it first (`market_store::recent`), and the
-- writer and the projector update it: while an eviction holds this lock none of them is in a
-- snapshot that could still need the rows it drops, and none starts one until it commits.
CREATE FUNCTION market.lock_for_eviction() RETURNS bigint
LANGUAGE plpgsql SECURITY DEFINER
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    -- In REPEATABLE READ the snapshot may predate the lock (see market.evict_day).
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'eviction runs only in a READ COMMITTED transaction, not %',
            current_setting('transaction_isolation')
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    LOCK TABLE ingestion.heads IN ACCESS EXCLUSIVE MODE;
    RETURN (SELECT verified FROM ingestion.heads);
END $$;

-- Drops the event chunks of UTC day `target_day` (days since 1970-01-01) and records the
-- eviction, or refuses (SQLSTATE 55000) and drops nothing.
--
-- The database cannot read the object store, so the caller attests, in `files`, what it has
-- verified of each release file of the day: a JSON array of {"object_key", "sha256",
-- "retained_until_ns"}, the last being the instant until which the object store's retention
-- (S3 Object Lock) keeps the object from deletion. The function refuses unless every file
-- holding the day's rows is attested with the SHA-256 the release recorded and a retention at
-- least an hour beyond now, and keeps the attestation with the eviction. It checks again, under
-- the lock, what the store alone can tell: B is still `through`, the releases up to B are
-- recorded, no row of the day is in a batch after B, and each release's rows of the day are as
-- many as its recorded file holds.
--
-- It runs only in a READ COMMITTED transaction: there each statement sees every commit before
-- it, those made while it waited for the lock included. A REPEATABLE READ transaction would keep
-- the snapshot it took before the lock was granted, and could drop a row committed meanwhile.
CREATE FUNCTION market.evict_day(target_day integer, through bigint, files jsonb)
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
    attested text;
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'evict_day runs only in a READ COMMITTED transaction, not %',
            current_setting('transaction_isolation')
            USING ERRCODE = 'object_not_in_prerequisite_state';
    END IF;
    IF jsonb_typeof(files) IS DISTINCT FROM 'array' THEN
        RAISE EXCEPTION 'files must be a JSON array of attested release files'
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
        -- Every file holding rows of the day is attested: its SHA-256 as recorded, retained an
        -- hour beyond now at least (the drop commits well within it).
        EXECUTE format(
            'WITH batches AS (
                 SELECT DISTINCT batch_id FROM market.%I WHERE chunk_time >= $1 AND chunk_time < $2),
             held AS (
                 SELECT DISTINCT r.last_batch FROM batches b
                   JOIN ingestion.releases r ON b.batch_id BETWEEN r.first_batch AND r.last_batch)
             SELECT f.object_key FROM held h
               JOIN ingestion.release_files f
                 ON f.last_batch = h.last_batch AND f.table_name = $3 AND f.day = $4
               LEFT JOIN jsonb_to_recordset($5) AS a(object_key text, sha256 text, retained_until_ns bigint)
                 ON a.object_key = f.object_key
              WHERE a.sha256 IS DISTINCT FROM f.sha256
                 OR a.retained_until_ns IS NULL OR a.retained_until_ns < $6
              ORDER BY f.last_batch LIMIT 1',
            tables[i])
            INTO attested USING start_at, end_at, tables[i], target_day, files, now_ns + 3600000000000;
        IF attested IS NOT NULL THEN
            RAISE EXCEPTION '% is not attested as verified with its recorded SHA-256 and retained for an hour at least',
                attested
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
    INSERT INTO ingestion.evictions (day, through_batch, evicted_ns, quote_rows, trade_rows, late_rows, files)
    VALUES (target_day, head, now_ns, counts[1], counts[2], counts[3], files);
END $$;

REVOKE ALL ON FUNCTION market.lock_for_eviction() FROM PUBLIC;
REVOKE ALL ON FUNCTION market.evict_day(integer, bigint, jsonb) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION market.lock_for_eviction(), market.evict_day(integer, bigint, jsonb) TO markets_evict;
-- Eviction drops chunks only through evict_day, which checks and records what it drops.
REVOKE EXECUTE ON FUNCTION market.drop_chunks(regclass, timestamptz, timestamptz) FROM markets_evict;

GRANT SELECT ON ingestion.evictions TO markets_ingest, markets_read, markets_publish, markets_evict;
