-- The prototype has its own serving.feed_minute. Keep all v2 projections
-- together and record the batch that last changed each row.
CREATE TABLE serving_v2.latest_quote (
    series_id bigint PRIMARY KEY REFERENCES ref.event_series,
    batch_id bigint NOT NULL REFERENCES ingestion.batches,
    file_version_id bigint NOT NULL REFERENCES ingestion.file_versions,
    line ingestion.line_number NOT NULL,
    distributed_ns bigint NOT NULL,
    status text NOT NULL,
    LIKE quote_columns INCLUDING CONSTRAINTS
);
CREATE TABLE serving_v2.latest_trade (
    series_id bigint PRIMARY KEY REFERENCES ref.event_series,
    batch_id bigint NOT NULL REFERENCES ingestion.batches,
    file_version_id bigint NOT NULL REFERENCES ingestion.file_versions,
    line ingestion.line_number NOT NULL,
    status text NOT NULL,
    LIKE trade_columns INCLUDING CONSTRAINTS,
    CHECK (lifecycle IS NOT NULL)
);

CREATE TEMP TABLE bar_columns (
    minute timestamptz NOT NULL,
    series_id bigint NOT NULL,
    unit market.price_unit,
    notation market.notation,
    batch_id bigint NOT NULL,
    first_ns bigint NOT NULL,
    last_ns bigint NOT NULL CHECK (last_ns >= first_ns),
    open market.amount,
    high market.amount,
    low market.amount,
    close market.amount
) ON COMMIT DROP;

CREATE TABLE serving_v2.quote_minute (
    LIKE bar_columns INCLUDING CONSTRAINTS,
    LIKE quote_columns INCLUDING CONSTRAINTS,
    updates bigint NOT NULL CHECK (updates > 0),
    spread_time_sum market.amount,
    valid_ns bigint CHECK (valid_ns BETWEEN 0 AND 60000000000),
    UNIQUE NULLS NOT DISTINCT (series_id, minute, unit, notation)
);
CREATE TABLE serving_v2.trade_minute (
    LIKE bar_columns INCLUDING CONSTRAINTS,
    execution_mic market.mic,
    reports bigint NOT NULL CHECK (reports > 0),
    priced_first_ns bigint,
    priced_last_ns bigint,
    quantity market.quantity,
    priced_quantity market.quantity,
    price_quantity market.amount,
    cash_turnover market.amount,
    UNIQUE NULLS NOT DISTINCT (series_id, minute, unit, notation, execution_mic)
);

CREATE TEMP TABLE summary_columns (
    feed_id ingestion.feed_id NOT NULL,
    batch_id bigint NOT NULL,
    last_available_ns bigint,
    pending boolean NOT NULL,
    quotes bigint NOT NULL CHECK (quotes >= 0),
    reports bigint NOT NULL CHECK (reports >= 0),
    series_count bigint NOT NULL CHECK (series_count >= 0)
) ON COMMIT DROP;

CREATE TABLE serving_v2.feed_minute (
    LIKE summary_columns INCLUDING CONSTRAINTS,
    minute timestamptz NOT NULL,
    PRIMARY KEY (feed_id, minute)
);
CREATE TABLE serving_v2.feed_day (
    LIKE summary_columns INCLUDING CONSTRAINTS,
    day date NOT NULL,
    PRIMARY KEY (feed_id, day)
);
CREATE TEMP TABLE breakdown_columns (
    LIKE summary_columns INCLUDING CONSTRAINTS,
    day date NOT NULL,
    unit market.price_unit,
    notation market.notation,
    quantity market.quantity,
    priced_quantity market.quantity,
    price_quantity market.amount,
    cash_turnover market.amount
) ON COMMIT DROP;
CREATE TABLE serving_v2.instrument_day (
    LIKE breakdown_columns INCLUDING CONSTRAINTS,
    instrument_id bigint NOT NULL CHECK (instrument_id > 0),
    UNIQUE NULLS NOT DISTINCT (feed_id, day, instrument_id, unit, notation)
);
CREATE TABLE serving_v2.venue_day (
    LIKE breakdown_columns INCLUDING CONSTRAINTS,
    mic market.mic NOT NULL,
    UNIQUE NULLS NOT DISTINCT (feed_id, day, mic, unit, notation)
);
CREATE TABLE serving_v2.currency_day (
    LIKE breakdown_columns INCLUDING CONSTRAINTS,
    currency market.currency NOT NULL,
    UNIQUE NULLS NOT DISTINCT (feed_id, day, currency, unit, notation)
);

DO $$
DECLARE
    bars regclass;
BEGIN
    FOREACH bars IN ARRAY ARRAY['serving_v2.quote_minute'::regclass, 'serving_v2.trade_minute'::regclass]
    LOOP
        EXECUTE format('ALTER TABLE %s
            ADD FOREIGN KEY (batch_id) REFERENCES ingestion.batches,
            ADD FOREIGN KEY (series_id) REFERENCES ref.event_series', bars);
        PERFORM public.create_hypertable(bars, public.by_range('minute', interval '1 day'));
        EXECUTE format('ALTER TABLE %s SET (timescaledb.enable_columnstore,
            timescaledb.segmentby = ''series_id'', timescaledb.orderby = ''minute'')', bars);
        CALL public.add_columnstore_policy(bars, after => interval '1 day');
    END LOOP;
END $$;
