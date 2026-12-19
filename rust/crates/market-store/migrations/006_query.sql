-- A query finds the trade reports of a series by the time they count at in the effective view,
-- whatever status the projector gave them: at a knowledge cutoff or an earlier batch a report
-- can be effective that is no longer. The partial index of migration 4 covers effective ones.
CREATE INDEX ON market.trade_lifecycle (series_id, bar_ns);

-- A review recorded while the ingestion head is at batch n counts from n, so the batch alone
-- does not say which reviews an answer saw. Number the reviews in the order they commit, and
-- keep the count beside the heads: an answer is as of (batch, reviews), and that pair names one
-- state forever. Taking the heads row for update serializes reviews with each other and with
-- commits, so a number is never seen before a smaller one, and an aborted review leaves no gap.
ALTER TABLE ingestion.heads ADD COLUMN reviewed bigint NOT NULL DEFAULT 0 CHECK (reviewed >= 0);
ALTER TABLE ingestion.replacements ADD COLUMN sequence bigint CHECK (sequence > 0);
UPDATE ingestion.replacements r SET sequence = s.n
  FROM (SELECT previous_id, row_number() OVER (ORDER BY effective_batch, previous_id) AS n
          FROM ingestion.replacements) s
 WHERE r.previous_id = s.previous_id;
UPDATE ingestion.heads SET reviewed = (SELECT count(*) FROM ingestion.replacements);
ALTER TABLE ingestion.replacements ALTER COLUMN sequence SET NOT NULL, ADD UNIQUE (sequence);

CREATE OR REPLACE FUNCTION ingestion.replacement_counts_from_head() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    UPDATE ingestion.heads SET reviewed = reviewed + 1
    RETURNING coalesce(ingested, 0), reviewed INTO NEW.effective_batch, NEW.sequence;
    RETURN NEW;
END $$;
GRANT UPDATE (reviewed) ON ingestion.heads TO markets_ingest;
