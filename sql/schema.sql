-- The markets database: delayed quotes and trades in TimescaleDB.
-- Applied by `markets-migrate`; every statement can run again without harm. How long rows are
-- kept is not set here: the migrate step applies the configuration's retention.days (unset:
-- keep everything).

CREATE EXTENSION IF NOT EXISTS timescaledb;

-- One row per minute file taken in. A file is taken in whole, in one transaction, or not at
-- all, so this table says what the hypertables hold.
CREATE TABLE IF NOT EXISTS files (
    feed      text        NOT NULL,
    name      text        NOT NULL,
    day       date        NOT NULL,
    minute    time,
    header    text[]      NOT NULL,
    rows      integer     NOT NULL,
    sha256    text,                          -- of the original bytes, as kept on arrival
    bytes     bigint,
    kept_at   timestamptz,
    problems  jsonb,                         -- what could not be read as published, counted by kind
    loaded_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (feed, name)
);
-- Leave unknown metadata on existing rows null.
ALTER TABLE files ADD COLUMN IF NOT EXISTS sha256 text;
ALTER TABLE files ADD COLUMN IF NOT EXISTS bytes bigint;
ALTER TABLE files ADD COLUMN IF NOT EXISTS kept_at timestamptz;
ALTER TABLE files ADD COLUMN IF NOT EXISTS problems jsonb;
ALTER TABLE files ADD COLUMN IF NOT EXISTS uploaded_at timestamptz;
ALTER TABLE files ADD COLUMN IF NOT EXISTS remote_sha256 text;
-- When the collector refreshed the per-minute aggregates over the file's minutes; null until
-- then (and for files taken in before this column: the collector's next round covers them).
-- /api/feeds counts these per day, so a reader can tell totals read before the refresh from after.
ALTER TABLE files ADD COLUMN IF NOT EXISTS aggregated_at timestamptz;
CREATE INDEX IF NOT EXISTS files_pending_aggregate ON files (feed) WHERE aggregated_at IS NULL;
CREATE INDEX IF NOT EXISTS files_day ON files (feed, day);
CREATE INDEX IF NOT EXISTS files_pending_upload ON files (feed, name)
    WHERE uploaded_at IS NULL AND sha256 IS NOT NULL;

-- Where each file's rows are held: per UTC day of their partition time (a minute file's rows can
-- fall on the next day), how many, their first and last time, and the chunk they went into.
-- Retention drops whole chunks and leaves this table alone; an entry is held while its chunk
-- exists. A chunk dropped and made again for a later file has a new name, so the old entries
-- stay gone. Header-only files hold no rows and have no entry.
CREATE TABLE IF NOT EXISTS file_days (
    feed     text        NOT NULL,
    name     text        NOT NULL,
    day      date        NOT NULL,
    rows     integer     NOT NULL,
    first_at timestamptz NOT NULL,
    last_at  timestamptz NOT NULL,
    chunk    text        NOT NULL,          -- schema.name of the hypertable chunk
    PRIMARY KEY (feed, name, day),
    FOREIGN KEY (feed, name) REFERENCES files (feed, name)
);

-- Changed resends await review here. Version 1 is the published row in files.
-- The first resend of a legacy file can have an unknown predecessor digest.
CREATE TABLE IF NOT EXISTS file_versions (
    feed            text        NOT NULL,
    name            text        NOT NULL,
    version         integer     NOT NULL CHECK (version >= 2),
    sha256          text        NOT NULL,
    bytes           bigint      NOT NULL,
    kept_at         timestamptz NOT NULL,
    replaces_sha256 text,
    PRIMARY KEY (feed, name, sha256),
    UNIQUE (feed, name, version),
    FOREIGN KEY (feed, name) REFERENCES files (feed, name)
);
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS uploaded_at timestamptz;
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS remote_sha256 text;
CREATE INDEX IF NOT EXISTS versions_pending_upload ON file_versions (feed, name)
    WHERE uploaded_at IS NULL;

