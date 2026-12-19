-- The projector's tables keep no foreign keys to the ledger's (ingestion.batches,
-- ingestion.file_versions, ref.event_series). Their rows are derived from events whose keys the
-- ledger checked when it committed them, and the projector alone writes them, so the keys add
-- nothing, while they cost:
--
-- * a deadlock. The minute bars are hypertables, and TimescaleDB copies a hypertable's foreign
--   keys onto each chunk it creates, under a SHARE ROW EXCLUSIVE lock on every table they
--   reference. The projector creates a chunk whenever a batch reaches a new day, so it took that
--   lock on ingestion.batches and ref.event_series in the middle of its transaction, while the
--   ledger held ROW EXCLUSIVE locks on both (new series first, the batch after) until it
--   committed.
-- * time. A check per derived row, with a row lock on the referenced row, cost more than
--   writing the row: thousands per batch.
--
-- Without them the projector takes no lock on a ledger table that a commit waits for.
DO $$
DECLARE
    projected regclass;
    expected integer;
    stale text;
    dropped integer;
BEGIN
    FOR projected, expected IN
        VALUES ('serving_v2.quote_minute'::regclass, 2), ('serving_v2.trade_minute'::regclass, 2),
               ('serving_v2.series_minute'::regclass, 2), ('serving_v2.latest_quote'::regclass, 3),
               ('serving_v2.latest_trade'::regclass, 3), ('market.trade_lifecycle'::regclass, 4)
    LOOP
        dropped := 0;
        FOR stale IN
            SELECT conname FROM pg_catalog.pg_constraint
             WHERE conrelid = projected AND contype = 'f'
               AND confrelid IN ('ingestion.batches'::regclass, 'ingestion.file_versions'::regclass,
                                 'ref.event_series'::regclass)
        LOOP
            EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', projected, stale);
            dropped := dropped + 1;
        END LOOP;
        IF dropped <> expected THEN
            RAISE EXCEPTION 'expected % foreign keys on %, found %', expected, projected, dropped;
        END IF;
    END LOOP;
END $$;

-- A day's venue and currency breakdowns are kept up to date by adding the minute bars a batch
-- writes and taking out those it replaces, rather than summed again from every bar of the day.
-- Each optional sum carries how many bars give it a value, so it is absent exactly when none of
-- the day's bars does.
DO $$
DECLARE
    breakdown text;
