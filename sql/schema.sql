-- The markets database: delayed quotes and trades in TimescaleDB.
-- Applied by `markets-migrate`; every statement can run again without harm. How long rows are
-- kept is not set here: the migrate step applies MARKETS_RETENTION_DAYS (unset: keep everything).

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
    problems  jsonb,                         -- what could not be read as published, counted by kind
    loaded_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (feed, name)
);
-- A database made before the column existed gets it too.
ALTER TABLE files ADD COLUMN IF NOT EXISTS sha256 text;
ALTER TABLE files ADD COLUMN IF NOT EXISTS problems jsonb;
CREATE INDEX IF NOT EXISTS files_day ON files (feed, day);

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

-- One instrument's rows in time order, before a chunk is compressed (compressed chunks are
-- already segmented by feed and ISIN).
CREATE INDEX IF NOT EXISTS quotes_instrument ON quotes (feed, isin, ts);
CREATE INDEX IF NOT EXISTS trades_instrument ON trades (feed, isin, published);

ALTER TABLE quotes SET (timescaledb.enable_columnstore, timescaledb.segmentby = 'feed, isin', timescaledb.orderby = 'ts, line');
ALTER TABLE trades SET (timescaledb.enable_columnstore, timescaledb.segmentby = 'feed, isin', timescaledb.orderby = 'published, line');
CALL add_columnstore_policy('quotes', after => INTERVAL '1 day', if_not_exists => true);
CALL add_columnstore_policy('trades', after => INTERVAL '1 day', if_not_exists => true);

-- Per minute, per instrument. Every view of a day or a window reads these, not the rows.
-- first_at and last_at let minutes be rolled up into longer bars with the right open and close.
CREATE MATERIALIZED VIEW IF NOT EXISTS quotes_1m WITH (timescaledb.continuous, timescaledb.materialized_only = false) AS
SELECT feed, isin, time_bucket(INTERVAL '1 minute', ts) AS bucket,
       count(*)                     AS updates,
       min(ts)                      AS first_at,
       max(ts)                      AS last_at,
       last(bid, ts)                AS bid,
       last(bid_size, ts)           AS bid_size,
       last(offer, ts)              AS offer,
       last(offer_size, ts)         AS offer_size,
       -- Prices of a minute come from rows that have one: a one-sided quote or an unpriced trade
       -- never makes a minute's open or close missing.
       first((bid + offer) / 2, ts) FILTER (WHERE bid IS NOT NULL AND offer IS NOT NULL) AS open,
       max((bid + offer) / 2)       AS high,
       min((bid + offer) / 2)       AS low,
       last((bid + offer) / 2, ts) FILTER (WHERE bid IS NOT NULL AND offer IS NOT NULL) AS close
FROM quotes
GROUP BY feed, isin, bucket
WITH NO DATA;

CREATE MATERIALIZED VIEW IF NOT EXISTS trades_1m WITH (timescaledb.continuous, timescaledb.materialized_only = false) AS
SELECT feed, isin, venue, currency, time_bucket(INTERVAL '1 minute', published) AS bucket,
       count(*)                AS trades,
       sum(qty)                AS qty,
       sum(notional)           AS notional,
       sum(price * qty)        AS price_qty,
       sum(qty) FILTER (WHERE price IS NOT NULL) AS priced_qty,  -- VWAP's denominator
       min(published)          AS first_at,
       max(published)          AS last_at,
       first(price, published) FILTER (WHERE price IS NOT NULL) AS open,
       max(price)              AS high,
       min(price)              AS low,
       last(price, published) FILTER (WHERE price IS NOT NULL) AS close
FROM trades
GROUP BY feed, isin, venue, currency, bucket
WITH NO DATA;

SELECT add_continuous_aggregate_policy('quotes_1m', start_offset => INTERVAL '3 days', end_offset => INTERVAL '1 minute',
                                       schedule_interval => INTERVAL '2 minutes', if_not_exists => true);
SELECT add_continuous_aggregate_policy('trades_1m', start_offset => INTERVAL '3 days', end_offset => INTERVAL '1 minute',
                                       schedule_interval => INTERVAL '2 minutes', if_not_exists => true);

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
