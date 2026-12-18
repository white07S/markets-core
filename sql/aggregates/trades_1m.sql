-- Trades per minute, per instrument, venue and currency, by publication time. Every view of a day
-- or a window reads this, not the rows.
-- Prices come from priced trades only, and so does their order: open and close are the first and
-- last priced trade (priced_first_at, priced_last_at, which rolls minutes and venues up into
-- longer bars); an unpriced report never moves them. VWAP is price_qty / priced_qty.
CREATE MATERIALIZED VIEW {aggregate} WITH (timescaledb.continuous, timescaledb.materialized_only = false) AS
SELECT feed, isin, venue, currency, time_bucket(INTERVAL '1 minute', published) AS bucket,
       count(*)         AS trades,
       sum(qty)         AS qty,
       sum(notional)    AS notional,
       sum(price * qty) AS price_qty,
       sum(qty) FILTER (WHERE price IS NOT NULL)            AS priced_qty,
       min(published)   AS first_at,
       max(published)   AS last_at,
       min(published) FILTER (WHERE price IS NOT NULL)      AS priced_first_at,
       max(published) FILTER (WHERE price IS NOT NULL)      AS priced_last_at,
       first(price, published) FILTER (WHERE price IS NOT NULL) AS open,
       max(price)       AS high,
       min(price)       AS low,
       last(price, published) FILTER (WHERE price IS NOT NULL)  AS close
FROM trades
GROUP BY feed, isin, venue, currency, bucket
WITH NO DATA;

SELECT add_continuous_aggregate_policy('{aggregate}', start_offset => INTERVAL '3 days', end_offset => INTERVAL '1 minute',
                                       schedule_interval => INTERVAL '2 minutes');
