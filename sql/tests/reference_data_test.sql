-- As-of queries over the worked rows, and the guards, as tests. Run after sql/reference_data.sql,
-- sql/reference_data_examples.sql and sql/reference_data_warrant.sql:
--
--   psql -v ON_ERROR_STOP=1 -f sql/tests/reference_data_test.sql
--
-- Each block raises an error when an assertion fails. Everything runs in one transaction that
-- is rolled back, so the tests leave the database as they found it. The guards' checks are
-- deferred to commit; here they run at the end of each statement (SET CONSTRAINTS ALL
-- IMMEDIATE), so a statement that breaks a rule fails where it stands.

BEGIN;
SET LOCAL plpgsql.check_asserts = on;
SET CONSTRAINTS ALL IMMEDIATE;

-- Helpers for the tests only.

-- True when the statements, run in order, fail with the given SQLSTATE; any other error is raised.
CREATE FUNCTION pg_temp.fails_with(stmts text[], state text) RETURNS boolean
LANGUAGE plpgsql AS $$
DECLARE stmt text;
BEGIN
    FOREACH stmt IN ARRAY stmts LOOP
        EXECUTE stmt;
    END LOOP;
    RETURN false;
EXCEPTION WHEN OTHERS THEN
    IF SQLSTATE = state THEN RETURN true; END IF;
    RAISE;
END
$$;
CREATE FUNCTION pg_temp.fails_with(stmt text, state text) RETURNS boolean
LANGUAGE sql AS $$ SELECT pg_temp.fails_with(ARRAY[stmt], state) $$;

-- A new decision made now, with one source record as evidence, in one statement; returns its id.
CREATE FUNCTION pg_temp.decide(p_method text, p_outcome text DEFAULT 'linked', p_evidence bigint DEFAULT 1084,
                               p_supersedes bigint DEFAULT NULL, p_held text DEFAULT NULL) RETURNS bigint
LANGUAGE sql AS $$
    WITH r AS (
        INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, model_id,
                                    program_version, input_sha256, raw_output, decided_by, outcome,
                                    held_because, supersedes, decided_at)
        VALUES ('series', '{"test":true}', p_method,
                CASE WHEN p_method = 'rule' THEN 'test-rule' END, CASE WHEN p_method = 'rule' THEN '1' END,
                CASE WHEN p_method = 'model' THEN 'test-model' END, CASE WHEN p_method = 'model' THEN 'v1' END,
                CASE WHEN p_method = 'model' THEN repeat('0', 64) END, CASE WHEN p_method = 'model' THEN '{}' END,
                CASE WHEN p_method = 'manual' THEN 'tester@example.org' END,
                p_outcome, p_held, p_supersedes, now())
        RETURNING resolution_id),
    e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
          SELECT resolution_id, p_evidence FROM r)
    SELECT resolution_id FROM r
$$;

-- A decision dated p_at (this transaction is a backfill by the time it is used), with one
-- source record as evidence; returns its id.
CREATE FUNCTION pg_temp.decide_at(p_at timestamptz, p_evidence bigint, p_supersedes bigint DEFAULT NULL,
                                  p_method text DEFAULT 'rule') RETURNS bigint
LANGUAGE sql AS $$
    WITH r AS (
        INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, model_id, program_version,
                                    input_sha256, raw_output, outcome, supersedes, decided_at)
        VALUES ('series', '{"test":true}', p_method,
                CASE WHEN p_method = 'rule' THEN 'test-rule' END, CASE WHEN p_method = 'rule' THEN '1' END,
                CASE WHEN p_method = 'model' THEN 'test-model' END, CASE WHEN p_method = 'model' THEN 'v1' END,
                CASE WHEN p_method = 'model' THEN repeat('0', 64) END, CASE WHEN p_method = 'model' THEN '{}' END,
                'linked', p_supersedes, p_at)
        RETURNING resolution_id),
    e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, p_evidence FROM r)
    SELECT resolution_id FROM r
$$;

-- A new series of the feed `test-feed` (or another), keyed as given; returns its id.
CREATE FUNCTION pg_temp.series(p_isin text, p_mic text, p_currency text, p_notation text,
                               p_feed text DEFAULT 'test-feed') RETURNS bigint
LANGUAGE sql AS $$
    INSERT INTO ref.series (feed, isin, mic, currency, notation)
    VALUES (p_feed, p_isin, p_mic, p_currency, p_notation) RETURNING series_id
$$;

-- The decisions a link of this series to this instrument and listing relies on: the ISIN's
-- assignments, the listing and its periods, the feed's conventions.
CREATE FUNCTION pg_temp.relied(p_series bigint, p_instrument bigint, p_listing bigint) RETURNS bigint[]
LANGUAGE sql AS $$
    SELECT array_agg(DISTINCT x) FROM (
        SELECT i.resolution_id FROM ref.identifier i JOIN ref.series s ON s.series_id = p_series
         WHERE i.scheme = 'isin' AND i.value = s.isin AND i.instrument_id = p_instrument
        UNION SELECT resolution_id FROM ref.listing WHERE listing_id = p_listing
        UNION SELECT resolution_id FROM ref.listing_period WHERE listing_id = p_listing
        UNION SELECT c.resolution_id FROM ref.feed_convention c JOIN ref.series s ON s.series_id = p_series
               WHERE c.feed = s.feed) t(x)
$$;

-- A series link insert, as text for fails_with, naming what it relies on as its decision's basis
-- in the same statement.
CREATE FUNCTION pg_temp.link(p_series bigint, p_instrument bigint, p_listing bigint, p_valid text, p_decision bigint)
RETURNS text LANGUAGE sql AS $$
    SELECT format('WITH b AS (INSERT INTO ref.resolution_basis (resolution_id, basis_id)
                              SELECT %5$s, x FROM unnest(pg_temp.relied(%1$s, %2$s, %3$s)) x WHERE x <> %5$s
                              ON CONFLICT DO NOTHING)
                   INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                   VALUES (%1$s, %2$s, %3$s, %4$L, %5$s)',
                  p_series, p_instrument, coalesce(p_listing::text, 'NULL'), p_valid, p_decision)
$$;

-- No backdating: a decision is dated when it is recorded, and its facts are written with it ------
-- (before this transaction declares its backfill, below)

DO $$
DECLARE yesterday timestamptz := now() - interval '1 day';
BEGIN
    INSERT INTO ref.legal_entity (entity_id) VALUES (9500);
    -- A decision dated yesterday, with a fact known from then: an as-of query for this morning
    -- would change its answer after the fact. Refused, written in either order.
    ASSERT pg_temp.fails_with(ARRAY[
        format($q$WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                              VALUES (9501, 'entity', '{}', 'rule', 'r', '1', 'linked', %L) RETURNING resolution_id)
                  INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r$q$, yesterday),
        $q$INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9500, 'x', 9501)$q$], 'RD011');
    -- A new fact citing a decision made long ago (28, in 2024) is a belief backdated too.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9500, 'x', 28)$q$, 'RD011');
    -- Closing a fact at a moment before this transaction, by a decision dated then.
    ASSERT pg_temp.fails_with(ARRAY[
        format($q$WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, decided_by, outcome, supersedes, decided_at)
                              VALUES (9502, 'identifier', '{}', 'manual', 'tester@example.org', 'linked', 28, %L) RETURNING resolution_id)
                  INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1034 FROM r$q$, yesterday),
        format($q$UPDATE ref.entity_detail SET known = tstzrange(lower(known), %L) WHERE entity_id = 112 AND upper_inf(known)$q$, yesterday)],
        'RD011');
END $$;

DO $$
BEGIN
    -- Dated when its transaction began, recorded later (the writer waited in between): an as-of
    -- query for a moment in between would change its answer once this commits. Refused.
    INSERT INTO ref.legal_entity (entity_id) VALUES (9505);
    PERFORM pg_sleep(0.05);
    ASSERT pg_temp.fails_with(ARRAY[
        $q$WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                      VALUES (9503, 'entity', '{}', 'rule', 'r', '1', 'linked', now()) RETURNING resolution_id)
           INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r$q$,
        $q$INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9505, 'x', 9503)$q$], 'RD011');
END $$;

DO $$
DECLARE yesterday timestamptz := now() - interval '1 day';
BEGIN
    INSERT INTO ref.legal_entity (entity_id) VALUES (9506);
    -- A backfill restored from another server, whose transaction id this server allocates again
    -- (written here with its stamp as restored), covers nothing of this transaction.
    ASSERT pg_temp.fails_with(ARRAY[
        'SET session_replication_role = replica',
        $q$INSERT INTO ref.backfill (reason, declared_by, recorded_at, recorded_xact, xact_started_at)
           VALUES ('restored', 'another server', '2020-01-01 00:00Z', pg_current_xact_id(), '2020-01-01 00:00Z')$q$,
        'SET session_replication_role = origin',
        format($q$WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                              VALUES (9504, 'entity', '{}', 'rule', 'r', '1', 'linked', %L) RETURNING resolution_id)
                  INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r$q$, yesterday),
        $q$INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9506, 'x', 9504)$q$], 'RD011');
END $$;

DO $$
DECLARE d bigint;
BEGIN
    -- Left to the database, decided_at is the moment the decision is recorded: accepted.
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome)
               VALUES ('entity', '{}', 'rule', 'r', '1', 'linked') RETURNING resolution_id),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r)
    SELECT resolution_id INTO d FROM r;
    ASSERT (SELECT decided_at = recorded_at AND decided_at > now() FROM ref.resolution WHERE resolution_id = d);
    INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9500, 'x', d);
END $$;

-- A declared backfill: this transaction may date its own decisions in the past from here on,
-- which the tests below do. It is recorded, and ref.why names it for every decision it covers.
-- Declared after the backdated rows it covers: the check runs at commit.
DO $$
DECLARE w jsonb;
BEGIN
    SET CONSTRAINTS ALL DEFERRED;
    INSERT INTO ref.legal_entity (entity_id) VALUES (9510);
    WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
               VALUES (9511, 'entity', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z') RETURNING resolution_id)
    INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r;
    INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9510, 'x', 9511);
    INSERT INTO ref.backfill (backfill_id, reason, declared_by) VALUES (9001, 'the tests: decisions dated in the past', 'sql/tests');
    SET CONSTRAINTS ALL IMMEDIATE;
    ASSERT (SELECT known FROM ref.entity_detail WHERE entity_id = 9510) = tstzrange('2025-07-01 00:00Z', NULL);
    w := ref.why(9511);
    ASSERT (w->'backfill'->>'backfill_id')::bigint = 9001, format('why names the backfill: %s', w);
    ASSERT ref.why(28)->'backfill'->>'declared_by' = 'sql/reference_data_examples.sql',
        'a decision of another transaction is part of that transaction''s backfill, not this one''s';
    -- A backfill covers only the decisions its own transaction records: a new fact citing an
    -- older decision is still refused, and so is a second backfill in one transaction.
    ASSERT pg_temp.fails_with(ARRAY[$q$INSERT INTO ref.legal_entity (entity_id) VALUES (9512)$q$,
                                     $q$INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9512, 'y', 28)$q$], 'RD011');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.backfill (reason, declared_by) VALUES ('again', 'sql/tests')$q$, '23505');
    -- A backfill is history: never changed or removed.
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.backfill WHERE backfill_id = 9001$q$, 'RD001');
END $$;

-- 1. One share class on two venues: one instrument, two listings -----------------------------

DO $$
DECLARE n_instruments int; n_listings int; mics text[]; operating text[];
BEGIN
    SELECT count(DISTINCT instrument_id), count(*), array_agg(mic ORDER BY mic),
           array_agg(operating_mic ORDER BY mic)
      INTO n_instruments, n_listings, mics, operating
      FROM ref.listings_as_of('2025-07-01', now())
     WHERE isin = 'QZ4417020139';
    ASSERT n_instruments = 1, format('cross-listing: %s instruments, want 1', n_instruments);
    ASSERT n_listings = 2, format('cross-listing: %s listings, want 2', n_listings);
    ASSERT mics = ARRAY['ZXAB', 'ZXBB'], format('cross-listing venues %s', mics);
    -- Each listing is on a segment; the segment names its operating MIC.
    ASSERT operating = ARRAY['ZXAA', 'ZXBA'], format('operating MICs %s', operating);
    -- Found by ISIN, the instrument is 201, issued by 101 and only 101.
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ4417020139', '2025-07-01', now())) = 201;
    ASSERT (SELECT array_agg(entity_id) FROM ref.instrument_party
             WHERE instrument_id = 201 AND role = 'issuer' AND known @> now()) = ARRAY[101]::bigint[];
END $$;

-- 2. An unlisted bond: an instrument with two issuers and no listing -------------------------

DO $$
DECLARE issuers bigint[];
BEGIN
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ27K0319550', '2025-01-01', now())) = 205;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.listing WHERE instrument_id = 205), 'the bond has no listing';
    SELECT array_agg(entity_id ORDER BY entity_id) INTO issuers
      FROM ref.instrument_party
     WHERE instrument_id = 205 AND role = 'issuer'
       AND valid @> date '2025-01-01' AND known @> now();
    ASSERT issuers = ARRAY[107, 108]::bigint[], format('co-issuers %s', issuers);
    -- Before its issue date, no issuer; before the database learned of it, no ISIN.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.instrument_party WHERE instrument_id = 205
                        AND valid @> date '2024-09-15' AND known @> now());
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('isin', 'QZ27K0319550', '2025-01-01', '2024-09-01'));
END $$;

