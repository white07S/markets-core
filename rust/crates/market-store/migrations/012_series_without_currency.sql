-- A report priced in percent of nominal may give no price currency (issue #68). Its
-- instrument-keyed series records that none was reported: the currency is NULL, and no currency
-- is inferred from the notional. The other parts of an instrument key stay required. The unique
-- constraint is NULLS NOT DISTINCT, so such rows share one series per feed, instrument and MIC,
-- apart from the same instrument's series in a currency. Which rows may omit the currency (only
-- the percentage notation) is the key rule's to decide (market-core), not the table's.
ALTER TABLE ref.event_series
    DROP CONSTRAINT event_series_check,
    ADD CONSTRAINT event_series_check
        CHECK ((source_venue IS NOT NULL AND book_id IS NOT NULL
                AND num_nonnulls(scheme, instrument, mic, currency) = 0)
            OR (source_venue IS NULL AND book_id IS NULL
                AND num_nonnulls(scheme, instrument, mic) = 3));
