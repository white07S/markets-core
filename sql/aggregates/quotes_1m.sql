-- Quotes per minute, per instrument. Every view of a day or a window reads this, not the rows.
-- first_at and last_at let minutes be rolled up into longer bars with the right open and close.
-- The mid's open and close come from two-sided quotes only: a one-sided quote never makes them missing.
CREATE MATERIALIZED VIEW {aggregate} WITH (timescaledb.continuous, timescaledb.materialized_only = false) AS
SELECT feed, isin, time_bucket(INTERVAL '1 minute', ts) AS bucket,
       count(*)             AS updates,
       min(ts)              AS first_at,
       max(ts)              AS last_at,
       last(bid, ts)        AS bid,
       last(bid_size, ts)   AS bid_size,
       last(offer, ts)      AS offer,
       last(offer_size, ts) AS offer_size,
       first((bid + offer) / 2, ts) FILTER (WHERE bid IS NOT NULL AND offer IS NOT NULL) AS open,
       max((bid + offer) / 2)       AS high,
       min((bid + offer) / 2)       AS low,
       last((bid + offer) / 2, ts) FILTER (WHERE bid IS NOT NULL AND offer IS NOT NULL) AS close
FROM quotes
GROUP BY feed, isin, bucket
WITH NO DATA;

SELECT add_continuous_aggregate_policy('{aggregate}', start_offset => INTERVAL '3 days', end_offset => INTERVAL '1 minute',
                                       schedule_interval => INTERVAL '2 minutes');
