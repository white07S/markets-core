-- The projector changes the serving tables when it applies a review, without Q moving: a reader
-- that keyed what it read on Q alone could keep rows from before the review. Keep, beside the
-- heads, how many reviews the projector has applied. A review counts from the ingestion head at
-- its insertion and is numbered under the same lock, so the reviews that count by any batch are
-- the first ones recorded, and the projector applies them in that order: the applied reviews are
-- reviews 1 to `applied`. The serving tables are a function of batches 1 to Q and of those
-- reviews, and (projected, applied) names their state as a revision (batch, reviews) names an
-- answer's. The projector moves both in the transaction that writes the tables.
ALTER TABLE ingestion.heads
    ADD COLUMN applied bigint NOT NULL DEFAULT 0 CHECK (applied >= 0),
    ADD CHECK (applied <= reviewed);
UPDATE ingestion.heads SET applied = (
    SELECT count(*) FROM ingestion.replacements r
     WHERE EXISTS (SELECT 1 FROM market.uncounted_versions u
                    WHERE u.file_version_id = r.previous_id AND u.reason = 'replaced'));
GRANT UPDATE (applied) ON ingestion.heads TO markets_ingest;

-- A quote whose spread, mid or spread over a minute needs more than 28 digits cannot be
-- measured exactly (market-engine's bars::measurable). The projector leaves it out of the quote
-- bars, records it here when it projects its batch, and goes on. It stays an event, counts as published and can
-- be its series' latest quote. Like the projector's other tables, no foreign keys (migration 8).
CREATE TABLE market.quote_rejections (
    file_version_id bigint NOT NULL,
    line ingestion.line_number NOT NULL,
    batch_id bigint NOT NULL,
    series_id bigint NOT NULL,
    reason text NOT NULL,
    PRIMARY KEY (file_version_id, line)
);
CREATE INDEX ON market.quote_rejections (batch_id);

-- The line digest of a trade report stored without one (committed before migration 4), taken
-- once from its raw line and its file's header, so the report can still be matched against a
-- cancellation once raw lines are no longer kept. Kept apart from the event rows, which stay as
-- committed: an archive release holds them as they were, and is checked against them.
CREATE TABLE market.line_digests (
    file_version_id bigint NOT NULL,
    line ingestion.line_number NOT NULL,
    line_digest market.sha256 NOT NULL,
    PRIMARY KEY (file_version_id, line)
);

GRANT SELECT ON market.quote_rejections, market.line_digests
    TO markets_ingest, markets_read, markets_publish, markets_evict;
GRANT INSERT ON market.quote_rejections, market.line_digests TO markets_ingest;
