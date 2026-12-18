-- A writer reserves a file version id before parsing, so every event can carry
-- it, and inserts the version with that id in the commit that claims it.
DO $$
BEGIN
    EXECUTE format('GRANT USAGE ON SEQUENCE %s TO markets_ingest',
                   pg_catalog.pg_get_serial_sequence('ingestion.file_versions', 'file_version_id'));
END $$;

-- The ingestion head names the last committed batch. Readers and the projector
-- rely on it never moving back, whoever writes the row.
CREATE FUNCTION ingestion.ingested_moves_forward() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp
AS $$
BEGIN
    IF OLD.ingested IS NOT NULL AND (NEW.ingested IS NULL OR NEW.ingested < OLD.ingested) THEN
        RAISE EXCEPTION 'the ingestion head moves only forward (% to %)', OLD.ingested, NEW.ingested
            USING ERRCODE = 'check_violation';
    END IF;
    RETURN NEW;
END $$;
CREATE TRIGGER ingested_moves_forward BEFORE UPDATE OF ingested ON ingestion.heads
    FOR EACH ROW EXECUTE FUNCTION ingestion.ingested_moves_forward();