-- 3. A reused ticker: ZZCV on venue B names different listings on different days --------------

DO $$
BEGIN
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'ZZCV', '2024-03-28', now(), 'ZXBA')) = 403,
        'ZZCV on its last day is Corvid Mining''s line';
    ASSERT (SELECT instrument_id FROM ref.listing WHERE listing_id = 403) = 202;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('ticker', 'ZZCV', '2024-03-29', now(), 'ZXBA')),
        'ZZCV is free the day after';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('ticker', 'ZZCV', '2025-06-01', now(), 'ZXBA')),
        'and the day before Carver Digital takes it';
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'ZZCV', '2025-06-02', now(), 'ZXBA')) = 405,
        'ZZCV from 2025-06-02 is Carver Digital''s GBX line';
    ASSERT (SELECT instrument_id FROM ref.listing WHERE listing_id = 405) = 204;
    -- The same ticker under another operating MIC is another identifier.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('ticker', 'ZZCV', '2025-07-01', now(), 'ZXAA'));
END $$;

-- 4. Delisting and successor ------------------------------------------------------------------

DO $$
DECLARE p record;
BEGIN
    SELECT valid, end_reason INTO p FROM ref.listing_period WHERE listing_id = 403 AND known @> now();
    ASSERT p.valid = daterange('2015-03-02', '2024-03-29'), format('403 listed %s', p.valid);
    ASSERT p.end_reason = 'merged';
    ASSERT (SELECT array_agg(successor_id) FROM ref.instrument_succession
             WHERE predecessor_id = 202 AND known @> now()) = ARRAY[203]::bigint[];
    -- The successor's line exists on the day after; the predecessor's does not.
    ASSERT EXISTS (SELECT 1 FROM ref.listings_as_of('2024-04-02', now()) WHERE listing_id = 404);
    ASSERT NOT EXISTS (SELECT 1 FROM ref.listings_as_of('2024-04-02', now()) WHERE listing_id = 403);
END $$;

-- 5. A name change, valid from its effective date, known from when it was learned --------------

DO $$
DECLARE name_then text;
BEGIN
    SELECT legal_name INTO name_then FROM ref.entity_detail
     WHERE entity_id = 101 AND valid @> date '2023-04-30' AND known @> now();
    ASSERT name_then = 'Aldermoor Industries N.V.', name_then;
    SELECT legal_name INTO name_then FROM ref.entity_detail
     WHERE entity_id = 101 AND valid @> date '2023-05-01' AND known @> now();
    ASSERT name_then = 'Aldermoor Holdings N.V.', name_then;
    -- What was believed on 2023-03-01 about 2024: the old name, not yet changed.
    SELECT legal_name INTO name_then FROM ref.entity_detail
     WHERE entity_id = 101 AND valid @> date '2024-01-01' AND known @> timestamptz '2023-03-01';
    ASSERT name_then = 'Aldermoor Industries N.V.', name_then;
    -- The LEI did not change with the name.
    ASSERT (SELECT object_id FROM ref.identifier_holder('lei', 'ZZZZ00ALDRMR4H7Q2K28', '2024-01-01', now())) = 101;
    -- The share class's name, by its ISIN, from when OpenFIGI's answer was recorded.
    SELECT name INTO name_then FROM ref.isin_names_as_of('2024-01-01', now()) WHERE isin = 'QZ4417020139';
    ASSERT name_then = 'ALDERMOOR HOLDINGS NV', name_then;
    ASSERT NOT EXISTS (SELECT FROM ref.isin_names_as_of('2024-01-01', timestamptz '2023-06-01 09:00Z')
                        WHERE isin = 'QZ4417020139'), 'a name before it was learned';
    -- Corvid Mining's shares were named up to the day before their successor's.
    ASSERT (SELECT name FROM ref.isin_names_as_of('2024-04-01', now()) WHERE isin = 'QZ6629051745')
           = 'Corvid Mining plc ordinary shares';
    ASSERT NOT EXISTS (SELECT FROM ref.isin_names_as_of('2024-04-02', now()) WHERE isin = 'QZ6629051745');
END $$;

-- 6. An as-of query shows what was believed at a past time, and why ---------------------------

DO $$
DECLARE s record; w jsonb;
BEGIN
    -- Series 504 on 2025-07-05: held by the rule, then by the model: linked to nothing.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-07-02', '2025-07-05') WHERE series_id = 504),
        'series 504 was unresolved on 2025-07-05';
    ASSERT (SELECT (method, outcome, held_because) FROM ref.resolution WHERE resolution_id = 74)
           = ('rule'::text, 'held'::text, 'contradiction'::text);
    ASSERT (SELECT (method, outcome, held_because, supersedes) FROM ref.resolution WHERE resolution_id = 75)
           = ('model'::text, 'held'::text, 'contradiction'::text, 74::bigint);
    -- The model's proposal is kept, as it said it.
    ASSERT (SELECT raw_output FROM ref.resolution WHERE resolution_id = 75)
           = '{"listing_id":406,"confidence":0.62,"why":"prices near 1.42 are in major units, so not the pence (GBX) line"}';

    -- Now: a rule settled it, on the GBX line, from the day the line was admitted.
    SELECT * INTO s FROM ref.series_as_of('2025-07-02', now()) WHERE series_id = 504;
    ASSERT s.listing_id = 405 AND s.method = 'rule' AND s.resolution_id = 76, format('belief now: %s', to_jsonb(s));
    w := ref.why(76);
    ASSERT w->>'rule_name' = 'feed-currency-convention' AND (w->>'supersedes')::bigint = 75;
    ASSERT jsonb_path_exists(w, '$.evidence[*] ? (@.source == "venue-b" && @.record == "notice:2025-06-02/currency-reporting" && @.role == "support")'),
        'the rule cites the venue''s published convention';
    ASSERT jsonb_path_exists(w, '$.alternatives[*] ? (@.kind == "listing" && @.id == 406)'), 'the USD line was considered';
    -- The convention the rule relied on is a fact of its own, decided from the same notice.
    ASSERT (SELECT array_agg((feed, field, reported, means, resolution_id)::text) FROM ref.feed_convention
             WHERE known @> now()) = ARRAY['(venue-b-trades,currency,GBP,GBX,79)'];
    ASSERT jsonb_path_exists(ref.why(79), '$.evidence[*] ? (@.record == "notice:2025-06-02/currency-reporting")');

    -- CIK 0099990004: the model's belief on 2024-01-12, the person's now.
    ASSERT (SELECT object_id FROM ref.identifier_holder('cik', '0099990004', '2024-01-12', '2024-01-12')) = 111;
    ASSERT (SELECT object_id FROM ref.identifier_holder('cik', '0099990004', '2024-01-12', now())) = 112;
    ASSERT (SELECT (method, decided_by, supersedes) FROM ref.resolution WHERE resolution_id = 28)
           = ('manual'::text, 'reviewer@example.org'::text, 27::bigint);
    ASSERT (SELECT (method, outcome) FROM ref.resolution WHERE resolution_id = 27) = ('model'::text, 'linked'::text);

    -- Before the delisting was learned (2024-01-01), June 2024 was believed to still have 403.
    ASSERT EXISTS (SELECT 1 FROM ref.listings_as_of('2024-06-01', '2024-01-01') WHERE listing_id = 403);
    ASSERT NOT EXISTS (SELECT 1 FROM ref.listings_as_of('2024-06-01', now()) WHERE listing_id = 403);
END $$;

-- 7. An off-venue series is an instrument with no listing -------------------------------------

DO $$
DECLARE s record;
BEGIN
    SELECT * INTO s FROM ref.series_as_of('2025-06-30', now()) WHERE series_id = 503;
    ASSERT s.mic = 'XOFF' AND s.instrument_id = 201 AND s.listing_id IS NULL, to_jsonb(s)::text;
END $$;

-- 8. A missing LEI, CIK or ISIN never merges records ------------------------------------------

DO $$
BEGIN
    -- Two entities with the same name and no LEI stay two entities.
    ASSERT (SELECT array_agg(DISTINCT entity_id ORDER BY entity_id) FROM ref.entity_detail
             WHERE legal_name = 'Harbour Lane Trading Ltd' AND known @> now()) = ARRAY[109, 110]::bigint[];
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier WHERE scheme = 'lei' AND entity_id IN (109, 110));
    -- Two instruments with the same name and no ISIN stay two, each with its own issuer.
    ASSERT (SELECT array_agg(DISTINCT instrument_id ORDER BY instrument_id) FROM ref.instrument_detail
             WHERE name = 'Harbour Lane Trading Ltd 6% loan notes 2027') = ARRAY[206, 207]::bigint[];
    ASSERT (SELECT array_agg((instrument_id, entity_id)::text ORDER BY instrument_id)
              FROM ref.instrument_party WHERE instrument_id IN (206, 207) AND role = 'issuer' AND known @> now())
           = ARRAY['(206,109)', '(207,110)'], 'each loan note has its own issuer';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier WHERE instrument_id IN (206, 207));
    -- Entities without a CIK (107, 108) share nothing by it either.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier WHERE scheme = 'cik' AND entity_id IN (107, 108));

    -- The general invariant: no identifier value names two objects at any overlapping moment.
    ASSERT NOT EXISTS (
        SELECT 1 FROM ref.identifier a JOIN ref.identifier b
          ON a.scheme = b.scheme AND a.scope = b.scope AND a.value = b.value
         AND a.identifier_id < b.identifier_id
         AND a.valid && b.valid AND a.known && b.known
         AND (a.object_kind, coalesce(a.entity_id, a.instrument_id, a.listing_id))
             IS DISTINCT FROM (b.object_kind, coalesce(b.entity_id, b.instrument_id, b.listing_id)));

    -- A missing identifier cannot be written as a shared placeholder: no empty or padded value.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id)
                                VALUES ('lei', '', 109, 23)$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id)
                                VALUES ('isin', ' QZ4417020139', 206, 38)$q$, '23514');
    -- Nor a mistyped one: a wrong check digit is refused, as is a CIK without its leading zeros.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id)
                                VALUES ('isin', 'QZ4417020138', 206, 38)$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id)
                                VALUES ('cik', '99990002', 110, 24)$q$, '23514');

    -- Joining records through a shared identifier is refused while the other holds it: the CIK
    -- of 109 cannot also name 110, and 201's ISIN cannot also name 207.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id)
                                VALUES ('cik', '0099990002', 110, 24)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id)
                                VALUES ('isin', 'QZ4417020139', 207, 39)$q$, '23P01');
    -- An object holds one LEI, one CIK and one ISIN at a time: two would merge two records.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id)
                                VALUES ('cik', '0099990009', 109, 23)$q$, '23P01');

    -- A feed row without an ISIN gets no series, so it cannot join another such row.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series (feed, isin, mic) VALUES ('venue-b-trades', NULL, 'ZXBB')$q$, '23502');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series (feed, isin, mic) VALUES ('venue-b-trades', '', 'ZXBB')$q$, '23514');

    -- The model's held proposal to merge 109 and 110 (25), and the person's rejection (26).
    ASSERT (SELECT (method, outcome, held_because) FROM ref.resolution WHERE resolution_id = 25)
           = ('model'::text, 'held'::text, 'contradiction'::text);
    ASSERT (SELECT (method, outcome, supersedes) FROM ref.resolution WHERE resolution_id = 26)
           = ('manual'::text, 'rejected'::text, 25::bigint);
    ASSERT jsonb_path_exists(ref.why(25), '$.evidence[*] ? (@.record == "CIK0099990003" && @.role == "conflict")');
    -- Neither wrote a link, and no link can cite them.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.entity_relationship WHERE resolution_id IN (25, 26));
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_relationship (entity_id, kind, related_entity_id, resolution_id)
                                VALUES (110, 'directly_consolidated_by', 109, 26)$q$, '23503');
END $$;

-- 9. Identifiers attach at their own level ----------------------------------------------------

DO $$
BEGIN
    -- An ISIN on an entity, an LEI on a listing: refused.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id)
                                VALUES ('isin', 'QZ9990001117', 106, 20)$q$, '23503');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, listing_id, resolution_id)
                                VALUES ('lei', 'ZZZZ00UNUSED0LEI0173', 405, 56)$q$, '23503');
    -- A ticker needs the operating MIC that scopes it.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, listing_id, resolution_id)
                                VALUES ('ticker', 'ZZCX', 405, 56)$q$, '23514');
    -- Identifiers keep their leading zeros as text.
    ASSERT (SELECT value FROM ref.identifier WHERE scheme = 'cik' AND entity_id = 101) = '0099990001';
END $$;

-- 10. Every link in the worked rows carries a resolution record with evidence ------------------

