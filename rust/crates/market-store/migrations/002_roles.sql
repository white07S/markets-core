-- Group roles only. Fail on a name collision rather than trusting an
-- unrelated role's attributes or inherited privileges.
CREATE ROLE markets_ingest NOLOGIN;
CREATE ROLE markets_read NOLOGIN;
CREATE ROLE markets_publish NOLOGIN;
CREATE ROLE markets_evict NOLOGIN;

GRANT USAGE ON SCHEMA ref, ingestion, market, serving_v2
    TO markets_ingest, markets_read, markets_publish, markets_evict;
-- ref and ingestion can already exist. Grant access only to our relations there.
GRANT SELECT ON ref.event_series, ingestion.file_versions, ingestion.replacements,
    ingestion.batches, ingestion.heads, ingestion.seals, ingestion.affected_ranges,
    ingestion.projection_work, ingestion.feed_coverage, ingestion.processing_errors,
    ingestion.unresolved_identifiers, ingestion.source_rows
    TO markets_ingest, markets_read, markets_publish, markets_evict;
GRANT SELECT ON ALL TABLES IN SCHEMA market, serving_v2
    TO markets_ingest, markets_read, markets_publish, markets_evict;

GRANT INSERT ON ref.event_series, ingestion.file_versions, ingestion.replacements,
    ingestion.batches, ingestion.affected_ranges, ingestion.processing_errors,
    market.quote_events, market.trade_reports, market.late_events,
    market.trade_revisions, market.later_reports TO markets_ingest;
GRANT INSERT, UPDATE ON ingestion.feed_coverage, ingestion.projection_work,
    ingestion.seals, ingestion.unresolved_identifiers TO markets_ingest;
GRANT UPDATE (ingested, projected) ON ingestion.heads TO markets_ingest;
GRANT UPDATE (verified) ON ingestion.heads TO markets_publish;
GRANT INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA serving_v2 TO markets_ingest;

-- TimescaleDB requires owner privileges for drop_chunks. Keep ownership
-- (including policy jobs) with the migrator. Delegate only this operation
-- on the specified hypertables, never on a caller-supplied arbitrary table.
CREATE FUNCTION market.drop_chunks(target regclass, before_time timestamptz, after_time timestamptz)
RETURNS SETOF text LANGUAGE plpgsql SECURITY DEFINER STRICT
SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF target NOT IN ('market.quote_events'::regclass, 'market.trade_reports'::regclass,
                      'market.late_events'::regclass, 'serving_v2.quote_minute'::regclass,
                      'serving_v2.trade_minute'::regclass) THEN
        RAISE EXCEPTION 'not an event store hypertable' USING ERRCODE = 'insufficient_privilege';
    END IF;
    RETURN QUERY SELECT public.drop_chunks(target, older_than => before_time, newer_than => after_time);
END $$;
REVOKE ALL ON FUNCTION market.drop_chunks(regclass, timestamptz, timestamptz) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION market.drop_chunks(regclass, timestamptz, timestamptz) TO markets_evict;
