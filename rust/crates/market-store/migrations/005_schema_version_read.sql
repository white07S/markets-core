-- A program that writes to the store checks its schema at start (market_store::verify) under
-- its own login, which holds one of the group roles: each may read the migration history.
GRANT SELECT ON ingestion.schema_version
    TO markets_ingest, markets_read, markets_publish, markets_evict;