DO $$
DECLARE missing bigint[];
BEGIN
    SELECT array_agg(DISTINCT resolution_id) INTO missing FROM ref.resolution r
    WHERE NOT EXISTS (SELECT 1 FROM ref.resolution_evidence e WHERE e.resolution_id = r.resolution_id);
    ASSERT missing IS NULL, format('decisions that cite no evidence: %s', missing);
    -- Each row was recorded when its decision was made; an unbounded start never passes.
    SELECT array_agg(DISTINCT f.resolution_id) INTO missing FROM (
        SELECT resolution_id, known FROM ref.entity_detail       UNION ALL
        SELECT resolution_id, known FROM ref.entity_relationship UNION ALL
        SELECT resolution_id, known FROM ref.instrument_detail   UNION ALL
        SELECT resolution_id, known FROM ref.instrument_party    UNION ALL
        SELECT resolution_id, known FROM ref.instrument_succession UNION ALL
        SELECT resolution_id, known FROM ref.instrument_relationship UNION ALL
        SELECT resolution_id, known FROM ref.debt_terms          UNION ALL
        SELECT resolution_id, known FROM ref.option_terms        UNION ALL
        SELECT resolution_id, known FROM ref.futures_product_terms UNION ALL
        SELECT resolution_id, known FROM ref.futures_contract_terms UNION ALL
        SELECT resolution_id, known FROM ref.venue_detail        UNION ALL
        SELECT resolution_id, known FROM ref.listing_period      UNION ALL
        SELECT resolution_id, known FROM ref.identifier          UNION ALL
        SELECT resolution_id, known FROM ref.series_link         UNION ALL
        SELECT resolution_id, known FROM ref.feed_convention
    ) f JOIN ref.resolution r USING (resolution_id)
    WHERE lower(f.known) IS DISTINCT FROM r.decided_at;
    ASSERT missing IS NULL, format('rows recorded at another time than their decision: %s', missing);
    -- Decisions of each method, and a manual override of a model's link.
    ASSERT (SELECT array_agg(DISTINCT method ORDER BY method) FROM ref.resolution) = ARRAY['manual', 'model', 'rule'];
    ASSERT EXISTS (SELECT 1 FROM ref.resolution m JOIN ref.resolution o ON o.supersedes = m.resolution_id
                    WHERE m.method = 'model' AND m.outcome = 'linked' AND o.method = 'manual' AND o.outcome = 'linked');
END $$;

-- 11. The resolution record keeps methods apart ----------------------------------------------

DO $$
BEGIN
    -- A model decision without its raw output, a rule decision dressed as a model's, a manual
    -- decision without who, a held decision without why: refused.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, model_id, program_version,
                                    input_sha256, outcome, decided_at)
                                VALUES ('series', '{}', 'model', 'm', 'v1', repeat('0', 64), 'linked', now())$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version,
                                    model_id, outcome, decided_at)
                                VALUES ('series', '{}', 'rule', 'r', '1', 'm', 'linked', now())$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, outcome, decided_at)
                                VALUES ('series', '{}', 'manual', 'linked', now())$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                                VALUES ('series', '{}', 'rule', 'r', '1', 'held', now())$q$, '23514');
END $$;

-- 12. Operating and segment MICs --------------------------------------------------------------

DO $$
BEGIN
    -- An operating MIC names no operating MIC; a segment must name an operating one. (The rows
    -- are dated in 2000, outside the existing ones, so only the rule under test can refuse them.)
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id)
                                VALUES (301, 'OPRT', 303, 'x', '[2000-01-01,2000-01-02)', 1)$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id)
                                VALUES (302, 'SGMT', 304, 'x', '[2000-01-01,2000-01-02)', 2)$q$, '23503');
END $$;

-- 13. Every family in the same identity, venue and listing model -------------------------------

DO $$
DECLARE counts jsonb; l record;
BEGIN
    -- One listing query for every family: the share classes, the bond and the ETF on venue A;
    -- each option and futures contract on the derivatives exchange; and no line at all for the
    -- perpetual notes, the index, the futures product, nor the warrant before it was admitted.
    SELECT jsonb_object_agg(i.instrument_id, (SELECT count(*) FROM ref.listings_as_of('2026-01-15', now()) x
                                               WHERE x.instrument_id = i.instrument_id))
      INTO counts FROM ref.instrument i WHERE i.instrument_id BETWEEN 211 AND 231;
    ASSERT counts = '{"211":1,"212":1,"213":1,"214":0,"215":1,"216":1,"217":1,"218":0,"219":0,"220":1,"221":1,"231":0}'::jsonb,
        counts::text;
    -- The same columns mean the same thing for each: the option's line has its own ISIN and MIC.
    SELECT * INTO l FROM ref.listings_as_of('2026-01-15', now()) WHERE listing_id = 415;
    ASSERT (l.instrument_id, l.isin, l.mic, l.operating_mic, l.quote_currency) = (216::bigint, 'QZ61802204O1'::text, 'ZXFA'::text, 'ZXFA'::text, 'EUR'::text),
        to_jsonb(l)::text;
    SELECT * INTO l FROM ref.listings_as_of('2026-01-15', now()) WHERE listing_id = 414;
    ASSERT (l.instrument_id, l.isin, l.operating_mic, l.ticker) = (215::bigint, 'QZ90155070E9'::text, 'ZXAA'::text, 'ZZNEE'::text), to_jsonb(l)::text;
    -- Each economically distinct issue or contract is its own instrument with its own ISIN.
    ASSERT (SELECT count(DISTINCT instrument_id) = 10 AND count(DISTINCT value) = 10 FROM ref.identifier
             WHERE scheme = 'isin' AND instrument_id IN (211, 212, 213, 214, 215, 216, 217, 218, 220, 221) AND known @> now());
    -- The classes, as fixed when each instrument was created.
    ASSERT (SELECT jsonb_object_agg(instrument_id, class) FROM ref.instrument WHERE instrument_id BETWEEN 211 AND 221)
           = '{"211":"share_class","212":"share_class","213":"debt","214":"debt","215":"fund_unit","216":"option_series",
               "217":"option_series","218":"index","219":"futures_product","220":"futures_contract","221":"futures_contract"}'::jsonb;
    -- The ETF share class: issued by its sub-fund, which belongs to an umbrella and has a manager.
    ASSERT (SELECT array_agg(entity_id) FROM ref.instrument_party WHERE instrument_id = 215 AND role = 'issuer' AND known @> now()) = ARRAY[127]::bigint[];
    ASSERT (SELECT array_agg((kind, related_entity_id)::text ORDER BY kind) FROM ref.entity_relationship WHERE entity_id = 127 AND known @> now())
           = ARRAY['(fund_managed_by,128)', '(subfund_of,126)'];
END $$;

-- 14. Two equity classes and two bond issues of one issuer each ----------------------------------

DO $$
DECLARE g jsonb;
BEGIN
    -- Two share classes of Brightwater: two instruments, two ISINs, two lines, one issuer.
    ASSERT (SELECT array_agg(instrument_id ORDER BY instrument_id) FROM ref.instrument_party
             WHERE entity_id = 121 AND role = 'issuer' AND known @> now()) = ARRAY[211, 212]::bigint[];
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ51203312B5', '2026-01-15', now())) = 212;
    ASSERT (SELECT ticker FROM ref.listings_as_of('2026-01-15', now()) WHERE instrument_id = 212) = 'ZZBWB';

    -- Two bond issues of Halden Energy Finance: a fixed-rate note with a maturity, and a
    -- floating-rate perpetual with none. Terms sit on the issue.
    ASSERT (SELECT array_agg(instrument_id ORDER BY instrument_id) FROM ref.instrument_party
             WHERE entity_id = 123 AND role = 'issuer' AND known @> now()) = ARRAY[213, 214]::bigint[];
    ASSERT (SELECT (currency, denomination, coupon_type, coupon_rate, coupon_frequency, day_count, maturity)
              FROM ref.debt_terms WHERE instrument_id = 213 AND valid @> date '2026-01-15' AND known @> now())
           = ('EUR'::text, 100000::numeric, 'fixed'::text, 3.50::numeric, 1::smallint, 'ACT/ACT (ICMA)'::text, date '2030-06-10');
    ASSERT (SELECT (coupon_type, coupon_reference, coupon_spread, coupon_frequency, maturity IS NULL)
              FROM ref.debt_terms WHERE instrument_id = 214 AND valid @> date '2026-01-15' AND known @> now())
           = ('floating'::text, '3-month EURIBOR'::text, 2.75::numeric, 4::smallint, true);
    -- After its maturity the fixed-rate note has no terms and no life.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.debt_terms WHERE instrument_id = 213 AND valid @> date '2030-06-10' AND known @> now());

    -- The guarantor: only on the 2030 notes, from a decision of its own with the guarantee as
    -- evidence; the issue's own decision does not cite the guarantee.
    ASSERT (SELECT array_agg((instrument_id, entity_id)::text) FROM ref.instrument_party WHERE role = 'guarantor' AND known @> now())
           = ARRAY['(213,122)'];
    g := ref.why((SELECT resolution_id FROM ref.instrument_party WHERE role = 'guarantor' AND instrument_id = 213));
    ASSERT g->>'method' = 'manual' AND g->>'subject_kind' = 'party'
       AND jsonb_path_exists(g, '$.evidence[*] ? (@.record == "halden-energy-finance/guarantee-notes-2030.pdf" && @.role == "input")'), g::text;
    ASSERT NOT jsonb_path_exists(ref.why(133), '$.evidence[*] ? (@.source == "issuer-docs")');

    -- Coupon terms must be complete for their type; debt terms go only on debt.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.debt_terms (instrument_id, currency, denomination, coupon_type, coupon_frequency, valid, resolution_id)
                                VALUES (213, 'EUR', 1000, 'fixed', 1, '[2000-01-01,2000-01-02)', 133)$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.debt_terms (instrument_id, currency, denomination, coupon_type, coupon_rate, coupon_frequency, resolution_id)
                                VALUES (211, 'EUR', 1, 'fixed', 1, 1, 131)$q$, 'RD010');
END $$;

-- 15. Two option series that differ only by strike; an adjusted contract; the underlying -------

DO $$
DECLARE a jsonb; b jsonb; w jsonb;
BEGIN
    SELECT to_jsonb(t) - 'instrument_id' - 'strike' - 'known' - 'resolution_id' INTO a
      FROM ref.option_terms t WHERE instrument_id = 216 AND valid @> date '2026-01-15' AND known @> now();
    SELECT to_jsonb(t) - 'instrument_id' - 'strike' - 'known' - 'resolution_id' INTO b
      FROM ref.option_terms t WHERE instrument_id = 217 AND valid @> date '2026-01-15' AND known @> now();
    ASSERT a = b, format('%s <> %s', a, b);
    ASSERT (SELECT array_agg(strike ORDER BY instrument_id) FROM ref.option_terms
             WHERE instrument_id IN (216, 217) AND valid @> date '2026-01-15' AND known @> now()) = ARRAY[40, 45]::numeric[];
    ASSERT a->>'put_call' = 'call' AND a->>'exercise_style' = 'european' AND a->>'strike_currency' = 'EUR'
       AND a->>'expiry' = '2026-06-19' AND (a->>'multiplier')::numeric = 100 AND (a->>'deliverable_units')::numeric = 100
       AND a->>'settlement' = 'physical', a::text;
    -- Same underlying, different ISINs and lines: two instruments. Every relationship, exactly.
    ASSERT (SELECT jsonb_object_agg(instrument_id || ' ' || kind, related_id) FROM ref.instrument_relationship
             WHERE valid @> date '2026-06-01' AND known @> now())
           = '{"216 has_underlying":211,"217 has_underlying":211,"219 has_underlying":218,"221 contract_of":219,
               "231 has_underlying":211}'::jsonb;
    ASSERT (SELECT jsonb_object_agg(instrument_id || ' ' || kind, related_id) FROM ref.instrument_relationship
             WHERE valid @> date '2026-01-15' AND known @> now())
           = '{"216 has_underlying":211,"217 has_underlying":211,"219 has_underlying":218,"220 contract_of":219,
               "221 contract_of":219}'::jsonb;
    ASSERT (SELECT count(DISTINCT listing_id) FROM ref.listings_as_of('2026-01-15', now()) WHERE instrument_id IN (216, 217)) = 2;

    -- The underlying's issuer stays on the underlying; the option has an exchange and a clearing house.
    ASSERT (SELECT array_agg((role, entity_id)::text ORDER BY role) FROM ref.instrument_party
             WHERE instrument_id = 216 AND valid @> date '2026-01-15' AND known @> now())
           = ARRAY['(clearing_house,125)', '(exchange,124)'];
    ASSERT (SELECT array_agg(p.entity_id) FROM ref.instrument_relationship r
              JOIN ref.instrument_party p ON p.instrument_id = r.related_id AND p.role = 'issuer' AND p.known @> now()
             WHERE r.instrument_id = 216 AND r.kind = 'has_underlying' AND r.known @> now()) = ARRAY[121]::bigint[];
    ASSERT NOT EXISTS (SELECT 1 FROM ref.instrument_party WHERE instrument_id IN (216, 217) AND entity_id = 121);

    -- The adjusted contract: a dated specification. 100 shares before the split, 150 from it;
    -- before the notice was known, 150 was not.
    ASSERT (SELECT deliverable_units FROM ref.option_terms WHERE instrument_id = 216 AND valid @> date '2026-03-01' AND known @> now()) = 100;
    ASSERT (SELECT (deliverable_units, strike, multiplier) FROM ref.option_terms WHERE instrument_id = 216 AND valid @> date '2026-03-02' AND known @> now())
           = (150::numeric, 40::numeric, 100::numeric);
    ASSERT (SELECT deliverable_units FROM ref.option_terms WHERE instrument_id = 216 AND valid @> date '2026-03-02'
             AND known @> timestamptz '2026-02-19') = 100;
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ61802204O1', '2026-03-02', now())) = 216, 'same instrument after the adjustment';

    -- Two source records, one instrument: recorded as a resolution, with the series it was not.
    w := ref.why(169);
    ASSERT w->>'subject_kind' = 'same_instrument' AND w->>'method' = 'rule'
       AND jsonb_path_exists(w, '$.evidence[*] ? (@.record == "QZ61802204O1" && @.role == "input")')
       AND jsonb_path_exists(w, '$.evidence[*] ? (@.record == "series:BWA-202606-C40")')
       AND jsonb_path_exists(w, '$.alternatives[*] ? (@.id == 217 && @.rejected_because like_regex "strike")'), w::text;
    -- Which instrument the underlying names: a resolution too, by the ISIN, class B rejected.
    w := ref.why(167);
    ASSERT w->>'subject_kind' = 'underlying' AND w->>'method' = 'rule' AND w->'basis' = '[131, 165]'::jsonb
       AND jsonb_path_exists(w, '$.alternatives[*] ? (@.id == 212)'), w::text;

    -- One underlying at a time; never itself.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, valid, resolution_id)
                                VALUES (216, 'has_underlying', 212, '[2026-01-01,2026-02-01)', 167)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, resolution_id)
                                VALUES (216, 'has_underlying', 216, 167)$q$, '23514');
