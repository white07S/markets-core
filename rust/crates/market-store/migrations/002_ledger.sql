CREATE EXTENSION IF NOT EXISTS timescaledb WITH SCHEMA public;
CREATE SCHEMA IF NOT EXISTS ref;
CREATE SCHEMA market;
CREATE SCHEMA serving_v2;

CREATE DOMAIN ingestion.feed_id AS text COLLATE "C"
    CHECK (VALUE ~ '^[a-z]([a-z0-9-]{0,62}[a-z0-9])?$');
CREATE DOMAIN ingestion.text_id AS text COLLATE "C"
    CHECK (VALUE ~ '^[!-~]([ -~]{0,126}[!-~])?$');
CREATE DOMAIN ingestion.line_number AS bigint CHECK (VALUE BETWEEN 1 AND 4294967295);
CREATE DOMAIN market.currency AS text COLLATE "C" CHECK (VALUE ~ '^[A-Z]{3}$');
CREATE DOMAIN market.mic AS text COLLATE "C" CHECK (VALUE ~ '^[A-Z0-9]{4}$');
CREATE DOMAIN market.instrument_code AS text COLLATE "C" CHECK (VALUE ~ '^[A-Z0-9]{12}$');
CREATE TYPE market.id_scheme AS ENUM ('isin', 'upi');

-- The original ref.series keys on ISIN and notation. Keep those rows and their
-- dated links independent until the resolver can link both new key shapes.
CREATE TABLE ref.event_series (
    series_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY CHECK (series_id > 0),
    feed_id ingestion.feed_id NOT NULL,
    source_venue ingestion.text_id,
    book_id ingestion.text_id,
    scheme market.id_scheme,
    instrument market.instrument_code,
    mic market.mic,
    currency market.currency,
    CHECK ((source_venue IS NOT NULL AND book_id IS NOT NULL
            AND num_nonnulls(scheme, instrument, mic, currency) = 0)
        OR (source_venue IS NULL AND book_id IS NULL
            AND num_nonnulls(scheme, instrument, mic, currency) = 4)),
    UNIQUE NULLS NOT DISTINCT (feed_id, source_venue, book_id, scheme, instrument, mic, currency),
    UNIQUE (series_id, feed_id)
);

CREATE TABLE ingestion.file_versions (
    file_version_id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY CHECK (file_version_id > 0),
    feed_id ingestion.feed_id NOT NULL,
    logical_name ingestion.text_id NOT NULL,
    sha256 bytea NOT NULL CHECK (octet_length(sha256) = 32),
    header text[] NOT NULL,
    received_ns bigint NOT NULL,
    available_ns bigint NOT NULL,
    availability text NOT NULL CHECK (availability IN ('observed', 'estimated')),
    rule_name text,
    rule_version integer,
    CHECK ((availability = 'observed' AND rule_name IS NULL AND rule_version IS NULL)
        OR (availability = 'estimated' AND rule_name IS NOT NULL AND rule_version IS NOT NULL
            AND rule_name = 'dmd-minute-plus-delay' AND rule_version = 1)),
    UNIQUE (feed_id, logical_name, sha256),
    UNIQUE (file_version_id, feed_id, logical_name),
    UNIQUE (file_version_id, feed_id, received_ns)
);

-- A review can select a replacement only within the same feed and logical file.
CREATE TABLE ingestion.replacements (
    feed_id ingestion.feed_id NOT NULL,
    logical_name ingestion.text_id NOT NULL,
    previous_id bigint PRIMARY KEY,
    replacement_id bigint NOT NULL UNIQUE CHECK (replacement_id <> previous_id),
    reviewed_ns bigint NOT NULL,
    FOREIGN KEY (previous_id, feed_id, logical_name) REFERENCES ingestion.file_versions
        (file_version_id, feed_id, logical_name),
    FOREIGN KEY (replacement_id, feed_id, logical_name) REFERENCES ingestion.file_versions
        (file_version_id, feed_id, logical_name)
);

-- Batch ids come from the writer under the heads row lock. A PostgreSQL
-- sequence would leave holes on rollback. NULL means no batch yet.
CREATE TABLE ingestion.batches (
    batch_id bigint PRIMARY KEY CHECK (batch_id > 0),
    file_version_id bigint NOT NULL UNIQUE REFERENCES ingestion.file_versions,
    committed_ns bigint NOT NULL,
    accepted bigint NOT NULL CHECK (accepted >= 0),
    rejected bigint NOT NULL CHECK (rejected >= 0),
    late bigint NOT NULL CHECK (late BETWEEN 0 AND accepted),
    UNIQUE (batch_id, file_version_id)
);

CREATE TABLE ingestion.heads (
    singleton boolean PRIMARY KEY DEFAULT true CHECK (singleton),
    ingested bigint REFERENCES ingestion.batches,
    projected bigint REFERENCES ingestion.batches,
    verified bigint REFERENCES ingestion.batches,
    CHECK (coalesce(verified, 0) <= coalesce(projected, 0)
       AND coalesce(projected, 0) <= coalesce(ingested, 0))
);
INSERT INTO ingestion.heads DEFAULT VALUES;

CREATE TYPE market.stream AS ENUM ('quote', 'trade');
CREATE TABLE ingestion.seals (
    feed_id ingestion.feed_id NOT NULL,
    stream market.stream NOT NULL,
    sealed_before_ns bigint NOT NULL,
    PRIMARY KEY (feed_id, stream)
);
CREATE TABLE ingestion.affected_ranges (
    batch_id bigint REFERENCES ingestion.batches,
    series_id bigint REFERENCES ref.event_series,
    stream market.stream,
    first_ns bigint NOT NULL,
    last_ns bigint NOT NULL CHECK (last_ns >= first_ns),
    PRIMARY KEY (batch_id, series_id, stream)
);
CREATE TABLE ingestion.projection_work (
    batch_id bigint PRIMARY KEY REFERENCES ingestion.batches,
    projected_ns bigint
);
CREATE TABLE ingestion.feed_coverage (
    feed_id ingestion.feed_id NOT NULL,
    starts_at timestamptz NOT NULL,
    ends_at timestamptz NOT NULL CHECK (ends_at > starts_at),
    status text NOT NULL CHECK (status IN ('expected', 'seen', 'empty', 'gap')),
    batch_id bigint REFERENCES ingestion.batches,
    PRIMARY KEY (feed_id, starts_at)
);
CREATE TABLE ingestion.processing_errors (
    file_version_id bigint REFERENCES ingestion.file_versions,
    reason text,
    occurrences bigint NOT NULL CHECK (occurrences > 0),
    PRIMARY KEY (file_version_id, reason)
);
CREATE TABLE ingestion.unresolved_identifiers (
    file_version_id bigint REFERENCES ingestion.file_versions,
    line ingestion.line_number,
    series_id bigint REFERENCES ref.event_series,
    reason text NOT NULL,
    resolved_ns bigint,
    PRIMARY KEY (file_version_id, line)
);