BEGIN
    FOREACH breakdown IN ARRAY ARRAY['venue_day', 'currency_day']
    LOOP
        EXECUTE format('ALTER TABLE serving_v2.%I
            ADD COLUMN quantity_bars bigint NOT NULL DEFAULT 0 CHECK (quantity_bars >= 0),
            ADD COLUMN priced_quantity_bars bigint NOT NULL DEFAULT 0 CHECK (priced_quantity_bars >= 0),
            ADD COLUMN price_quantity_bars bigint NOT NULL DEFAULT 0 CHECK (price_quantity_bars >= 0),
            ADD COLUMN cash_turnover_bars bigint NOT NULL DEFAULT 0 CHECK (cash_turnover_bars >= 0)', breakdown);
    END LOOP;
END $$;

UPDATE serving_v2.venue_day v
   SET quantity_bars = c.quantity, priced_quantity_bars = c.priced_quantity,
       price_quantity_bars = c.price_quantity, cash_turnover_bars = c.cash_turnover
  FROM (SELECT e.feed_id, (m.minute AT TIME ZONE 'UTC')::date AS day, m.execution_mic, m.unit, m.notation,
               count(m.quantity) AS quantity, count(m.priced_quantity) AS priced_quantity,
               count(m.price_quantity) AS price_quantity, count(m.cash_turnover) AS cash_turnover
          FROM serving_v2.trade_minute m JOIN ref.event_series e ON e.series_id = m.series_id
         WHERE m.execution_mic IS NOT NULL
         GROUP BY 1, 2, 3, 4, 5) c
 WHERE v.feed_id = c.feed_id AND v.day = c.day AND v.mic = c.execution_mic AND v.unit = c.unit
   AND v.notation IS NOT DISTINCT FROM c.notation;

UPDATE serving_v2.currency_day v
   SET quantity_bars = c.quantity, priced_quantity_bars = c.priced_quantity,
       price_quantity_bars = c.price_quantity, cash_turnover_bars = c.cash_turnover
  FROM (SELECT e.feed_id, (m.minute AT TIME ZONE 'UTC')::date AS day, m.unit, m.notation,
               count(m.quantity) AS quantity, count(m.priced_quantity) AS priced_quantity,
               count(m.price_quantity) AS price_quantity, count(m.cash_turnover) AS cash_turnover
          FROM serving_v2.trade_minute m JOIN ref.event_series e ON e.series_id = m.series_id
         WHERE m.unit ~ '^[A-Z]{3}$'
         GROUP BY 1, 2, 3, 4) c
 WHERE v.feed_id = c.feed_id AND v.day = c.day AND v.currency = c.unit
   AND v.notation IS NOT DISTINCT FROM c.notation;

-- The projector stores these sums without trailing zeros after the point, as the value of the
-- day's bars whatever came and went before; it used to keep the largest scale of the bars it
-- summed. Bring the rows it wrote to that form, so a store upgraded here holds what projecting
-- its batches again from empty writes.
UPDATE serving_v2.venue_day
   SET quantity = trim_scale(quantity), priced_quantity = trim_scale(priced_quantity),
       price_quantity = trim_scale(price_quantity), cash_turnover = trim_scale(cash_turnover);
UPDATE serving_v2.currency_day
   SET quantity = trim_scale(quantity), priced_quantity = trim_scale(priced_quantity),
       price_quantity = trim_scale(price_quantity), cash_turnover = trim_scale(cash_turnover);

-- Refuse to go on if a breakdown and its bars disagree, rather than keep counts that would make
-- a later sum wrong; from here on the table holds the rule.
DO $$
DECLARE
    breakdown text;
BEGIN
    FOREACH breakdown IN ARRAY ARRAY['venue_day', 'currency_day']
    LOOP
        EXECUTE format('ALTER TABLE serving_v2.%I ADD CONSTRAINT counted_sums CHECK (
            (quantity IS NULL) = (quantity_bars = 0)
            AND (priced_quantity IS NULL) = (priced_quantity_bars = 0)
            AND (price_quantity IS NULL) = (price_quantity_bars = 0)
            AND (cash_turnover IS NULL) = (cash_turnover_bars = 0))', breakdown);
    END LOOP;
END $$;

-- The projector writes a row of market.trade_lifecycle for every trade report, so each index on
-- it is paid for at every batch. Two serve no read another does not: one on file_version_id,
-- which the primary key (file_version_id, line) leads with, and one on (series_id, bar_ns) for
-- effective reports, which the index on (series_id, bar_ns) of migration 6 covers.
DO $$
DECLARE
    redundant regclass;
    dropped integer := 0;
BEGIN
    FOR redundant IN
        SELECT i.indexrelid::regclass FROM pg_catalog.pg_index i
         WHERE i.indrelid = 'market.trade_lifecycle'::regclass AND NOT i.indisprimary
           AND ((i.indpred IS NULL
                 AND ARRAY(SELECT a.attname::text FROM unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, n)
                             JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                            ORDER BY k.n) = ARRAY['file_version_id'])
             OR (i.indpred IS NOT NULL
                 AND ARRAY(SELECT a.attname::text FROM unnest(i.indkey::int2[]) WITH ORDINALITY AS k(attnum, n)
                             JOIN pg_catalog.pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = k.attnum
                            ORDER BY k.n) = ARRAY['series_id', 'bar_ns']))
    LOOP
        EXECUTE format('DROP INDEX %s', redundant);
        dropped := dropped + 1;
    END LOOP;
    IF dropped <> 2 THEN
        RAISE EXCEPTION 'expected two redundant indexes on market.trade_lifecycle, found %', dropped;
    END IF;
END $$;