END $$;

-- 16. A futures product and two delivery months on the same index -------------------------------

DO $$
DECLARE c record; n int := 0;
BEGIN
    -- The product owns the shared terms, the underlying and the contract roles.
    ASSERT (SELECT (multiplier, unit, price_currency, settlement) FROM ref.futures_product_terms WHERE instrument_id = 219 AND known @> now())
           = (10::numeric, 'index_point'::text, 'EUR'::text, 'cash'::text);
    ASSERT (SELECT (r.related_id, i.class) FROM ref.instrument_relationship r JOIN ref.instrument i ON i.instrument_id = r.related_id
             WHERE r.instrument_id = 219 AND r.kind = 'has_underlying' AND r.known @> now()) = (218::bigint, 'index'::text);
    ASSERT (SELECT array_agg((role, entity_id)::text ORDER BY role) FROM ref.instrument_party WHERE instrument_id = 219 AND known @> now())
           = ARRAY['(clearing_house,125)', '(exchange,124)'];
    ASSERT (SELECT object_id FROM ref.identifier_holder('venue_product', 'XLC', '2026-01-15', now(), 'ZXFA')) = 219;
    -- Each contract owns its month and expiry, and belongs to the product.
    FOR c IN SELECT t.instrument_id, t.contract_month, t.expiry, p.multiplier, p.settlement, u.related_id AS underlying
               FROM ref.futures_contract_terms t
               JOIN ref.instrument_relationship k ON k.instrument_id = t.instrument_id AND k.kind = 'contract_of'
                                                 AND k.valid @> date '2026-01-15' AND k.known @> now()
               JOIN ref.futures_product_terms p ON p.instrument_id = k.related_id AND p.valid @> date '2026-01-15' AND p.known @> now()
               JOIN ref.instrument_relationship u ON u.instrument_id = k.related_id AND u.kind = 'has_underlying'
                                                 AND u.valid @> date '2026-01-15' AND u.known @> now()
              WHERE t.valid @> date '2026-01-15' AND t.known @> now() LOOP
        ASSERT c.multiplier = 10 AND c.settlement = 'cash' AND c.underlying = 218, to_jsonb(c)::text;
        ASSERT (c.instrument_id, c.contract_month, c.expiry) IN ((220::bigint, date '2026-03-01', date '2026-03-20'),
                                                                 (221::bigint, date '2026-06-01', date '2026-06-19')), to_jsonb(c)::text;
        n := n + 1;
    END LOOP;
    ASSERT n = 2, format('%s contracts with their product''s terms, want 2', n);
    -- After March's expiry only June trades.
    ASSERT (SELECT array_agg(instrument_id) FROM ref.listings_as_of('2026-03-23', now()) WHERE mic = 'ZXFA' AND instrument_id IN (220, 221))
           = ARRAY[221]::bigint[];
    -- A feed row for the March contract resolves like a share's.
    ASSERT (SELECT (instrument_id, listing_id, method) FROM ref.series_as_of('2026-01-15', now()) WHERE series_id = 511)
           = (220::bigint, 417::bigint, 'rule'::text);
    -- A contract month is the first of its month.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.futures_contract_terms (instrument_id, contract_month, expiry, valid, resolution_id)
                                VALUES (220, '2026-03-20', '2026-03-20', '[2000-01-01,2000-01-02)', 163)$q$, '23514');
    -- A product code is scoped by a MIC.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id)
                                VALUES ('venue_product', 'XLD', 219, 161)$q$, '23514');
END $$;

-- 17. The extension: a warrant, added without changing what was there -----------------------------

DO $$
DECLARE w jsonb;
BEGIN
    -- Reused: option terms, the issuer role, the listing, the ticker, the underlying relationship.
    ASSERT (SELECT (class) FROM ref.instrument WHERE instrument_id = 231) = 'warrant';
    ASSERT (SELECT (put_call, exercise_style, strike, multiplier, settlement) FROM ref.option_terms WHERE instrument_id = 231 AND known @> now())
           = ('call'::text, 'american'::text, 50::numeric, 0.1::numeric, 'cash'::text);
    ASSERT (SELECT (listing_id, isin, ticker) FROM ref.listings_as_of('2026-06-01', now()) WHERE instrument_id = 231)
           = (421::bigint, 'QZ61804001W2'::text, 'ZZBWW'::text);
    -- Its underlying was named only by text, so a rule held it as ambiguous and a model chose:
    -- the link is published as a model's, with the class it rejected.
    ASSERT (SELECT related_id FROM ref.instrument_relationship WHERE instrument_id = 231 AND known @> now()) = 211;
    ASSERT (SELECT (outcome, held_because) FROM ref.resolution WHERE resolution_id = 194) = ('held'::text, 'ambiguous'::text);
    w := ref.why(195);
    ASSERT w->>'method' = 'model' AND (w->>'supersedes')::bigint = 194 AND jsonb_path_exists(w, '$.alternatives[*] ? (@.id == 212)'), w::text;
    -- Terms apply only to the classes terms_class names.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.option_terms (instrument_id, put_call, exercise_style, strike, strike_currency, expiry,
                                                               multiplier, deliverable_units, settlement, resolution_id)
                                VALUES (220, 'call', 'european', 1, 'EUR', '2026-03-20', 1, 1, 'cash', 163)$q$, 'RD010');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.futures_contract_terms (instrument_id, contract_month, expiry, resolution_id)
                                VALUES (231, '2027-12-01', '2027-12-17', 193)$q$, 'RD010');
END $$;

-- Review of the families: what a second reading found -------------------------------------------

-- A model never replaces an instrument relationship that a rule or a person decided: option 216's
-- underlying, resolved by ISIN (167), cannot be moved to class B by a model's decision, though a
-- rule may correct it.
DO $$
DECLARE m bigint := pg_temp.decide('model', 'linked', 1165, 167); r bigint := pg_temp.decide('rule', 'linked', 1165, 167);
BEGIN
    ASSERT pg_temp.fails_with(ARRAY[
        format($q$UPDATE ref.instrument_relationship SET known = tstzrange(lower(known), %L)
                   WHERE instrument_id = 216 AND kind = 'has_underlying' AND upper_inf(known)$q$, now()),
        format($q$INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, valid, resolution_id)
                   VALUES (216, 'has_underlying', 212, '[2025-09-15,2026-06-20)', %s)$q$, m)], 'RD005');
    -- Nor through a rule fed by a model's decision.
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (r, m);
    ASSERT pg_temp.fails_with(ARRAY[
        format($q$UPDATE ref.instrument_relationship SET known = tstzrange(lower(known), %L)
                   WHERE instrument_id = 216 AND kind = 'has_underlying' AND upper_inf(known)$q$, now()),
        format($q$INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, valid, resolution_id)
                   VALUES (216, 'has_underlying', 212, '[2025-09-15,2026-06-20)', %s)$q$, r)], 'RD005');
END $$;

DO $$
DECLARE r bigint := pg_temp.decide('rule', 'linked', 1165, 167);
BEGIN
    UPDATE ref.instrument_relationship SET known = tstzrange(lower(known), now())
     WHERE instrument_id = 216 AND kind = 'has_underlying' AND upper_inf(known);
    INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, valid, resolution_id)
    VALUES (216, 'has_underlying', 212, '[2025-09-15,2026-06-20)', r);
    ASSERT (SELECT related_id FROM ref.instrument_relationship WHERE instrument_id = 216 AND known @> now()) = 212;
END $$;

-- Two option series are the same only if every term agrees, the deliverable included: after the
-- split, a standard contract delivering 100 shares is not series 216, which delivers 150.
DO $$
DECLARE std jsonb := '{"put_call":"call","exercise_style":"european","strike":40,"strike_currency":"EUR","expiry":"2026-06-19",
                       "multiplier":100,"deliverable_units":100,"settlement":"physical"}';
BEGIN
    ASSERT (SELECT array_agg(instrument_id) FROM ref.option_series_with_terms('ZXFA', 211, std, '2026-01-15', '2026-02-01'))
           = ARRAY[216]::bigint[], 'before the split, the standard terms are 216''s';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.option_series_with_terms('ZXFA', 211, std, '2026-03-02', '2026-03-01')),
        'after the split, a 100-share contract is another series';
    ASSERT (SELECT array_agg(instrument_id) FROM ref.option_series_with_terms('ZXFA', 211,
                std || '{"deliverable_units":150}', '2026-03-02', '2026-03-01')) = ARRAY[216]::bigint[];
    ASSERT (SELECT array_agg(instrument_id) FROM ref.option_series_with_terms('ZXFA', 211,
                std || '{"strike":45.00}', '2026-01-15', '2026-02-01')) = ARRAY[217]::bigint[];
    -- A term the record lacks matches nothing; nor does another market or underlying.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.option_series_with_terms('ZXFA', 211, std - 'multiplier', '2026-01-15', '2026-02-01'));
    ASSERT NOT EXISTS (SELECT 1 FROM ref.option_series_with_terms('ZXAA', 211, std, '2026-01-15', '2026-02-01'));
    ASSERT NOT EXISTS (SELECT 1 FROM ref.option_series_with_terms('ZXFA', 212, std, '2026-01-15', '2026-02-01'));
END $$;

-- A line ends no later than its instrument's life: the 2030 notes are not listed after maturity.
DO $$
DECLARE bad bigint[];
BEGIN
    ASSERT NOT EXISTS (SELECT 1 FROM ref.listings_as_of('2030-06-11', now()) WHERE listing_id = 413);
    ASSERT (SELECT (valid, end_reason) FROM ref.listing_period WHERE listing_id = 413 AND known @> now())
           = (daterange('2025-06-12', '2030-06-10'), 'matured'::text);
    SELECT array_agg(p.listing_id) INTO bad FROM ref.listing_period p JOIN ref.listing l USING (listing_id)
     WHERE p.known @> now()
       AND NOT coalesce((SELECT range_agg(d.valid) @> p.valid FROM ref.instrument_detail d
                          WHERE d.instrument_id = l.instrument_id AND d.known @> now()), false);
    ASSERT bad IS NULL, format('listed outside their instrument''s life: %s', bad);
END $$;

-- A warrant is the same as another only if its issuer, its underlying and every option term
-- agree: a European-style warrant otherwise like 231 is another warrant, and so is one settled
-- otherwise or struck in another currency.
DO $$
DECLARE w jsonb := '{"put_call":"call","exercise_style":"american","strike":50,"strike_currency":"EUR","expiry":"2027-12-17",
                     "multiplier":0.1,"deliverable_units":0.1,"settlement":"cash"}';
BEGIN
    ASSERT (SELECT array_agg(instrument_id) FROM ref.warrants_with_terms(129, 211, w, '2026-06-01', now())) = ARRAY[231]::bigint[];
    ASSERT NOT EXISTS (SELECT 1 FROM ref.warrants_with_terms(129, 211, w || '{"exercise_style":"european"}', '2026-06-01', now()));
    ASSERT NOT EXISTS (SELECT 1 FROM ref.warrants_with_terms(129, 211, w || '{"settlement":"physical"}', '2026-06-01', now()));
    ASSERT NOT EXISTS (SELECT 1 FROM ref.warrants_with_terms(129, 211, w || '{"strike_currency":"USD"}', '2026-06-01', now()));
    ASSERT NOT EXISTS (SELECT 1 FROM ref.warrants_with_terms(124, 211, w, '2026-06-01', now())), 'another issuer';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.warrants_with_terms(129, 212, w, '2026-06-01', now())), 'another underlying';
END $$;

