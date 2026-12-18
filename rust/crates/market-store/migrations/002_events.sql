-- Split whole seconds from the signed remainder before interval arithmetic.
-- A full epoch in microseconds can exceed the exact integer range of float8.
CREATE FUNCTION market.floor_micros(ns bigint) RETURNS timestamptz
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
RETURN timestamptz 'epoch' + (ns / 1000000000) * interval '1 second'
    + floor((ns % 1000000000)::numeric / 1000) * interval '1 microsecond';

-- No numeric(p,s) coercion: PostgreSQL would round before checking the value.
-- scale() is NULL for NaN and infinities, which would pass a plain CHECK.
CREATE DOMAIN market.amount AS numeric CHECK (
    VALUE IS NULL OR (scale(VALUE) IS NOT NULL AND scale(VALUE) <= 28
        AND abs(VALUE) < power(10::numeric, 28 - scale(VALUE)))
);
CREATE DOMAIN market.quantity AS market.amount CHECK (VALUE >= 0);
CREATE DOMAIN market.source_sequence AS numeric CHECK (
    scale(VALUE) = 0 AND VALUE BETWEEN 0 AND 18446744073709551615
);
CREATE TYPE market.notation AS ENUM ('MONE', 'PERC', 'YIEL', 'BAPO');
CREATE DOMAIN market.price_unit AS text COLLATE "C"
    CHECK (VALUE IN ('book', 'not_reported') OR VALUE ~ '^[A-Z]{3}$');
CREATE TYPE market.lifecycle AS ENUM ('new', 'cancel', 'amend', 'supplement');
CREATE TYPE market.missing_price AS ENUM ('PNDG', 'NOAP');

-- Share the COPY layout and checks with late rows. LIKE does not copy
-- foreign keys. Add those to the three permanent tables below.
CREATE TEMP TABLE event_columns (
    chunk_time timestamptz NOT NULL,
    batch_id bigint NOT NULL,
    feed_id ingestion.feed_id NOT NULL,
    series_id bigint NOT NULL,
    file_version_id bigint NOT NULL,
    line ingestion.line_number NOT NULL,
    raw_line text NOT NULL,
    source_sequence market.source_sequence,
    scheme market.id_scheme,
    instrument market.instrument_code,
    CHECK ((scheme IS NULL) = (instrument IS NULL)),
    received_ns bigint NOT NULL,
    distributed_ns bigint
) ON COMMIT DROP;

CREATE TEMP TABLE quote_columns (
    bid market.amount,
    bid_unit market.price_unit,
    bid_notation market.notation,
    bid_size market.quantity,
    offer market.amount,
    offer_unit market.price_unit,
    offer_notation market.notation,
    offer_size market.quantity,
    CHECK (num_nonnulls(bid, bid_unit, bid_size) IN (0, 3) AND (bid IS NOT NULL OR bid_notation IS NULL)),
    CHECK (num_nonnulls(offer, offer_unit, offer_size) IN (0, 3) AND (offer IS NOT NULL OR offer_notation IS NULL))
) ON COMMIT DROP;

CREATE TEMP TABLE trade_columns (
    published_ns bigint,
    executed_ns bigint,
    execution_mic market.mic,
    lifecycle market.lifecycle,
    transaction_id ingestion.text_id,
    flags text[],
    price market.amount,
    price_unit market.price_unit,
    notation market.notation,
    missing_price market.missing_price,
    quantity market.quantity,
    notional market.amount,
    notional_currency market.currency,
    CHECK (notional IS NOT NULL OR notional_currency IS NULL),
    CHECK ((price IS NULL) = (price_unit IS NULL) AND (price IS NOT NULL OR notation IS NULL)),
    CHECK (lifecycle IS NULL OR (
        coalesce(published_ns, executed_ns) IS NOT NULL
        AND num_nonnulls(price, missing_price) = 1
        AND (lifecycle = 'new' OR transaction_id IS NOT NULL)
        AND flags IS NOT NULL AND array_position(flags, NULL) IS NULL
        AND (lifecycle = 'cancel') = ('CANC' = ANY(flags))
        AND (lifecycle = 'amend') = ('AMND' = ANY(flags))
    ))
) ON COMMIT DROP;

