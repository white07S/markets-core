-- A query finds the trade reports of a series by the time they count at in the effective view,
-- whatever status the projector gave them: at a knowledge cutoff or an earlier batch a report
-- can be effective that is no longer. The partial index of migration 4 covers effective ones.
CREATE INDEX ON market.trade_lifecycle (series_id, bar_ns);

-- Whether a version is the first of its logical file with a batch: the version that counts
-- until a review replaces it.
CREATE FUNCTION ingestion.first_of_file(version bigint) RETURNS boolean
LANGUAGE sql STABLE PARALLEL SAFE
RETURN EXISTS (
    SELECT 1 FROM ingestion.file_versions f
      JOIN ingestion.batches b ON b.file_version_id = f.file_version_id
     WHERE f.file_version_id = version
       AND NOT EXISTS (SELECT 1 FROM ingestion.file_versions o
                         JOIN ingestion.batches ob ON ob.file_version_id = o.file_version_id
                        WHERE o.feed_id = f.feed_id AND o.logical_name = f.logical_name
                          AND ob.batch_id < b.batch_id));

-- One chain of reviews per logical file: from its first version, each review replaces the
-- version the last one put in, and a version enters the chain once. Otherwise two versions of
-- one file could count at once (a review of a held version recorded before the review that
-- releases it). Refuse to migrate reviews that break this, rather than guess which one stands:
-- every review must be reachable from a first version, no first version may be a replacement,
-- and along a chain the batch a review counts from never goes back.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM ingestion.replacements WHERE ingestion.first_of_file(replacement_id))
       OR EXISTS (
           WITH RECURSIVE reach(id) AS (
               SELECT previous_id FROM ingestion.replacements WHERE ingestion.first_of_file(previous_id)
               UNION
               SELECT r.replacement_id FROM reach JOIN ingestion.replacements r ON r.previous_id = reach.id)
           SELECT 1 FROM ingestion.replacements WHERE previous_id NOT IN (SELECT id FROM reach))
       OR EXISTS (SELECT 1 FROM ingestion.replacements a
                    JOIN ingestion.replacements b ON b.previous_id = a.replacement_id
                   WHERE b.effective_batch < a.effective_batch)
    THEN
        RAISE EXCEPTION 'ingestion.replacements holds reviews that are not one chain per logical file; correct them before migrating'
            USING ERRCODE = 'check_violation';
    END IF;
END $$;

-- A review recorded while the ingestion head is at batch n counts from n, so the batch alone
-- does not say which reviews an answer saw. Number the reviews in the order they commit, and
-- keep the count beside the heads: an answer is as of (batch, reviews), and that pair names one
-- state forever. Taking the heads row for update serializes reviews with each other and with
-- commits, so a number is never seen before a smaller one, and an aborted review leaves no gap.
-- Existing reviews are numbered along their chains.
ALTER TABLE ingestion.heads ADD COLUMN reviewed bigint NOT NULL DEFAULT 0 CHECK (reviewed >= 0);
ALTER TABLE ingestion.replacements ADD COLUMN sequence bigint CHECK (sequence > 0);
WITH RECURSIVE depth(id, n) AS (
    SELECT previous_id, 0 FROM ingestion.replacements WHERE ingestion.first_of_file(previous_id)
    UNION ALL
    SELECT r.replacement_id, depth.n + 1 FROM depth JOIN ingestion.replacements r ON r.previous_id = depth.id)
UPDATE ingestion.replacements r SET sequence = s.n
  FROM (SELECT r.previous_id,
               row_number() OVER (ORDER BY r.effective_batch, d.n, r.previous_id) AS n
          FROM ingestion.replacements r JOIN depth d ON d.id = r.previous_id) s
 WHERE r.previous_id = s.previous_id;
UPDATE ingestion.heads SET reviewed = (SELECT count(*) FROM ingestion.replacements);
ALTER TABLE ingestion.replacements ALTER COLUMN sequence SET NOT NULL, ADD UNIQUE (sequence);

CREATE OR REPLACE FUNCTION ingestion.replacement_counts_from_head() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    UPDATE ingestion.heads SET reviewed = reviewed + 1
    RETURNING coalesce(ingested, 0), reviewed INTO NEW.effective_batch, NEW.sequence;
    -- Under the heads row lock: every earlier review is committed and seen.
    IF NOT (ingestion.first_of_file(NEW.previous_id)
            OR EXISTS (SELECT 1 FROM ingestion.replacements r WHERE r.replacement_id = NEW.previous_id)) THEN
        RAISE EXCEPTION 'version % is not the one that counts for its file: review the version that replaced it last',
            NEW.previous_id USING ERRCODE = 'check_violation';
    END IF;
    IF ingestion.first_of_file(NEW.replacement_id)
       OR EXISTS (SELECT 1 FROM ingestion.replacements r WHERE r.previous_id = NEW.replacement_id) THEN
        RAISE EXCEPTION 'version % is already in the review chain of its file', NEW.replacement_id
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
GRANT UPDATE (reviewed) ON ingestion.heads TO markets_ingest;