-- The class-to-terms mapping the terms check reads cannot be withdrawn under it.
DO $$
BEGIN
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.terms_class WHERE terms = 'debt_terms'$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.terms_class SET class = 'share_class' WHERE terms = 'debt_terms'$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$TRUNCATE ref.terms_class$q$, 'RD001');
END $$;

-- The model's choice of the warrant's underlying cites the prices it reasoned from.
DO $$
BEGIN
    ASSERT jsonb_path_exists(ref.why(195), '$.evidence[*] ? (@.source == "venue-a" && @.record == "closing-prices:2026-03-09" && @.role == "support")'),
        ref.why(195)::text;
    ASSERT (SELECT content ?& ARRAY['QZ51203311A9', 'QZ51203312B5'] FROM ref.source_record
             WHERE source = 'venue-a' AND record_key = 'closing-prices:2026-03-09');
END $$;

-- Final review: what derives from a model is published as a model's ------------------------------

DO $$
DECLARE m bigint := pg_temp.decide('model'); fed bigint := pg_temp.decide('rule'); clean bigint := pg_temp.decide('rule');
        tainted bigint := pg_temp.decide('rule', 'linked', 1068); partial bigint := pg_temp.decide('rule');
        s bigint; gbp bigint; w jsonb;
BEGIN
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (fed, m), (tainted, m);
    -- The examples' series decisions derive from rules only, and publish as rules.
    ASSERT (SELECT array_agg(DISTINCT method) FROM ref.series_as_of('2025-07-02', now())) = ARRAY['rule'];
    ASSERT ref.why(76)->>'method' = 'rule' AND ref.why(76)->'basis' = '[35, 56, 79]'::jsonb;

    -- A feed convention never comes from a model, nor from a rule fed by one, nor from a feed
    -- row alone: it needs a venue's or a specification's record.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
                                       VALUES ('test-feed-3', 'currency', 'GBP', 'USD', '[2025-06-02,)', %s)$q$,
                                     pg_temp.decide('model', 'linked', 1068)), 'RD005');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
                                       VALUES ('test-feed-3', 'currency', 'GBP', 'USD', '[2025-06-02,)', %s)$q$, tainted), 'RD005');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
                                       VALUES ('test-feed-3', 'currency', 'GBP', 'USD', '[2025-06-02,)', %s)$q$,
                                     pg_temp.decide('rule', 'linked', 1084)), 'RD005');

    -- A link a rule derives from a model's decision is published as a model's, wherever it shows.
    s := pg_temp.series('QZ4417020139', 'ZXAB', 'EUR', 'MONE', 'test-feed-3');
    EXECUTE pg_temp.link(s, 201, 401, '[2012-06-18,)', fed);
    ASSERT (SELECT method FROM ref.series_as_of('2025-07-01', now()) WHERE series_id = s) = 'model';
    w := ref.why(fed);
    ASSERT w->>'method' = 'model' AND w->>'recorded_method' = 'rule' AND w->'derived_from_models' = to_jsonb(ARRAY[m]),
        w::text;
    ASSERT ref.published_method(m) = 'model' AND ref.published_method(clean) = 'rule';

    -- A currency mismatch under venue B's convention: refused for a rule fed by a model ...
    gbp := pg_temp.series('QZ8301145068', 'ZXBA', 'GBP', 'MONE', 'venue-b-trades');
    ASSERT pg_temp.fails_with(pg_temp.link(gbp, 204, 405, '[2025-06-02,)', fed), 'RD005');
    -- ... and for a decision that does not name the convention it applies as its basis ...
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (partial, 35), (partial, 56);
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (%s, 204, 405, '[2025-06-02,)', %s)$q$, gbp, partial), 'RD008');
    -- ... accepted for a rule that does, and published as a rule.
    EXECUTE pg_temp.link(gbp, 204, 405, '[2025-06-02,)', clean);
    ASSERT (SELECT method FROM ref.series_as_of('2025-07-01', now()) WHERE series_id = gbp) = 'rule';

    -- A basis decided after its decision.
    ASSERT pg_temp.fails_with(format($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                   VALUES (9601, 'series', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z') RETURNING resolution_id),
             e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r)
        INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (9601, %s)$q$, m), 'RD002');
    -- A recorded decision gets no new basis.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (76, 22)$q$, 'RD004');
END $$;

-- Final review: correcting an ISIN's assignment revalidates the links over it -------------------

DO $$
DECLARE now_fix bigint := pg_temp.decide('rule', 'linked', 1041, 31); bond_fix bigint := pg_temp.decide('rule', 'linked', 1045, 34);
BEGIN
    -- Moving 201's ISIN to 206 now, without re-deciding series 501-503: refused.
    ASSERT pg_temp.fails_with(ARRAY[
        format($q$UPDATE ref.identifier SET known = tstzrange(lower(known), %L)
                   WHERE scheme = 'isin' AND value = 'QZ4417020139' AND upper_inf(known)$q$, now()),
        format($q$INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id) VALUES ('isin', 'QZ4417020139', 206, %s)$q$, now_fix)],
        'RD006');
    -- The same as a correction dated before the links were decided (2025-06-30 08:00).
    ASSERT pg_temp.fails_with(ARRAY[
        $q$WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
                      VALUES (9602, 'identifier', '{}', 'rule', 'r', '1', 'linked', 31, '2025-06-30 08:00Z') RETURNING resolution_id)
           INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1041 FROM r$q$,
        $q$UPDATE ref.identifier SET known = tstzrange(lower(known), '2025-06-30 08:00Z')
            WHERE scheme = 'isin' AND value = 'QZ4417020139' AND upper_inf(known)$q$,
        $q$INSERT INTO ref.identifier (scheme, value, instrument_id, resolution_id) VALUES ('isin', 'QZ4417020139', 206, 9602)$q$],
        'RD006');
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ4417020139', '2025-07-01', '2025-06-30 09:48Z')) = 201;
    -- An ISIN no series uses is corrected freely: the bond's, narrowed to its life.
    UPDATE ref.identifier SET known = tstzrange(lower(known), now())
     WHERE scheme = 'isin' AND value = 'QZ27K0319550' AND upper_inf(known);
    INSERT INTO ref.identifier (scheme, value, instrument_id, valid, resolution_id)
    VALUES ('isin', 'QZ27K0319550', 205, '[2024-09-16,)', bond_fix);
END $$;

-- Final review: only an operating venue is its own operating MIC; known never includes its end -------

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule');
BEGIN
    INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (399, 'ZXZZ', 'SGMT');   -- no details known
    INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id) VALUES
        (4991, 204, 399, 'GBX', rule_id), (4992, 204, 301, 'GBX', rule_id);
    INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES
        (4991, '[2025-01-01,)', rule_id), (4992, '[2025-01-01,)', rule_id);
    ASSERT (SELECT operating_mic FROM ref.listings_as_of('2025-07-01', now()) WHERE listing_id = 4991) IS NULL,
        'a segment without details has no operating MIC';
    ASSERT (SELECT operating_mic FROM ref.listings_as_of('2025-07-01', now()) WHERE listing_id = 4992) = 'ZXAA';
    ASSERT (SELECT operating_mic FROM ref.listings_as_of('2025-07-01', now()) WHERE listing_id = 401) = 'ZXAA';

    -- A fact inserted already closed must exclude its end, like a closing does.
    INSERT INTO ref.legal_entity (entity_id) VALUES (9200);
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id)
                                VALUES (9200, 'x', '[2024-01-10 09:30Z,2024-01-15 11:00Z]', 27)$q$, 'RD002');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.listing_period (listing_id, valid, known, resolution_id)
                                       VALUES (4991, '[2024-01-01,2025-01-01)', tstzrange(%L, %L, '[]'), %s)$q$,
                                     now(), now() + interval '1 day', rule_id), 'RD002');
END $$;

-- Review finding 1: a merge is never a model's, however the rows arrive ---------------------------

DO $$
DECLARE model_id bigint := pg_temp.decide('model'); manual_id bigint := pg_temp.decide('manual');
BEGIN
    -- 201 and 204 hold different ISINs; a model may not declare one a duplicate of the other.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, resolution_id)
                                       VALUES (204, 201, 'duplicate', '2025-07-01', %s)$q$, model_id), 'RD005');
    -- Nor merge two entities by succession.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.entity_relationship (entity_id, kind, related_entity_id, resolution_id)
                                       VALUES (110, 'succeeded_by', 109, %s)$q$, model_id), 'RD005');
    -- Nor with the decision written in the same statement, by a data-modifying CTE that the
    -- main insert does not read, so it runs after it.
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, model_id, program_version,
                                               input_sha256, raw_output, outcome, decided_at)
                   VALUES (9101, 'same_instrument', '{}', 'model', 'm', 'v1', repeat('0', 64), '{}', 'linked',
                           '2025-07-01 00:00Z') RETURNING resolution_id),
             e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r)
        INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, known, resolution_id)
        VALUES (204, 201, 'duplicate', '2025-07-01', '[2025-07-01 00:00Z,)', 9101)$q$, 'RD005');
    -- A person may.
    INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, resolution_id)
    VALUES (207, 206, 'duplicate', '2025-07-01', manual_id);
END $$;

-- Review finding 2: a series link agrees with the feed's ISIN and MIC, each checked alone ----------

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule');
BEGIN
    -- Only the ISIN is wrong: 204's ISIN on ZXAB in EUR, linked to 201's EUR line on ZXAB.
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ8301145068', 'ZXAB', 'EUR', 'MONE'), 201, 401, '[2012-06-18,)', rule_id), 'RD006');
    -- Only the ISIN is wrong, off-venue: 503's key under another instrument.
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ4417020139', 'XOFF', 'USD', 'MONE'), 204, NULL, '(,)', rule_id), 'RD006');
    -- Only the MIC is wrong: 201's ISIN on ZXBB in EUR, linked to 201's EUR line on ZXAB.
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ4417020139', 'ZXBB', 'EUR', 'MONE'), 201, 401, '[2012-06-18,)', rule_id), 'RD006');
    -- An off-venue series with a listing; an on-venue series without one.
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ4417020139', 'XOFF', 'EUR', 'MONE'), 201, 401, '[2012-06-18,)', rule_id), 'RD006');
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ4417020139', 'ZXAB', 'EUR', 'MONE'), 201, NULL, '[2012-06-18,)', rule_id), 'RD006');
    -- All right: accepted.
    EXECUTE pg_temp.link(pg_temp.series('QZ4417020139', 'ZXAB', 'EUR', 'MONE', 'test-feed-2'), 201, 401, '[2012-06-18,)', rule_id);
END $$;

-- Review finding 3: a link covers only days its listing was admitted, at every moment of belief -----

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule');
BEGIN
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-05-01', now()) WHERE series_id = 504),
        'listing 405 opened on 2025-06-02: no link in May';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-06-01', now()) WHERE series_id = 504);
    ASSERT (SELECT listing_id FROM ref.series_as_of('2025-06-02', now()) WHERE series_id = 504) = 405;
    -- The delisted line: its last day, the day after, and what was believed around the correction.
    ASSERT (SELECT listing_id FROM ref.series_as_of('2024-03-28', now()) WHERE series_id = 505) = 403;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2024-03-29', now()) WHERE series_id = 505);
    ASSERT (SELECT resolution_id FROM ref.series_as_of('2024-06-01', '2024-04-03 08:19Z') WHERE series_id = 505) = 77;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2024-06-01', '2024-04-03 08:20Z') WHERE series_id = 505),
        'from the listing''s correction on, no link past its last day';
    -- Links reaching outside the listing's period are refused.
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ4417020139', 'ZXBB', 'GBX', 'MONE'), 201, 402, '(,)', rule_id), 'RD006');
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ6629051745', 'ZXBB', 'GBX', 'MONE'), 202, 403, '[2024-03-20,2024-04-05)', rule_id), 'RD006');
END $$;

DO $$
DECLARE d bigint := pg_temp.decide('rule', 'linked', 1062, 52);
BEGIN
    -- A listing's period corrected without its links: 502 would reach past the new end.
    ASSERT pg_temp.fails_with(ARRAY[
        format($q$UPDATE ref.listing_period SET known = tstzrange(lower(known), %L) WHERE listing_id = 402 AND upper_inf(known)$q$, now()),
        format($q$INSERT INTO ref.listing_period (listing_id, valid, end_reason, resolution_id) VALUES (402, '[2016-11-07,2025-01-01)', 'delisted', %s)$q$, d)],
        'RD006');
END $$;

-- Checks are deferred to commit: a correction may write its rows in any order. -----------------------

DO $$
DECLARE dl bigint := pg_temp.decide('rule', 'linked', 1062, 52); ds bigint := pg_temp.decide('rule', 'linked', 1082, 72);
BEGIN
    SET CONSTRAINTS ALL DEFERRED;
    UPDATE ref.listing_period SET known = tstzrange(lower(known), now()) WHERE listing_id = 402 AND upper_inf(known);
    INSERT INTO ref.listing_period (listing_id, valid, end_reason, resolution_id) VALUES (402, '[2016-11-07,2025-01-01)', 'delisted', dl);
    UPDATE ref.series_link SET known = tstzrange(lower(known), now()) WHERE series_id = 502 AND upper_inf(known);
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (ds, 31), (ds, 52), (ds, dl);
    INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id) VALUES (502, 201, 402, '[2016-11-07,2025-01-01)', ds);
    SET CONSTRAINTS ALL IMMEDIATE;   -- every pending check runs here, and passes
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-02-01', now()) WHERE series_id = 502);
    ASSERT (SELECT resolution_id FROM ref.series_as_of('2025-02-01', '2025-07-01') WHERE series_id = 502) = 72;