-- A failed parse or COPY must not take its original out of the upload queue.
-- On success the published file or correction takes over in the same transaction.
CREATE TABLE IF NOT EXISTS unloaded_originals (
    feed          text NOT NULL,
    name          text NOT NULL,
    day           date NOT NULL,
    sha256        text NOT NULL,
    bytes         bigint NOT NULL,
    uploaded_at   timestamptz,
    remote_sha256 text,
    PRIMARY KEY (feed, name, sha256)
);

-- put_at: when the uploader first sent a PUT for the original, set before sending it. An object
-- found in the bucket after that must carry x-amz-meta-sha256 unless the store returns SHA-256.
ALTER TABLE files ADD COLUMN IF NOT EXISTS put_at timestamptz;
ALTER TABLE file_versions ADD COLUMN IF NOT EXISTS put_at timestamptz;
ALTER TABLE unloaded_originals ADD COLUMN IF NOT EXISTS put_at timestamptz;

CREATE OR REPLACE VIEW kept_originals AS
    SELECT 'files' AS source, feed, name, day, sha256, bytes, uploaded_at, remote_sha256, put_at
    FROM files
    UNION ALL
    SELECT 'file_versions', v.feed, v.name, f.day, v.sha256, v.bytes, v.uploaded_at, v.remote_sha256,
        v.put_at
    FROM file_versions v JOIN files f USING (feed, name)
    UNION ALL
    SELECT 'unloaded_originals', feed, name, day, sha256, bytes, uploaded_at, remote_sha256, put_at
    FROM unloaded_originals;

-- Top of book: one row per change, as published. A price of 0 in the file is stored as NULL:
-- no order on that side.
CREATE TABLE IF NOT EXISTS quotes (
    ts         timestamptz NOT NULL,
    feed       text        NOT NULL,
    isin       text        NOT NULL,
    bid        float8,
    bid_size   float8,
    offer      float8,
    offer_size float8,
    file       text        NOT NULL,
    line       integer     NOT NULL,
    raw        text        NOT NULL
);
SELECT create_hypertable('quotes', by_range('ts', INTERVAL '1 day'), if_not_exists => true);

-- Published trades. The time that partitions them is the publication time: late reports of
-- older trades arrive with today's files, and a window over the day means "published then".
-- A row without a publication time is placed at its file's minute, with published_estimated set.
CREATE TABLE IF NOT EXISTS trades (
    published timestamptz NOT NULL,
    published_estimated boolean NOT NULL DEFAULT false,
    ts        timestamptz,
    feed      text        NOT NULL,
    isin      text        NOT NULL,
    price     float8,
    qty       float8,
    notional  float8,
    currency  text,
    venue     text,
    tid       text,
    flags     text,
    notation  text,
    file      text        NOT NULL,
    line      integer     NOT NULL,
    raw       text        NOT NULL
);
SELECT create_hypertable('trades', by_range('published', INTERVAL '1 day'), if_not_exists => true);
ALTER TABLE trades ADD COLUMN IF NOT EXISTS published_estimated boolean NOT NULL DEFAULT false;

