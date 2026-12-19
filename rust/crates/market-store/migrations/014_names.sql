-- Instrument names. Every ISIN the store takes in is queued here, in the ledger's series
-- transaction, and `markets-engine` asks a naming source (OpenFIGI) for it. An answer is kept
-- as a source record in `ref`; a name is recorded by the rule `openfigi-isin-name` as an
-- instrument detail, on the instrument that holds the ISIN, or on a new one with the ISIN when
-- none does (docs/REFERENCE_DATA.md, section 9). The reference-data schema is applied before
-- this migration (market_store::migrate).

-- next_attempt: when to ask (again); NULL once named, by this rule or another source. An ISIN
-- being asked about holds a claim one minute ahead, which its answer must still find.
CREATE TABLE ingestion.name_queue (
    isin text COLLATE "C" PRIMARY KEY CHECK (ref.isin_is_valid(isin)),
    queued_at timestamptz NOT NULL DEFAULT now(),
    next_attempt timestamptz DEFAULT now()
);
CREATE INDEX name_queue_due ON ingestion.name_queue (next_attempt, isin)
    WHERE next_attempt IS NOT NULL;

GRANT SELECT, INSERT ON ingestion.name_queue TO markets_ingest;
GRANT UPDATE (next_attempt) ON ingestion.name_queue TO markets_ingest;
GRANT SELECT ON ingestion.name_queue, ingestion.reference_schema
    TO markets_ingest, markets_read, markets_publish, markets_evict;

-- markets-engine records names under its ingestion login. ref_writer itself belongs to no role
-- (ref.writer_role_unsafe); the ingestion role owns nothing in ref, so its logins cannot switch
-- the guards off either.
GRANT ref_writer TO markets_ingest;
-- What a reader needs for ref.isin_names_as_of.
GRANT SELECT ON ref.identifier, ref.instrument, ref.instrument_detail TO markets_read;

INSERT INTO ref.source (source, kind, name, url)
VALUES ('openfigi', 'vendor', 'OpenFIGI mapping API', 'https://www.openfigi.com/api')
ON CONFLICT (source) DO NOTHING;

-- An earlier answer of the rule for an ISIN, for the decision that supersedes it.
CREATE INDEX IF NOT EXISTS resolution_openfigi_isin ON ref.resolution ((subject->>'isin'))
    WHERE rule_name = 'openfigi-isin-name';

-- The ISINs taken in before this migration: those in series keys, and, for series keyed by a
-- venue's book, those in their events. This reads every stored event of such series once.
INSERT INTO ingestion.name_queue (isin)
SELECT isin FROM (
    SELECT instrument AS isin FROM ref.event_series WHERE scheme = 'isin'
    UNION
    SELECT instrument FROM market.quote_events
     WHERE scheme = 'isin' AND series_id IN (SELECT series_id FROM ref.event_series WHERE scheme IS NULL)
    UNION
    SELECT instrument FROM market.trade_reports
     WHERE scheme = 'isin' AND series_id IN (SELECT series_id FROM ref.event_series WHERE scheme IS NULL)
    UNION
    SELECT instrument FROM market.late_events
     WHERE scheme = 'isin' AND series_id IN (SELECT series_id FROM ref.event_series WHERE scheme IS NULL)
) seen
WHERE ref.isin_is_valid(isin)
ORDER BY isin
ON CONFLICT (isin) DO NOTHING;