END $$;

-- Review finding 4: a ticker's scope is its operating MIC over its whole range, one per listing ------

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule');
BEGIN
    -- Under the segment MIC ZXBB, or an unrelated operating MIC (a range when 406 had no ticker).
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXBB', 'ZZQQ', 406, '[2025-05-01,2025-06-01)', 57)$q$, 'RD007');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXAA', 'ZZQQ', 406, '[2025-05-01,2025-06-01)', 57)$q$, 'RD007');
    -- The same ticker on a second line; a second ticker on one line.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXBA', 'ZZCV', 406, '[2025-06-02,)', 57)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXBA', 'ZZCX', 405, '[2025-06-02,)', 56)$q$, '23P01');
    ASSERT (SELECT count(*) = count(DISTINCT listing_id) FROM ref.listings_as_of('2025-07-01', now()));

    -- Re-review blocker: segment ZXBC sits under operator ZXBA until 2025-01-01, then under ZXAA.
    INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (398, 'ZXBC', 'SGMT');
    INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id) VALUES
        (398, 'SGMT', 303, 'Example Exchange B - Board C', '[2008-05-12,2025-01-01)', rule_id),
        (398, 'SGMT', 301, 'Example Exchange A - Board C', '[2025-01-01,)', rule_id);
    INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id) VALUES (4901, 204, 398, 'EUR', rule_id);
    INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES (4901, '[2024-01-01,)', rule_id);
    -- A ticker scoped ZXBA from 2024 on overlaps the ZXBA years but is not covered by them.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                       VALUES ('ticker', 'ZXBA', 'ZZCE', 4901, '[2024-01-01,)', %s)$q$, rule_id), 'RD007');
    INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
    VALUES ('ticker', 'ZXBA', 'ZZCE', 4901, '[2024-01-01,2025-01-01)', rule_id);
    -- The same for a series under the operating MIC ZXBA, linked to that line on ZXBB.
    ASSERT pg_temp.fails_with(pg_temp.link(pg_temp.series('QZ8301145068', 'ZXBA', 'EUR', 'MONE'), 204, 4901, '[2024-01-01,)', rule_id), 'RD006');
    EXECUTE pg_temp.link(pg_temp.series('QZ8301145068', 'ZXBA', 'EUR', 'MONE', 'test-feed-2'), 204, 4901, '[2024-01-01,2025-01-01)', rule_id);
END $$;

-- Review finding 5: blank or non-ASCII keys never form a series --------------------------------------

DO $$
BEGIN
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.series('   ', 'ZXBB', 'GBX', 'MONE')$q$, '23514');
    ASSERT pg_temp.fails_with(format($q$SELECT pg_temp.series(%L, 'ZXBB', 'GBX', 'MONE')$q$, E'\t'), '23514');
    ASSERT pg_temp.fails_with(format($q$SELECT pg_temp.series(%L, 'ZXBB', 'GBX', 'MONE')$q$, U&'\00A0'), '23514');
    ASSERT pg_temp.fails_with(format($q$SELECT pg_temp.series(%L, 'ZXBB', 'GBX', 'MONE')$q$, U&'QZ8301145068\00A0'), '23514');
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.series('QZ8301145068', ' ', 'GBX', 'MONE')$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, listing_id, resolution_id)
                                VALUES ('openfigi.figi', '   ', 405, 56)$q$, '23514');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.identifier (scheme, value, listing_id, resolution_id)
                                       VALUES ('openfigi.figi', %L, 405, 56)$q$, U&'\00A0'), '23514');
END $$;

-- Review finding 6: history cannot be rewritten, backdated or left without evidence ----------------

DO $$
DECLARE before jsonb := ref.why(75); d bigint;
BEGIN
    -- Decisions, evidence, alternatives and source records are append-only.
    ASSERT pg_temp.fails_with($q$UPDATE ref.resolution SET raw_output = '{"listing_id":405}' WHERE resolution_id = 75$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.resolution_evidence WHERE resolution_id = 76 AND source_record_id = 1068$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.resolution_alternative SET rejected_because = 'x' WHERE resolution_id = 76$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.source_record SET content = '{}' WHERE source_record_id = 1068$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.resolution WHERE resolution_id = 76$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$TRUNCATE ref.resolution_evidence$q$, 'RD001');
    ASSERT ref.why(75) = before, 'the explanation of 75 is unchanged';
    -- A recorded decision gets no new evidence or alternatives.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (76, 1082)$q$, 'RD004');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution_alternative (resolution_id, ordinal, candidate_kind, candidate_id, rejected_because)
                                VALUES (76, 9, 'listing', 402, 'x')$q$, 'RD004');
    -- Evidence retrieved after its decision, written in the same statement, before the decision.
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                   VALUES (9104, 'series', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z') RETURNING resolution_id)
        INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (9104, 1084)$q$, 'RD002');
    -- A decision earlier than the one it supersedes.
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
                   VALUES ('series', '{}', 'rule', 'r', '1', 'linked', 76, '2025-07-01 00:00Z') RETURNING resolution_id)
        INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r$q$, 'RD002');
    -- A decision made during the transaction (clock time, not the transaction's start) is accepted.
    PERFORM pg_sleep(0.01);
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
               VALUES ('series', '{}', 'rule', 'r', '1', 'linked', clock_timestamp()) RETURNING resolution_id)
    INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1084 FROM r;
    -- Facts: known starts at the decision, start included; never unbounded or elsewhere, nor with
    -- the decision written alongside in one statement.
    INSERT INTO ref.legal_entity (entity_id) VALUES (9100);
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id)
                                VALUES (9100, 'x', '(,)', 28)$q$, 'RD002');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id)
                                VALUES (9100, 'x', '[2024-01-01 00:00Z,)', 28)$q$, 'RD002');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id)
                                VALUES (9100, 'x', '(2024-01-15 11:00Z,)', 28)$q$, 'RD002');
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                   VALUES (9102, 'entity', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z') RETURNING resolution_id),
             e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r)
        INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id) VALUES (9100, 'x', '(,)', 9102)$q$, 'RD002');
    -- Left out, `known` needs a decision the insert can see: not one written after it.
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                   VALUES (9105, 'entity', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z') RETURNING resolution_id),
             e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r)
        INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (9100, 'x', 9105)$q$, 'RD002');
    -- Left out, `known` is taken from the decision, here one the insert reads from its CTE.
    WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
               VALUES (9103, 'entity', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z') RETURNING resolution_id),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1083 FROM r)
    INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) SELECT 9100, 'x', resolution_id FROM r;
    ASSERT (SELECT known FROM ref.entity_detail WHERE entity_id = 9100) = tstzrange('2025-07-01 00:00Z', NULL);
    -- A fact is never deleted; its only update closes an open range, keeping its start ...
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.series_link WHERE series_id = 501$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.series_link SET listing_id = 402 WHERE series_id = 501$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.listing_period SET known = tstzrange(lower(known), NULL)
                                 WHERE listing_id = 403 AND NOT upper_inf(known)$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.series_link SET known = tstzrange(lower(known), now(), '()')
                                 WHERE series_id = 501$q$, 'RD001');
    -- ... at the moment of a decision that supersedes the fact's own, never backdated.
    ASSERT pg_temp.fails_with($q$UPDATE ref.series_link SET known = tstzrange(lower(known), lower(known) + interval '1 second')
                                 WHERE series_id = 501$q$, 'RD002');
    ASSERT pg_temp.fails_with($q$UPDATE ref.entity_detail SET known = tstzrange(lower(known), now())
                                 WHERE entity_id = 112 AND upper_inf(known)$q$, 'RD002');
    d := pg_temp.decide('manual', 'linked', 1034, 28);
    UPDATE ref.entity_detail SET known = tstzrange(lower(known), now()) WHERE entity_id = 112 AND upper_inf(known);
    ASSERT NOT EXISTS (SELECT 1 FROM ref.entity_detail WHERE entity_id = 112 AND known @> now());
    -- A decision without evidence.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
                                VALUES ('series', '{}', 'rule', 'r', '1', 'linked', now())$q$, 'RD003');
END $$;

-- Review finding 7: a model never resolves what the feed or a rule contradicts --------------------

DO $$
DECLARE model_id bigint := pg_temp.decide('model'); manual_id bigint := pg_temp.decide('manual');
        rule_id bigint := pg_temp.decide('rule'); gbp bigint; perc bigint; bare bigint;
BEGIN
    -- Superseding the held contradiction (75) with a model's link.
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.decide('model', 'linked', 1084, 75)$q$, 'RD005');
    -- The same with the held decision written later in the same statement (a forward reference).
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version,
                                               model_id, program_version, input_sha256, raw_output, outcome,
                                               held_because, supersedes, decided_at)
                   VALUES (9201, 'series', '{}', 'model', NULL, NULL, 'm', 'v1', repeat('0', 64), '{}', 'linked', NULL, 9202, '2025-07-02 10:00Z'),
                          (9202, 'series', '{}', 'rule', 'r', '1', NULL, NULL, NULL, NULL, 'held', 'contradiction', NULL, '2025-07-02 09:30Z')
                   RETURNING resolution_id)
        INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1084 FROM r$q$, 'RD005');
    -- Chains run forward in time: a cycle, or superseding a later decision, is refused.
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
                   VALUES (9301, 'series', '{}', 'rule', 'r', '1', 'linked', 9302, '2025-07-02 10:00Z'),
                          (9302, 'series', '{}', 'rule', 'r', '1', 'linked', 9301, '2025-07-02 11:00Z') RETURNING resolution_id)
        INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1084 FROM r$q$, 'RD002');
    ASSERT pg_temp.fails_with($q$
        WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
                   VALUES (9401, 'series', '{}', 'rule', 'r', '1', 'linked', 9402, '2025-07-02 10:00Z'),
                          (9402, 'series', '{}', 'rule', 'r', '1', 'linked', NULL, '2025-07-02 11:00Z') RETURNING resolution_id)
        INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1084 FROM r$q$, 'RD002');

    -- A GBP series onto a GBX or USD line: not by a model, not by a person, not by a rule alone.
    gbp := pg_temp.series('QZ8301145068', 'ZXBB', 'GBP', 'MONE');
    ASSERT pg_temp.fails_with(pg_temp.link(gbp, 204, 405, '[2025-06-02,)', model_id), 'RD005');
    ASSERT pg_temp.fails_with(pg_temp.link(gbp, 204, 405, '[2025-06-02,)', manual_id), 'RD005');
    ASSERT pg_temp.fails_with(pg_temp.link(gbp, 204, 405, '[2025-06-02,)', rule_id), 'RD005');
    -- A rule under a recorded convention for this feed may; the convention covers GBX lines only.
    INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
    VALUES ('test-feed', 'currency', 'GBP', 'GBX', '[2025-06-02,)', pg_temp.decide('rule', 'linked', 1068));
    ASSERT pg_temp.fails_with(pg_temp.link(gbp, 204, 406, '[2025-06-02,)', rule_id), 'RD005');
    EXECUTE pg_temp.link(gbp, 204, 405, '[2025-06-02,)', rule_id);

    -- A notation that does not fit the instrument (PERC on a share class): the same.
    perc := pg_temp.series('QZ8301145068', 'ZXBB', 'GBX', 'PERC');
    ASSERT pg_temp.fails_with(pg_temp.link(perc, 204, 405, '[2025-06-02,)', model_id), 'RD005');
    ASSERT pg_temp.fails_with(pg_temp.link(perc, 204, 405, '[2025-06-02,)', rule_id), 'RD005');
    INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
    VALUES ('test-feed', 'notation', 'PERC', 'share_class', '[2025-06-02,)', pg_temp.decide('rule', 'linked', 1068));
    EXECUTE pg_temp.link(perc, 204, 405, '[2025-06-02,)', rule_id);

    -- A feed with no currency field contradicts nothing: a model may choose the line.
    bare := pg_temp.series('QZ8301145068', 'ZXBB', NULL, 'MONE', 'venue-b-quotes');
    EXECUTE pg_temp.link(bare, 204, 405, '[2025-06-02,)', model_id);
END $$;

-- Review finding 8: every overlap guard refuses an overlap; the series key treats NULLs as equal ----

