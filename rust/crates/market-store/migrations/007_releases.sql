-- The archive's releases as a reader needs them: for each release, the batches it holds and the
-- objects of its files. `markets-archive` records a release in the transaction that moves the
-- release head B to it, so a reader that sees B sees every file it needs and nothing else; the
-- DuckLake catalog stays the publisher's own.
CREATE TABLE ingestion.releases (
    last_batch bigint PRIMARY KEY REFERENCES ingestion.batches,
    first_batch bigint NOT NULL REFERENCES ingestion.batches,
    release_id text NOT NULL UNIQUE,
    CHECK (first_batch <= last_batch)
);

-- One Parquet file of a release: an event table's rows of one UTC day (days since 1970-01-01 of
-- its partition clock, as the store partitions it). `quotes_first_ns` and `quotes_last_ns`
-- bound the distribution times of the quotes in a late_events file, which is partitioned by
-- receipt: a reader of quotes by distribution time needs them.
CREATE TABLE ingestion.release_files (
    last_batch bigint NOT NULL REFERENCES ingestion.releases,
    table_name text NOT NULL CHECK (table_name IN ('quote_events', 'trade_reports', 'late_events')),
    day integer NOT NULL,
    object_key text NOT NULL UNIQUE,
    rows bigint NOT NULL CHECK (rows >= 0),
    bytes bigint NOT NULL CHECK (bytes > 0),
    sha256 text NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    quotes_first_ns bigint,
    quotes_last_ns bigint,
    PRIMARY KEY (last_batch, table_name, day),
    CHECK ((quotes_first_ns IS NULL) = (quotes_last_ns IS NULL)),
    CHECK (quotes_first_ns <= quotes_last_ns),
    CHECK (table_name = 'late_events' OR quotes_first_ns IS NULL)
);

-- Releases follow one another from batch 1 without a gap or an overlap.
CREATE FUNCTION ingestion.release_follows() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.first_batch <> 1 + coalesce((SELECT max(last_batch) FROM ingestion.releases), 0) THEN
        RAISE EXCEPTION 'release % does not follow the last release recorded', NEW.release_id;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER release_follows BEFORE INSERT ON ingestion.releases
    FOR EACH ROW EXECUTE FUNCTION ingestion.release_follows();

-- B moves only to a release whose files are recorded.
CREATE FUNCTION ingestion.verified_is_recorded() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.verified IS DISTINCT FROM OLD.verified AND NEW.verified IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM ingestion.releases WHERE last_batch = NEW.verified) THEN
        RAISE EXCEPTION 'B cannot move to batch %: no release ending there is recorded', NEW.verified;
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER verified_is_recorded BEFORE UPDATE OF verified ON ingestion.heads
    FOR EACH ROW EXECUTE FUNCTION ingestion.verified_is_recorded();

GRANT SELECT ON ingestion.releases, ingestion.release_files
    TO markets_ingest, markets_read, markets_publish, markets_evict;
GRANT INSERT ON ingestion.releases, ingestion.release_files TO markets_publish;
