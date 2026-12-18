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

-- A trade report without a price keeps the unit and notation it states, and a
-- blank price need not give a reason (none is invented). Replace the two v2
-- checks that required a price or a reason, and a unit only with a price.
-- They were copied by LIKE under generated names, so find them by definition
-- and refuse to go on unless both are found on each table.
DO $$
DECLARE
    events regclass;
    stale text;
    dropped integer;
BEGIN
    FOREACH events IN ARRAY ARRAY['market.trade_reports'::regclass, 'market.late_events'::regclass]
    LOOP
        dropped := 0;
        FOR stale IN
            SELECT conname FROM pg_catalog.pg_constraint
             WHERE conrelid = events AND contype = 'c'
               AND (pg_catalog.pg_get_constraintdef(oid) LIKE '%(price_unit IS NULL)%'
                    OR pg_catalog.pg_get_constraintdef(oid) LIKE '%num_nonnulls(price, missing_price) = 1%')
        LOOP
            EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I', events, stale);
            dropped := dropped + 1;
        END LOOP;
        IF dropped <> 2 THEN
            RAISE EXCEPTION 'expected two v2 trade price checks on %, found %', events, dropped;
        END IF;
        EXECUTE format('ALTER TABLE %s
            ADD CONSTRAINT trade_price CHECK (num_nonnulls(price, missing_price) <= 1
                AND (lifecycle IS NOT NULL OR num_nonnulls(price, price_unit, notation, missing_price) = 0)),
            ADD CONSTRAINT trade_report CHECK (lifecycle IS NULL OR (
                coalesce(published_ns, executed_ns) IS NOT NULL
                AND (lifecycle = ''new'' OR transaction_id IS NOT NULL)
                AND flags IS NOT NULL AND array_position(flags, NULL) IS NULL
                AND (lifecycle = ''cancel'') = (''CANC'' = ANY(flags))
                AND (lifecycle = ''amend'') = (''AMND'' = ANY(flags))))', events);
    END LOOP;
END $$;
