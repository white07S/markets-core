-- A query finds the trade reports of a series by the time they count at in the effective view,
-- whatever status the projector gave them: at a knowledge cutoff or an earlier batch a report
-- can be effective that is no longer. The partial index of migration 4 covers effective ones.
CREATE INDEX ON market.trade_lifecycle (series_id, bar_ns);