-- Whether file_days describes the file's rows: set by the collector as it takes a file in. It is
-- required and has no default, so a collector from before file_days, which does not set it,
-- cannot take a file in once this has run: its load fails and is retried by a current one.
ALTER TABLE files ADD COLUMN IF NOT EXISTS days_recorded boolean;
-- Upgrading: describe the rows of the files taken in before, once, then require the column.
-- The lock lets loads in progress finish and holds new ones until the column is required, so
-- no file is taken in between the description and the requirement. This reads every row and
-- can take minutes on a large database; later runs find the column required and skip it.
DO $$
BEGIN
    IF (SELECT NOT attnotnull FROM pg_attribute
        WHERE attrelid = 'files'::regclass AND attname = 'days_recorded') THEN
        LOCK TABLE files IN SHARE MODE;
        INSERT INTO file_days (feed, name, day, rows, first_at, last_at, chunk)
        SELECT r.feed, r.file, r.day, r.n, r.first_at, r.last_at, format('%I.%I', c.chunk_schema, c.chunk_name)
        FROM (
            SELECT 'quotes' AS tbl, feed, file, (ts AT TIME ZONE 'UTC')::date AS day,
                   count(*) AS n, min(ts) AS first_at, max(ts) AS last_at
            FROM quotes GROUP BY 1, 2, 3, 4
            UNION ALL
            SELECT 'trades', feed, file, (published AT TIME ZONE 'UTC')::date,
                   count(*), min(published), max(published)
            FROM trades GROUP BY 1, 2, 3, 4
        ) r
        JOIN files f ON f.feed = r.feed AND f.name = r.file AND f.days_recorded IS NULL
        JOIN timescaledb_information.chunks c
            ON format('%I.%I', c.hypertable_schema, c.hypertable_name)::regclass = r.tbl::regclass
           AND c.range_start <= r.day::timestamp AT TIME ZONE 'UTC'
           AND c.range_end > r.day::timestamp AT TIME ZONE 'UTC'
        ON CONFLICT DO NOTHING;
        UPDATE files SET days_recorded = true WHERE days_recorded IS NULL;
        ALTER TABLE files ALTER COLUMN days_recorded SET NOT NULL;
    END IF;
END
$$;

-- One instrument's rows in time order, before a chunk is compressed (compressed chunks are
-- already segmented by feed and ISIN).
CREATE INDEX IF NOT EXISTS quotes_instrument ON quotes (feed, isin, ts);
CREATE INDEX IF NOT EXISTS trades_instrument ON trades (feed, isin, published);
-- A feed's rows in the order the explorer pages them (queries.rows): a page is found from its
-- cursor, (time, file, line), without reading the rows before it. One instrument's rows page
-- through the index above, which serves the time and leaves only rows of the same instant to sort.
-- Built once on upgrading, which reads every row of the uncompressed chunks.
CREATE INDEX IF NOT EXISTS quotes_rows ON quotes (feed, ts, file, line);
CREATE INDEX IF NOT EXISTS trades_rows ON trades (feed, published, file, line);

ALTER TABLE quotes SET (timescaledb.enable_columnstore, timescaledb.segmentby = 'feed, isin', timescaledb.orderby = 'ts, line');
ALTER TABLE trades SET (timescaledb.enable_columnstore, timescaledb.segmentby = 'feed, isin', timescaledb.orderby = 'published, line');
-- Chunks go to the columnstore by serving's job (markets_core.serving), not by TimescaleDB's
-- policy: the job takes the locks the retention job takes, and the policy deadlocks with it.

-- Per minute, per instrument: the continuous aggregates quotes_1m and trades_1m. Their
-- definitions are in sql/aggregates/, one file each; markets-migrate creates them, and rebuilds one
-- whose definition changed (see aggregate_definitions below).

-- What an ISIN is, from OpenFIGI. status: ok, or unknown when OpenFIGI has no listing for it
-- (derivatives with EZ… ISINs, for one); unknown ones are asked again after a week.
CREATE TABLE IF NOT EXISTS instruments (
    isin          text PRIMARY KEY,
    status        text        NOT NULL,
    name          text,
    ticker        text,
    exch_code     text,
    security_type text,
    market_sector text,
    figi          text,
    resolved_at   timestamptz NOT NULL DEFAULT now()
);

-- A completed row (NULL next_attempt) remembers first sight even if another file loads
-- during a lookup. Only outstanding work occupies the due index.
CREATE TABLE IF NOT EXISTS name_queue (
    isin         text PRIMARY KEY,
    next_attempt timestamptz DEFAULT now()
);
CREATE INDEX IF NOT EXISTS name_queue_due ON name_queue (next_attempt, isin)
    WHERE next_attempt IS NOT NULL;

-- Carry over existing names and retry dates without inventing evidence for past lookups.
INSERT INTO name_queue (isin, next_attempt)
SELECT isin, CASE WHEN status = 'unknown' THEN resolved_at + INTERVAL '7 days' END
FROM instruments
ON CONFLICT (isin) DO NOTHING;