DO $$
BEGIN
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, valid, resolution_id)
                                VALUES (102, 'x', '(,)', 12)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_relationship (entity_id, kind, related_entity_id, valid, resolution_id)
                                VALUES (104, 'directly_consolidated_by', 105, '[2024-04-02,)', 21)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.instrument_detail (instrument_id, name, valid, resolution_id)
                                VALUES (204, 'x', '(,)', 35)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.instrument_party (instrument_id, role, entity_id, valid, resolution_id)
                                VALUES (205, 'issuer', 107, '[2024-09-16,)', 34)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, resolution_id)
                                VALUES (202, 203, 'merger_by_amalgamation', '2024-04-02', 36)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.venue_detail (venue_id, mic_type, name, valid, resolution_id)
                                VALUES (301, 'OPRT', 'x', '[2010-03-01,)', 1)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.listing_period (listing_id, valid, resolution_id)
                                VALUES (401, '[2012-06-18,)', 51)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                VALUES (501, 201, 401, '[2012-06-18,)', 71)$q$, '23P01');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
                                VALUES ('venue-b-trades', 'currency', 'GBP', 'GBX', '[2025-07-01,)', 79)$q$, '23P01');
    -- The series key is unique, fields the feed does not carry included.
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.series('QZ4417020139', 'ZXAB', 'EUR', 'MONE', 'venue-a-trades')$q$, '23505');
    PERFORM pg_temp.series('QZ4417020139', 'ZXAB', NULL, NULL, 'venue-a-quotes');
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.series('QZ4417020139', 'ZXAB', NULL, NULL, 'venue-a-quotes')$q$, '23505');
    PERFORM pg_temp.series('QZ4417020139', NULL, NULL, 'MONE', 'venue-a-quotes');
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.series('QZ4417020139', NULL, NULL, 'MONE', 'venue-a-quotes')$q$, '23505');
END $$;

-- Foreign keys and overlap constraints are checked at commit too: any order within a transaction ---

DO $$
DECLARE d bigint := pg_temp.decide('rule', 'linked', 1012, 12);
BEGIN
    SET CONSTRAINTS ALL DEFERRED;
    -- A fact before its anchor and before its decision (so it gives `known`).
    INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id)
    VALUES (9600, 'Late Anchor plc', tstzrange(now(), NULL), 9601);
    INSERT INTO ref.legal_entity (entity_id) VALUES (9600);
    WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
               VALUES (9601, 'entity', '{}', 'rule', 'r', '1', 'linked', now()) RETURNING resolution_id)
    INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1012 FROM r;
    -- A corrected row before the closing of the row it replaces.
    INSERT INTO ref.entity_detail (entity_id, legal_name, jurisdiction, entity_status, resolution_id)
    VALUES (102, 'Example Exchange A N.V.', 'NL', 'inactive', d);
    UPDATE ref.entity_detail SET known = tstzrange(lower(known), now()) WHERE entity_id = 102 AND resolution_id = 12;
    SET CONSTRAINTS ALL IMMEDIATE;   -- every pending check, foreign keys and overlaps included, runs and passes
    ASSERT (SELECT legal_name FROM ref.entity_detail WHERE entity_id = 9600 AND known @> now()) = 'Late Anchor plc';
    ASSERT (SELECT entity_status FROM ref.entity_detail WHERE entity_id = 102 AND known @> now()) = 'inactive';
    -- Deferred, not dropped: a reference still missing, or an overlap still there, at the end.
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$INSERT INTO ref.entity_detail (entity_id, legal_name, known, resolution_id) VALUES (9602, 'x', tstzrange(%L, NULL), %s)$q$, now(), d),
        'SET CONSTRAINTS ALL IMMEDIATE'], '23503');
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) VALUES (103, 'x', %s)$q$, d),
        'SET CONSTRAINTS ALL IMMEDIATE'], '23P01');
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

-- Correcting a venue's details revalidates the tickers and series links on its lines -------------

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule'); s bigint; move bigint; t timestamptz;
        moved text[]; tickers text[]; link text[];
BEGIN
    -- Segment ZXBD under operating MIC ZXBA, a line of 204 on it with a ticker scoped ZXBA, and a
    -- series keyed by ZXBA linked to the line.
    INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (397, 'ZXBD', 'SGMT');
    INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id)
    VALUES (397, 'SGMT', 303, 'Example Exchange B - Board D', '[2008-05-12,)', rule_id);
    INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id) VALUES (4971, 204, 397, 'EUR', rule_id);
    INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES (4971, '[2024-01-01,)', rule_id);
    INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
    VALUES ('ticker', 'ZXBA', 'ZZCD', 4971, '[2024-01-01,)', rule_id);
    s := pg_temp.series('QZ8301145068', 'ZXBA', 'EUR', 'MONE', 'test-feed-venue');
    EXECUTE pg_temp.link(s, 204, 4971, '[2024-01-01,)', rule_id);

    -- Later, the segment moves to operator ZXAA from 2025-01-01.
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
               VALUES ('venue', '{"mic":"ZXBD"}', 'rule', 'iso10383-load', '1', 'linked', rule_id, clock_timestamp())
               RETURNING resolution_id, decided_at),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1004 FROM r)
    SELECT resolution_id, decided_at INTO move, t FROM r;
    moved := ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$UPDATE ref.venue_detail SET known = tstzrange(lower(known), %L) WHERE venue_id = 397 AND upper_inf(known)$q$, t),
        format($q$INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id) VALUES
                    (397, 'SGMT', 303, 'Example Exchange B - Board D', '[2008-05-12,2025-01-01)', %1$s),
                    (397, 'SGMT', 301, 'Example Exchange A - Board D', '[2025-01-01,)', %1$s)$q$, move)];
    tickers := ARRAY[
        format($q$UPDATE ref.identifier SET known = tstzrange(lower(known), %L) WHERE listing_id = 4971 AND upper_inf(known)$q$, t),
        format($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id) VALUES
                    ('ticker', 'ZXBA', 'ZZCD', 4971, '[2024-01-01,2025-01-01)', %1$s),
                    ('ticker', 'ZXAA', 'ZZCD', 4971, '[2025-01-01,)', %1$s)$q$, move)];
    link := ARRAY[
        format($q$UPDATE ref.series_link SET known = tstzrange(lower(known), %L) WHERE series_id = %s AND upper_inf(known)$q$, t, s),
        pg_temp.link(s, 204, 4971, '[2024-01-01,2025-01-01)', move)];
    -- Moved without re-deciding the ticker: refused, as is the ticker re-decided but not the link.
    ASSERT pg_temp.fails_with(moved || 'SET CONSTRAINTS ALL IMMEDIATE'::text, 'RD007');
    SET CONSTRAINTS ALL IMMEDIATE;
    ASSERT pg_temp.fails_with(moved || tickers || 'SET CONSTRAINTS ALL IMMEDIATE'::text, 'RD006');
    SET CONSTRAINTS ALL IMMEDIATE;
    -- With both re-decided in the same transaction, the correction stands.
    ASSERT NOT pg_temp.fails_with(moved || tickers || link || 'SET CONSTRAINTS ALL IMMEDIATE'::text, 'none');
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'ZZCD', '2025-06-01', clock_timestamp(), 'ZXAA')) = 4971;
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'ZZCD', '2025-06-01', now(), 'ZXBA')) = 4971,
        'what was believed before the move';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-06-01', clock_timestamp()) WHERE series_id = s);
END $$;

-- Withdrawing a feed convention revalidates the links that rely on it ------------------------------

DO $$
DECLARE conv bigint := pg_temp.decide('rule', 'linked', 1068); rule_id bigint := pg_temp.decide('rule');
        gbp bigint := pg_temp.series('QZ8301145068', 'ZXBB', 'GBP', 'MONE', 'test-feed-conv');
        t timestamptz; w bigint; unlink bigint;
BEGIN
    -- A feed that reports GBX lines as GBP, and a GBP series linked to the GBX line under that.
    INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
    VALUES ('test-feed-conv', 'currency', 'GBP', 'GBX', '[2025-06-02,)', conv);
    EXECUTE pg_temp.link(gbp, 204, 405, '[2025-06-02,)', rule_id);
    -- Later, the convention is withdrawn (w), and the link with it (unlink), at one moment t.
    t := clock_timestamp();
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
               VALUES ('series', '{}', 'rule', 'venue-notice-load', '1', 'linked', conv, t),
                      ('series', '{}', 'rule', 'feed-currency-convention', '1', 'rejected', rule_id, t)
               RETURNING resolution_id, outcome),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1068 FROM r)
    SELECT max(resolution_id) FILTER (WHERE outcome = 'linked'), max(resolution_id) FILTER (WHERE outcome = 'rejected')
      INTO w, unlink FROM r;
    -- Closed without closing the link: refused. Narrowed to 2025 without it: refused too.
    ASSERT pg_temp.fails_with(format($q$UPDATE ref.feed_convention SET known = tstzrange(lower(known), %L) WHERE resolution_id = %s$q$, t, conv), 'RD005');
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$UPDATE ref.feed_convention SET known = tstzrange(lower(known), %L) WHERE resolution_id = %s$q$, t, conv),
        format($q$INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
                   VALUES ('test-feed-conv', 'currency', 'GBP', 'GBX', '[2025-06-02,2026-01-01)', %s)$q$, w),
        'SET CONSTRAINTS ALL IMMEDIATE'], 'RD005');
    SET CONSTRAINTS ALL IMMEDIATE;
    -- Withdrawn with the link closed at the same moment: the series is unresolved from then on.
    SET CONSTRAINTS ALL DEFERRED;
    UPDATE ref.feed_convention SET known = tstzrange(lower(known), t) WHERE resolution_id = conv;
    UPDATE ref.series_link SET known = tstzrange(lower(known), t) WHERE series_id = gbp AND upper_inf(known);
    SET CONSTRAINTS ALL IMMEDIATE;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-07-02', clock_timestamp()) WHERE series_id = gbp);
    ASSERT (SELECT listing_id FROM ref.series_as_of('2025-07-02', now()) WHERE series_id = gbp) = 405;
    -- What a notation means for a class (ref.notation_class) is never withdrawn under a link.
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.notation_class WHERE notation = 'MONE' AND class = 'share_class'$q$, 'RD001');
END $$;

-- A check run early, alone, cannot pass on rows not written yet ------------------------------------
-- (SET CONSTRAINTS <one check> IMMEDIATE runs that check before the rest of the transaction)

DO $$
DECLARE d bigint := pg_temp.decide('rule');
BEGIN
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (d, 31), (d, 52);
    -- A link to 402 written before its series, its own check forced then, and the series written
    -- after with a MIC, a currency and a notation that contradict the line.
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                   VALUES (9701, 201, 402, '[2016-11-07,)', %s)$q$, d),
        'SET CONSTRAINTS ref.g90_check_series_link IMMEDIATE',
        $q$INSERT INTO ref.series (series_id, feed, isin, mic, currency, notation)
           VALUES (9701, 'test-feed-early', 'QZ4417020139', 'ZXAB', 'USD', 'PERC')$q$,
        'SET CONSTRAINTS ALL IMMEDIATE'], '23503');
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

DO $$
DECLARE conv bigint := pg_temp.decide('rule', 'linked', 1068); clean bigint := pg_temp.decide('rule');
        m bigint := pg_temp.decide('model'); gbp bigint := pg_temp.series('QZ8301145068', 'ZXBB', 'GBP', 'MONE', 'test-feed-basis');
BEGIN
    INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
    VALUES ('test-feed-basis', 'currency', 'GBP', 'GBX', '[2025-06-02,)', conv);
    EXECUTE pg_temp.link(gbp, 204, 405, '[2025-06-02,)', clean);
    -- A basis written after the link makes its decision derive from a model: refused, since a
    -- link under a convention is a rule's. The same for the convention's own decision.
    ASSERT pg_temp.fails_with(format('INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (%s, %s)', clean, m), 'RD005');
    ASSERT pg_temp.fails_with(format('INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (%s, %s)', conv, m), 'RD005');
END $$;

DO $$
DECLARE by_rule bigint := pg_temp.decide_at('2025-01-01 00:00Z', 1041);
        by_model bigint := pg_temp.decide_at('2025-06-01 00:00Z', 1041, by_rule, 'model');
BEGIN
    -- A model's underlying believed from June, then the rule's other underlying, believed from
    -- January until the model's decision, written after it: the model replaced what the rule
    -- decided. Refused, as it is when the rule's row comes first.
    INSERT INTO ref.instrument (instrument_id, class) VALUES (9710, 'option_series');
    INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, resolution_id)
    VALUES (9710, 'has_underlying', 204, by_model);
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, known, resolution_id)
                                       VALUES (9710, 'has_underlying', 201, '[2025-01-01 00:00Z,2025-06-01 00:00Z)', %s)$q$, by_rule), 'RD005');
END $$;

DO $$
DECLARE isin text := (SELECT 'QZ000000972' || d FROM generate_series(0, 9) d WHERE ref.isin_is_valid('QZ000000972' || d));
        early bigint := pg_temp.decide_at('2025-01-01 00:00Z', 1041); later bigint := pg_temp.decide_at('2025-02-01 00:00Z', 1041);
        d bigint := pg_temp.decide_at('2025-06-01 00:00Z', 1041); s bigint;
