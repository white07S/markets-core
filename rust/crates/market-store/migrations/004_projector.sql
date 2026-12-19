-- A trade report keeps the digest of its whole line, as the adapter computed it,
-- apart from its publication and distribution times and its lifecycle flags: a
-- cancellation is accepted only when it repeats the line, columns the event
-- type does not hold included. Reports committed before have none.
CREATE DOMAIN market.sha256 AS bytea CHECK (octet_length(VALUE) = 32);
ALTER TABLE market.trade_reports ADD COLUMN line_digest market.sha256;
ALTER TABLE market.late_events ADD COLUMN line_digest market.sha256;

-- The projector applies committed batches to the serving tables and advances the
-- projection head Q. Its own record of every trade report's place in its chain:
-- the status the lifecycle rule gave it, the batch that last changed it, and the
-- times the effective view and the latest trade are found by. Reports without a
-- transaction id cannot be corrected and are effective without a rule. A report
-- of a file version that does not count (see market.uncounted_versions) is
-- 'held' or 'replaced': it is in no chain and no figure.
CREATE TYPE market.trade_status AS ENUM
    ('effective', 'superseded', 'cancelled', 'cancellation', 'orphan', 'unresolved', 'replaced', 'held');
CREATE TABLE market.trade_lifecycle (
    file_version_id bigint NOT NULL,
    line ingestion.line_number NOT NULL,
    batch_id bigint NOT NULL REFERENCES ingestion.batches,
    feed_id ingestion.feed_id NOT NULL,
    series_id bigint NOT NULL,
    late boolean NOT NULL,
    chunk_time timestamptz NOT NULL,
    at_ns bigint NOT NULL,
    source_sequence market.source_sequence,
    bar_ns bigint NOT NULL,
    transaction_id ingestion.text_id,
    status market.trade_status NOT NULL,
    rule_name text,
    rule_version integer,
    changed_batch bigint NOT NULL REFERENCES ingestion.batches CHECK (changed_batch >= batch_id),
    PRIMARY KEY (file_version_id, line),
    FOREIGN KEY (batch_id, file_version_id) REFERENCES ingestion.batches (batch_id, file_version_id),
    FOREIGN KEY (series_id, feed_id) REFERENCES ref.event_series (series_id, feed_id),
    CHECK ((transaction_id IS NULL AND rule_name IS NULL AND rule_version IS NULL
            AND status IN ('effective', 'replaced', 'held'))
        OR (transaction_id IS NOT NULL AND rule_name = 'echo-tid-chain' AND rule_version = 1))
);
CREATE INDEX ON market.trade_lifecycle (feed_id, transaction_id) WHERE transaction_id IS NOT NULL;
CREATE INDEX ON market.trade_lifecycle (series_id, bar_ns) WHERE status = 'effective';
CREATE INDEX ON market.trade_lifecycle (series_id, at_ns);
CREATE INDEX ON market.trade_lifecycle (file_version_id);

-- One version of a logical file counts at a time. A version committed after
-- another of its logical file is held until a review names it the replacement;
-- the version a review replaces is withdrawn. The projector keeps these here,
-- and every figure leaves them out.
CREATE TABLE market.uncounted_versions (
    file_version_id bigint PRIMARY KEY REFERENCES ingestion.file_versions,
    reason text NOT NULL CHECK (reason IN ('held', 'replaced')),
    changed_batch bigint NOT NULL REFERENCES ingestion.batches
);

-- The latest trade is a report as stored: without a price it keeps its unit and
-- notation, and need not give a reason. Replace the two v2 checks it copied from
-- the trade columns, as migration 3 did on the event tables.
DO $$
DECLARE
    stale text;
    dropped integer := 0;
BEGIN
    FOR stale IN
        SELECT conname FROM pg_catalog.pg_constraint
         WHERE conrelid = 'serving_v2.latest_trade'::regclass AND contype = 'c'
           AND (pg_catalog.pg_get_constraintdef(oid) LIKE '%(price_unit IS NULL)%'
                OR pg_catalog.pg_get_constraintdef(oid) LIKE '%num_nonnulls(price, missing_price) = 1%')
    LOOP
        EXECUTE format('ALTER TABLE serving_v2.latest_trade DROP CONSTRAINT %I', stale);
        dropped := dropped + 1;
    END LOOP;
    IF dropped <> 2 THEN
        RAISE EXCEPTION 'expected two v2 trade price checks on serving_v2.latest_trade, found %', dropped;
    END IF;
    ALTER TABLE serving_v2.latest_trade
        ADD CONSTRAINT trade_price CHECK (num_nonnulls(price, missing_price) <= 1),
        ADD CONSTRAINT trade_report CHECK (
            coalesce(published_ns, executed_ns) IS NOT NULL
            AND (lifecycle = 'new' OR transaction_id IS NOT NULL)
            AND flags IS NOT NULL AND array_position(flags, NULL) IS NULL
            AND (lifecycle = 'cancel') = ('CANC' = ANY(flags))
            AND (lifecycle = 'amend') = ('AMND' = ANY(flags)));
END $$;

-- The latest quote is replaced only by a later one in the full ordering key.
ALTER TABLE serving_v2.latest_quote ADD COLUMN source_sequence market.source_sequence;
-- A day's breakdown carries the latest availability of the bars it sums.
ALTER TABLE serving_v2.trade_minute ADD COLUMN last_available_ns bigint;

-- Reports and quotes per series and minute as published, so a feed's minute and
-- day, distinct series included, are summed without scanning the events again.
CREATE TABLE serving_v2.series_minute (
    series_id bigint NOT NULL,
    feed_id ingestion.feed_id NOT NULL,
    minute timestamptz NOT NULL,
    batch_id bigint NOT NULL REFERENCES ingestion.batches,
    quotes bigint NOT NULL CHECK (quotes >= 0),
    reports bigint NOT NULL CHECK (reports >= 0),
    last_available_ns bigint NOT NULL,
    PRIMARY KEY (series_id, minute),
    FOREIGN KEY (series_id, feed_id) REFERENCES ref.event_series (series_id, feed_id)
);
CREATE INDEX ON serving_v2.series_minute (feed_id, minute);

GRANT SELECT ON market.trade_lifecycle, market.uncounted_versions, serving_v2.series_minute
    TO markets_ingest, markets_read, markets_publish, markets_evict;
GRANT INSERT, UPDATE ON market.trade_lifecycle TO markets_ingest;
GRANT INSERT, UPDATE, DELETE ON market.uncounted_versions TO markets_ingest;
GRANT INSERT, UPDATE, DELETE ON serving_v2.series_minute TO markets_ingest;

-- A review counts from the ingestion head at the moment it is inserted: the
-- projector applies it as soon as it has projected that batch, without waiting
-- for another, and a replay applies it at that batch. The head is read under a
-- share lock on its row, so no batch commits between reading and inserting.
ALTER TABLE ingestion.replacements ADD COLUMN effective_batch bigint CHECK (effective_batch >= 0);
UPDATE ingestion.replacements SET effective_batch = 0;
ALTER TABLE ingestion.replacements ALTER COLUMN effective_batch SET NOT NULL;
CREATE FUNCTION ingestion.replacement_counts_from_head() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    SELECT coalesce(ingested, 0) INTO NEW.effective_batch FROM ingestion.heads FOR SHARE;
    RETURN NEW;
END $$;
CREATE TRIGGER replacement_counts_from_head BEFORE INSERT ON ingestion.replacements
    FOR EACH ROW EXECUTE FUNCTION ingestion.replacement_counts_from_head();