-- One source record per answer. A match also records the rule decision. An unknown
-- answer has evidence but no decision (REFERENCE_DATA.md, section 9). The current
-- instrument points to its latest answer by (isin, resolved_at).
CREATE TABLE IF NOT EXISTS name_lookups (
    isin         text NOT NULL,
    retrieved_at timestamptz NOT NULL,
    source       text NOT NULL DEFAULT 'openfigi',
    evidence     jsonb NOT NULL,
    method       text,
    rule_name    text,
    rule_version text,
    PRIMARY KEY (isin, retrieved_at),
    CHECK ((method IS NULL AND rule_name IS NULL AND rule_version IS NULL) OR
           (method IS NOT NULL AND method = 'rule' AND rule_name IS NOT NULL AND rule_version IS NOT NULL))
);

-- The schema's version, one row: markets-migrate writes it and refuses to run against a newer one.
CREATE TABLE IF NOT EXISTS schema_version (
    only_row   boolean PRIMARY KEY DEFAULT true CHECK (only_row),
    version    integer     NOT NULL,
    applied_at timestamptz NOT NULL DEFAULT now()
);

-- The definition each continuous aggregate was built from (SHA-256 of its file in sql/aggregates/,
-- comments and spacing aside). A different definition makes markets-migrate rebuild it.
CREATE TABLE IF NOT EXISTS aggregate_definitions (
    name     text PRIMARY KEY,
    sha256   text        NOT NULL,
    built_at timestamptz NOT NULL DEFAULT now()
);

-- The serving summaries: what whole-day reads use instead of the rows. markets_core.serving is
-- their only writer: each file adds to them in the transaction that takes it in, and
-- `markets-rebuild` recomputes a day from the rows. A day is the UTC day of a row's time (a
-- quote's ts, a trade's publication). A point's file and line break ties in time, so open, close
-- and the last quote do not depend on the order files arrive in.
CREATE SCHEMA IF NOT EXISTS serving;

-- Per feed and minute: the rows whose time falls in it (events), and the minute's file:
-- NULL when none was taken in, true when it held lines (taken in or rejected), false when it held
-- only its header.
CREATE TABLE IF NOT EXISTS serving.feed_minute (
    feed       text        NOT NULL,
    minute     timestamptz NOT NULL,
    events     bigint      NOT NULL DEFAULT 0,
    file_lines boolean,
    PRIMARY KEY (feed, minute)
);

-- Per feed, day and instrument: the quotes, and the last one's prices (as quotes_1m has them).
CREATE TABLE IF NOT EXISTS serving.quotes_day (
    feed       text        NOT NULL,
    day        date        NOT NULL,
    isin       text        NOT NULL,
    updates    bigint      NOT NULL,
    first_at   timestamptz NOT NULL,
    last_at    timestamptz NOT NULL,
    last_file  text        NOT NULL,
    last_line  integer     NOT NULL,
    bid        float8,
    bid_size   float8,
    offer      float8,
    offer_size float8,
    PRIMARY KEY (feed, day, isin)
);

-- Per feed, day, instrument, venue and currency: the trades, with the columns of trades_1m.
-- VWAP is price_qty / priced_qty; open and close are the first and last priced trade.
CREATE TABLE IF NOT EXISTS serving.trades_day (
    feed            text        NOT NULL,
    day             date        NOT NULL,
    isin            text        NOT NULL,
    venue           text,
    currency        text,
    trades          bigint      NOT NULL,
    qty             float8,
    notional        float8,
    price_qty       float8,
    priced_qty      float8,
    first_at        timestamptz NOT NULL,
    last_at         timestamptz NOT NULL,
    high            float8,
    low             float8,
    priced_first_at timestamptz,
    open_file       text,
    open_line       integer,
    open            float8,
    priced_last_at  timestamptz,
    close_file      text,
    close_line      integer,
    close           float8,
    UNIQUE NULLS NOT DISTINCT (feed, day, isin, venue, currency)
);