BEGIN
    INSERT INTO ref.instrument (instrument_id, class) VALUES (9720, 'share_class');
    s := pg_temp.series(isin, 'XOFF', 'EUR', 'MONE', 'test-feed-late');
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (d, early);
    -- The link relies on two assignments of the ISIN; its basis names one. The link's check is
    -- forced while only that one is written; the other comes after. Refused when it does.
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$INSERT INTO ref.identifier (scheme, value, instrument_id, valid, resolution_id) VALUES ('isin', %L, 9720, '[2021-01-01,2022-01-01)', %s)$q$, isin, early),
        format($q$INSERT INTO ref.series_link (series_id, instrument_id, valid, resolution_id) VALUES (%s, 9720, '[2021-01-01,)', %s)$q$, s, d),
        'SET CONSTRAINTS ref.g90_check_series_link IMMEDIATE',
        format($q$INSERT INTO ref.identifier (scheme, value, instrument_id, valid, resolution_id) VALUES ('isin', %L, 9720, '[2022-01-01,)', %s)$q$, isin, later),
        'SET CONSTRAINTS ALL IMMEDIATE'], 'RD008');
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

DO $$
DECLARE d bigint := pg_temp.decide('rule');
BEGIN
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (d, 31);
    -- A line on a venue not written yet, a link keyed by another MIC to it, the link's check
    -- forced, then an unrelated operating venue written under that id.
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id) VALUES (9801, 201, 9802, 'EUR', %s)$q$, d),
        format($q$INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES (9801, '[2012-06-18,)', %s)$q$, d),
        $q$INSERT INTO ref.series (series_id, feed, isin, mic, currency, notation) VALUES (9803, 'test-feed-venue-late', 'QZ4417020139', 'ZXAB', 'EUR', 'MONE')$q$,
        format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id) VALUES (9803, 201, 9801, '[2012-06-18,)', %s)$q$, d),
        'SET CONSTRAINTS ref.g90_check_series_link IMMEDIATE',
        $q$INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (9802, 'ZXQQ', 'OPRT')$q$,
        'SET CONSTRAINTS ALL IMMEDIATE'], '23503');
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

DO $$
DECLARE conv bigint := pg_temp.decide_at('2025-07-15 00:00Z', 1068);
        gbp bigint := pg_temp.series('QZ8301145068', 'ZXBB', 'GBP', 'MONE', 'test-feed-no-decision');
BEGIN
    INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
    VALUES ('test-feed-no-decision', 'currency', 'GBP', 'GBX', '[2025-06-02,)', conv);
    -- A link under the convention, with its basis, before its decision; the link's check forced;
    -- then the decision, a person's, which may not link a currency mismatch.
    ASSERT pg_temp.fails_with(ARRAY['SET CONSTRAINTS ALL DEFERRED',
        format($q$INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (9810, 35), (9810, 56), (9810, %s)$q$, conv),
        format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, known, resolution_id)
                   VALUES (%s, 204, 405, '[2025-06-02,)', '[2025-08-01 00:00Z,)', 9810)$q$, gbp),
        'SET CONSTRAINTS ref.g90_check_series_link IMMEDIATE',
        $q$WITH r AS (INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, decided_by, outcome, decided_at)
                      VALUES (9810, 'series', '{}', 'manual', 'tester@example.org', 'linked', '2025-08-01 00:00Z') RETURNING resolution_id)
           INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1084 FROM r$q$,
        'SET CONSTRAINTS ALL IMMEDIATE'], '23503');
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

DO $$
DECLARE d bigint;
BEGIN
    -- A decision checked early by name passes when it is complete, whatever a link written after
    -- it still waits for: here its series, written later.
    SET CONSTRAINTS ALL DEFERRED;
    d := pg_temp.decide('rule');
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (d, 31);
    INSERT INTO ref.series_link (series_id, instrument_id, valid, resolution_id) VALUES (9821, 201, '(,)', d);
    SET CONSTRAINTS ref.g90_check_resolution IMMEDIATE;
    INSERT INTO ref.series (series_id, feed, isin, mic, currency, notation)
    VALUES (9821, 'test-feed-series-late', 'QZ4417020139', 'XOFF', 'EUR', 'MONE');
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

DO $$
DECLARE d bigint := pg_temp.decide('rule');
        s bigint := pg_temp.series('QZ4417020139', 'ZXAB', 'EUR', 'MONE', 'test-feed-basis-late');
BEGIN
    -- A new link to listing 401, the listing's check run early by name, then the decision's
    -- basis: the listing's check asks for the basis of its links only when a period is written.
    SET CONSTRAINTS ALL DEFERRED;
    INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
    VALUES (s, 201, 401, '[2012-06-18,)', d);
    SET CONSTRAINTS ref.g90_check_listing_fit IMMEDIATE;
    INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES (d, 31), (d, 51);
    SET CONSTRAINTS ALL IMMEDIATE;
END $$;

-- A row written and closed in one transaction is checked as it was left ------------------------------

DO $$
DECLARE v0 bigint := pg_temp.decide_at('2025-01-01 00:00Z', 1004); a bigint := pg_temp.decide_at('2025-02-01 00:00Z', 1004);
        mv bigint := pg_temp.decide_at('2025-03-01 00:00Z', 1004, v0); tk bigint := pg_temp.decide_at('2025-03-01 00:00Z', 1004, a);
BEGIN
    -- A segment under ZXBA, a line with a ticker scoped ZXBA, then, in the same transaction, the
    -- segment moved to ZXAA and the ticker ended at that moment: a valid history.
    SET CONSTRAINTS ALL DEFERRED;
    INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (395, 'ZXBF', 'SGMT');
    INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id)
    VALUES (395, 'SGMT', 303, 'Example Exchange B - Board F', '[2008-05-12,)', v0);
    INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id) VALUES (4951, 204, 395, 'EUR', v0);
    INSERT INTO ref.listing_period (listing_id, valid, resolution_id) VALUES (4951, '[2024-01-01,)', v0);
    INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
    VALUES ('ticker', 'ZXBA', 'ZZCF', 4951, '[2024-01-01,)', a);
    UPDATE ref.venue_detail SET known = tstzrange(lower(known), '2025-03-01 00:00Z') WHERE venue_id = 395;
    INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, valid, resolution_id) VALUES
        (395, 'SGMT', 303, 'Example Exchange B - Board F', '[2008-05-12,2025-01-01)', mv),
        (395, 'SGMT', 301, 'Example Exchange A - Board F', '[2025-01-01,)', mv);
    UPDATE ref.identifier SET known = tstzrange(lower(known), '2025-03-01 00:00Z') WHERE listing_id = 4951;
    SET CONSTRAINTS ALL IMMEDIATE;
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'ZZCF', '2024-06-01', '2025-02-15 00:00Z', 'ZXBA')) = 4951;
END $$;

DO $$
DECLARE conv bigint := pg_temp.decide_at('2025-08-01 00:00Z', 1068); l bigint := pg_temp.decide_at('2025-09-01 00:00Z', 1084);
        w bigint := pg_temp.decide_at('2025-10-01 00:00Z', 1068, conv); u bigint := pg_temp.decide_at('2025-10-01 00:00Z', 1084, l);
        gbp bigint := pg_temp.series('QZ8301145068', 'ZXBB', 'GBP', 'MONE', 'test-feed-closed');
BEGIN
    -- A convention and a link under it, then both withdrawn at one moment, all in one transaction.
    SET CONSTRAINTS ALL DEFERRED;
    INSERT INTO ref.feed_convention (feed, field, reported, means, valid, resolution_id)
    VALUES ('test-feed-closed', 'currency', 'GBP', 'GBX', '[2025-06-02,)', conv);
    EXECUTE pg_temp.link(gbp, 204, 405, '[2025-06-02,)', l);
    UPDATE ref.feed_convention SET known = tstzrange(lower(known), '2025-10-01 00:00Z') WHERE resolution_id = conv;
    UPDATE ref.series_link SET known = tstzrange(lower(known), '2025-10-01 00:00Z') WHERE series_id = gbp;
    SET CONSTRAINTS ALL IMMEDIATE;
    ASSERT (SELECT listing_id FROM ref.series_as_of('2025-07-01', '2025-09-15 00:00Z') WHERE series_id = gbp) = 405;
END $$;

-- The writer role: what a loader does, and nothing that would switch a guard off -----------------

DO $$
BEGIN
    ASSERT (SELECT NOT rolsuper AND NOT rolcanlogin FROM pg_roles WHERE rolname = 'ref_writer');
    ASSERT ref.writer_role_unsafe() IS NULL;
    -- A writer that owned a function in ref could replace a trigger function: refused.
    CREATE FUNCTION ref.scratch() RETURNS int LANGUAGE sql AS 'SELECT 1';
    ALTER FUNCTION ref.scratch() OWNER TO ref_writer;
    ASSERT ref.writer_role_unsafe() = 'owns a function in ref', ref.writer_role_unsafe();
    DROP FUNCTION ref.scratch();
    -- A writer that belonged to a role allowed to set session_replication_role could switch to
    -- it (SET ROLE) even without inheriting its privileges, turn the triggers off and switch
    -- back: refused, as is membership of any role.
    CREATE ROLE ref_test_replica NOLOGIN;
    GRANT SET ON PARAMETER session_replication_role TO ref_test_replica;
    GRANT ref_test_replica TO ref_writer WITH INHERIT FALSE, SET TRUE;
    ASSERT ref.writer_role_unsafe() = 'belongs to role ref_test_replica', ref.writer_role_unsafe();
    REVOKE ref_test_replica FROM ref_writer;
    ASSERT ref.writer_role_unsafe() IS NULL;
END $$;

-- The commit check's trigger functions run as the schema's owner, on ref's own tables only.
DO $$
BEGIN
    CREATE TEMP TABLE owner_scratch (resolution_id bigint);
    CREATE TRIGGER q AFTER INSERT ON owner_scratch FOR EACH ROW EXECUTE FUNCTION ref.queue_check('decision');
    ASSERT pg_temp.fails_with('INSERT INTO owner_scratch VALUES (1)', '42501');
    DROP TABLE owner_scratch;
END $$;

SET LOCAL ROLE ref_writer;
DO $$
DECLARE d bigint;
BEGIN
    -- A correction, as a loader writes it: a decision with evidence, a fact closed, its replacement.
    WITH r AS (INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
               VALUES ('entity', '{}', 'rule', 'gleif-level1-load', '1', 'linked', 13, clock_timestamp()) RETURNING resolution_id),
         e AS (INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, 1013 FROM r)
    SELECT resolution_id INTO d FROM r;
    UPDATE ref.entity_detail SET known = tstzrange(lower(known), (SELECT decided_at FROM ref.resolution WHERE resolution_id = d))
     WHERE entity_id = 103 AND upper_inf(known);
    INSERT INTO ref.entity_detail (entity_id, legal_name, jurisdiction, entity_status, resolution_id)
    VALUES (103, 'Example Exchange B plc', 'GB', 'inactive', d);
    ASSERT (SELECT entity_status FROM ref.entity_detail WHERE entity_id = 103 AND known @> clock_timestamp()) = 'inactive';
    -- What it may not do.
    ASSERT pg_temp.fails_with('ALTER TABLE ref.series_link DISABLE TRIGGER ALL', '42501');
    ASSERT pg_temp.fails_with('SET session_replication_role = replica', '42501');
    ASSERT pg_temp.fails_with($q$CREATE OR REPLACE FUNCTION ref.check_fact_time() RETURNS trigger LANGUAGE plpgsql
                                 AS 'BEGIN RETURN NULL; END'$q$, '42501');
    ASSERT pg_temp.fails_with('CREATE TABLE ref.scratch (a int)', '42501');
    ASSERT pg_temp.fails_with('DROP TABLE ref.series_link', '42501');
    ASSERT pg_temp.fails_with('UPDATE ref.series_link SET listing_id = 402 WHERE series_id = 501', '42501');
    ASSERT pg_temp.fails_with('DELETE FROM ref.series_link WHERE series_id = 501', '42501');
    ASSERT pg_temp.fails_with('TRUNCATE ref.series_link', '42501');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.notation_class (notation, class) VALUES ('PERC', 'share_class')$q$, '42501');
    ASSERT pg_temp.fails_with($q$UPDATE ref.resolution SET reason = 'x' WHERE resolution_id = 76$q$, '42501');
END $$;
DO $$
BEGIN
    -- The commit check's queue is the check's own: a writer can neither read it nor take out
    -- what its rows put in, which would skip their checks.
    ASSERT pg_temp.fails_with('SELECT count(*) FROM ref.pending_check', '42501');
    ASSERT pg_temp.fails_with('DELETE FROM ref.pending_check', '42501');
    ASSERT pg_temp.fails_with('UPDATE ref.pending_check SET locked = true', '42501');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.pending_check (xact, kind, key) VALUES (pg_current_xact_id(), 'decision', '{}')$q$, '42501');
    -- Nor run the check's functions, which act as the owner, on a table of its own.
    ASSERT pg_temp.fails_with(ARRAY['CREATE TEMP TABLE writer_scratch (resolution_id bigint)',
        $q$CREATE TRIGGER q AFTER INSERT ON writer_scratch FOR EACH ROW EXECUTE FUNCTION ref.queue_check('decision')$q$], '42501');
    ASSERT pg_temp.fails_with(ARRAY['CREATE TEMP TABLE writer_scratch (resolution_id bigint)',
        $q$CREATE CONSTRAINT TRIGGER r AFTER INSERT ON writer_scratch DEFERRABLE INITIALLY DEFERRED
           FOR EACH ROW EXECUTE FUNCTION ref.run_checks('decision')$q$], '42501');
END $$;
RESET ROLE;

ROLLBACK;