CREATE TABLE market.quote_events (
    LIKE event_columns INCLUDING CONSTRAINTS,
    LIKE quote_columns INCLUDING CONSTRAINTS,
    CHECK (distributed_ns IS NOT NULL AND chunk_time = market.floor_micros(distributed_ns))
);
CREATE TABLE market.trade_reports (
    LIKE event_columns INCLUDING CONSTRAINTS,
    LIKE trade_columns INCLUDING CONSTRAINTS,
    CHECK (lifecycle IS NOT NULL),
    CHECK (chunk_time = market.floor_micros(coalesce(published_ns, executed_ns)))
);
CREATE TABLE market.late_events (
    LIKE event_columns INCLUDING CONSTRAINTS,
    LIKE quote_columns INCLUDING CONSTRAINTS,
    LIKE trade_columns INCLUDING CONSTRAINTS,
    stream market.stream NOT NULL,
    CHECK (chunk_time = market.floor_micros(received_ns)),
    CHECK (CASE stream WHEN 'quote' THEN
        distributed_ns IS NOT NULL AND num_nonnulls(lifecycle, published_ns, executed_ns,
            execution_mic, transaction_id, flags, price, missing_price, quantity, notional) = 0
        WHEN 'trade' THEN lifecycle IS NOT NULL AND bid IS NULL AND offer IS NULL END)
);

DO $$
DECLARE
    events regclass;
BEGIN
    FOREACH events IN ARRAY ARRAY['market.quote_events'::regclass, 'market.trade_reports'::regclass,
                                  'market.late_events'::regclass]
    LOOP
        EXECUTE format('ALTER TABLE %s
            ADD FOREIGN KEY (batch_id, file_version_id) REFERENCES ingestion.batches (batch_id, file_version_id),
            ADD FOREIGN KEY (file_version_id, feed_id, received_ns)
                REFERENCES ingestion.file_versions (file_version_id, feed_id, received_ns),
            ADD FOREIGN KEY (series_id, feed_id) REFERENCES ref.event_series (series_id, feed_id)', events);
        PERFORM public.create_hypertable(events, public.by_range('chunk_time', interval '1 day'));
        EXECUTE format('CREATE INDEX ON %s (series_id, chunk_time, file_version_id, line)', events);
        EXECUTE format('CREATE INDEX ON %s (feed_id, chunk_time, file_version_id, line)', events);
        EXECUTE format('ALTER TABLE %s SET (timescaledb.enable_columnstore,
            timescaledb.segmentby = ''series_id'', timescaledb.orderby = ''chunk_time, file_version_id, line'')', events);
        CALL public.add_columnstore_policy(events, after => interval '1 day');
    END LOOP;
END $$;

-- SourceRow is (file version, line). The file claim and unique lines in
-- staging prevent replay without a second, unpartitioned copy of every event.
CREATE VIEW ingestion.source_rows AS
    SELECT file_version_id, line, batch_id, series_id, raw_line FROM market.quote_events
    UNION ALL SELECT file_version_id, line, batch_id, series_id, raw_line FROM market.trade_reports
    UNION ALL SELECT file_version_id, line, batch_id, series_id, raw_line FROM market.late_events;

-- Only resolved economic identities enter the cross-time map. The scope
-- and revision order come from the feed's lifecycle rule.
CREATE TABLE market.trade_revisions (
    feed_id ingestion.feed_id NOT NULL,
    scope text NOT NULL,
    transaction_id ingestion.text_id NOT NULL,
    revision bigint NOT NULL CHECK (revision > 0),
    file_version_id bigint NOT NULL REFERENCES ingestion.file_versions,
    line ingestion.line_number NOT NULL,
    PRIMARY KEY (feed_id, scope, transaction_id, revision),
    UNIQUE (file_version_id, line)
);
CREATE TABLE market.later_reports (
    execution_day date,
    series_id bigint REFERENCES ref.event_series,
    batch_id bigint REFERENCES ingestion.batches,
    PRIMARY KEY (execution_day, series_id, batch_id)
);
