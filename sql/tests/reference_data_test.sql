-- As-of queries over the worked rows, as tests. Run after sql/reference_data.sql and
-- sql/reference_data_examples.sql:
--
--   psql -v ON_ERROR_STOP=1 -f sql/tests/reference_data_test.sql
--
-- Each block raises an error when an assertion fails. Everything runs in one transaction that
-- is rolled back, so the tests leave the database as they found it.

BEGIN;
SET LOCAL plpgsql.check_asserts = on;

-- A helper for the tests only: true when the statement fails with the given SQLSTATE.
CREATE FUNCTION pg_temp.fails_with(stmt text, state text) RETURNS boolean
LANGUAGE plpgsql AS $$
BEGIN
    EXECUTE stmt;
    RETURN false;
EXCEPTION WHEN OTHERS THEN
    IF SQLSTATE = state THEN RETURN true; END IF;
    RAISE;
END
$$;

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
    -- Found by ISIN, the instrument is 201, issued by 101.
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ4417020139', '2025-07-01', now())) = 201;
    ASSERT (SELECT entity_id FROM ref.instrument_party WHERE instrument_id = 201 AND role = 'issuer') = 101;
END $$;

-- 2. An unlisted bond: an instrument with two issuers and no listing -------------------------

DO $$
DECLARE issuers bigint[];
BEGIN
    ASSERT (SELECT object_id FROM ref.identifier_holder('isin', 'QZ27K0319550', '2025-01-01', now())) = 205;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.listings_as_of('2025-01-01', now()) WHERE instrument_id = 205),
        'the bond has no listing';
    SELECT array_agg(entity_id ORDER BY entity_id) INTO issuers
      FROM ref.instrument_party
     WHERE instrument_id = 205 AND role = 'issuer'
       AND valid @> date '2025-01-01' AND known @> now();
    ASSERT issuers = ARRAY[107, 108]::bigint[], format('co-issuers %s', issuers);
    -- Before the database learned of it (2024-09-20), the ISIN named nothing.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('isin', 'QZ27K0319550', '2025-01-01', '2024-09-01'));
END $$;

-- 3. A reused ticker: CRVD on venue B names different listings on different days --------------

DO $$
BEGIN
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'CRVD', '2024-01-15', now(), 'ZXBA')) = 403,
        'CRVD on 2024-01-15 is Corvid Mining''s line';
    ASSERT (SELECT instrument_id FROM ref.listing WHERE listing_id = 403) = 202;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('ticker', 'CRVD', '2024-12-01', now(), 'ZXBA')),
        'CRVD names nothing between the two companies';
    ASSERT (SELECT object_id FROM ref.identifier_holder('ticker', 'CRVD', '2025-07-01', now(), 'ZXBA')) = 405,
        'CRVD on 2025-07-01 is Carver Digital''s GBX line';
    ASSERT (SELECT instrument_id FROM ref.listing WHERE listing_id = 405) = 204;
    -- The same ticker on another venue is another identifier.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier_holder('ticker', 'CRVD', '2025-07-01', now(), 'ZXAA'));
END $$;

-- 4. Delisting and successor ------------------------------------------------------------------

DO $$
DECLARE p record;
BEGIN
    SELECT valid, end_reason INTO p FROM ref.listing_period WHERE listing_id = 403 AND known @> now();
    ASSERT p.valid = daterange('2015-03-02', '2024-03-29'), format('403 listed %s', p.valid);
    ASSERT p.end_reason = 'merged';
    ASSERT (SELECT successor_id FROM ref.instrument_succession
             WHERE predecessor_id = 202 AND known @> now()) = 203;
    -- The successor's line exists on the day after; the predecessor's does not.
    ASSERT EXISTS (SELECT 1 FROM ref.listings_as_of('2024-04-02', now()) WHERE listing_id = 404);
    ASSERT NOT EXISTS (SELECT 1 FROM ref.listings_as_of('2024-04-02', now()) WHERE listing_id = 403);
END $$;

-- 5. A name change, valid from its effective date, known from when it was learned --------------

DO $$
DECLARE name_then text;
BEGIN
    SELECT legal_name INTO name_then FROM ref.entity_detail
     WHERE entity_id = 101 AND valid @> date '2023-01-01' AND known @> now();
    ASSERT name_then = 'Aldermoor Industries N.V.', name_then;
    SELECT legal_name INTO name_then FROM ref.entity_detail
     WHERE entity_id = 101 AND valid @> date '2024-01-01' AND known @> now();
    ASSERT name_then = 'Aldermoor Holdings N.V.', name_then;
    -- What was believed on 2023-03-01 about 2024: the old name, not yet changed.
    SELECT legal_name INTO name_then FROM ref.entity_detail
     WHERE entity_id = 101 AND valid @> date '2024-01-01' AND known @> timestamptz '2023-03-01';
    ASSERT name_then = 'Aldermoor Industries N.V.', name_then;
    -- The LEI did not change with the name.
    ASSERT (SELECT object_id FROM ref.identifier_holder('lei', 'ZZZZ00ALDRMR4H7Q2K28', '2024-01-01', now())) = 101;
END $$;

-- 6. An as-of query shows what was believed at a past time, and why ---------------------------

DO $$
DECLARE s record; w jsonb;
BEGIN
    -- 2025-07-02 noon: the rule had held series 504; it was linked to nothing.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-07-02', '2025-07-02 12:00Z') WHERE series_id = 504),
        'series 504 was unresolved on 2025-07-02';
    ASSERT (SELECT outcome FROM ref.resolution WHERE resolution_id = 74) = 'held';

    -- 2025-07-05: a model had linked it to the USD line, with confidence 0.62.
    SELECT * INTO s FROM ref.series_as_of('2025-07-02', '2025-07-05') WHERE series_id = 504;
    ASSERT s.listing_id = 406 AND s.method = 'model' AND s.confidence = 0.620,
        format('belief on 2025-07-05: %s', to_jsonb(s));
    w := ref.why(s.resolution_id);
    ASSERT w->>'model_id' IS NOT NULL AND w->>'raw_output' IS NOT NULL AND w->>'input_sha256' IS NOT NULL;
    ASSERT (w->>'supersedes')::bigint = 74, 'the model decision replaced the held rule decision';
    ASSERT jsonb_path_exists(w, '$.alternatives[*] ? (@.id == 405)'), 'the GBX line was considered';

    -- Now: a person overrode the model; the GBX line, and why.
    SELECT * INTO s FROM ref.series_as_of('2025-07-02', now()) WHERE series_id = 504;
    ASSERT s.listing_id = 405 AND s.method = 'manual', format('belief now: %s', to_jsonb(s));
    w := ref.why(s.resolution_id);
    ASSERT w->>'decided_by' = 'reviewer@example.org';
    ASSERT (w->>'supersedes')::bigint = 75, 'the manual decision overrode the model''s';
    ASSERT jsonb_path_exists(w, '$.evidence[*] ? (@.source == "venue-b" && @.role == "support")'),
        'the override cites the venue''s notice';

    -- The model's decision is still there, marked as a model's, for anyone to re-check.
    ASSERT (SELECT method FROM ref.resolution WHERE resolution_id = 75) = 'model';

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
    ASSERT (SELECT count(DISTINCT entity_id) FROM ref.entity_detail
             WHERE legal_name = 'Harbour Lane Trading Ltd' AND known @> now()) = 2;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.identifier WHERE scheme = 'lei' AND entity_id IN (109, 110));
    -- Two instruments with the same name and no ISIN stay two instruments.
    ASSERT (SELECT count(DISTINCT instrument_id) FROM ref.instrument_detail
             WHERE name = 'Harbour Lane Trading Ltd 6% loan notes 2027') = 2;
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

    -- The model's held proposal to merge 109 and 110 wrote no link, and none can cite it.
    ASSERT NOT EXISTS (SELECT 1 FROM ref.entity_relationship WHERE resolution_id IN (25, 26));
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_relationship (entity_id, kind, related_entity_id, resolution_id)
                                VALUES (110, 'succeeded_by', 109, 25)$q$, '23503');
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
                                VALUES ('ticker', 'CRVX', 405, 56)$q$, '23514');
    -- Identifiers keep their leading zeros as text.
    ASSERT (SELECT value FROM ref.identifier WHERE scheme = 'cik' AND entity_id = 101) = '0099990001';
END $$;

-- 10. Every link in the worked rows carries a resolution record with evidence ------------------

DO $$
DECLARE missing bigint[];
BEGIN
    SELECT array_agg(DISTINCT resolution_id) INTO missing FROM (
        SELECT resolution_id FROM ref.entity_detail       UNION ALL
        SELECT resolution_id FROM ref.entity_relationship UNION ALL
        SELECT resolution_id FROM ref.instrument_detail   UNION ALL
        SELECT resolution_id FROM ref.instrument_party    UNION ALL
        SELECT resolution_id FROM ref.instrument_succession UNION ALL
        SELECT resolution_id FROM ref.venue_detail        UNION ALL
        SELECT resolution_id FROM ref.listing             UNION ALL
        SELECT resolution_id FROM ref.listing_period      UNION ALL
        SELECT resolution_id FROM ref.identifier          UNION ALL
        SELECT resolution_id FROM ref.series_link
    ) links(resolution_id)
    WHERE NOT EXISTS (SELECT 1 FROM ref.resolution_evidence e WHERE e.resolution_id = links.resolution_id);
    ASSERT missing IS NULL, format('links whose decision cites no evidence: %s', missing);
    -- Each row was recorded when its decision was made.
    SELECT array_agg(DISTINCT f.resolution_id) INTO missing FROM (
        SELECT resolution_id, known FROM ref.entity_detail       UNION ALL
        SELECT resolution_id, known FROM ref.entity_relationship UNION ALL
        SELECT resolution_id, known FROM ref.instrument_detail   UNION ALL
        SELECT resolution_id, known FROM ref.instrument_party    UNION ALL
        SELECT resolution_id, known FROM ref.instrument_succession UNION ALL
        SELECT resolution_id, known FROM ref.venue_detail        UNION ALL
        SELECT resolution_id, known FROM ref.listing_period      UNION ALL
        SELECT resolution_id, known FROM ref.identifier          UNION ALL
        SELECT resolution_id, known FROM ref.series_link
    ) f JOIN ref.resolution r USING (resolution_id)
    WHERE lower(f.known) <> r.decided_at;
    ASSERT missing IS NULL, format('rows recorded at another time than their decision: %s', missing);
    -- At least one decision of each method, and a manual override of a model.
    ASSERT (SELECT count(DISTINCT method) FROM ref.resolution) = 3;
    ASSERT EXISTS (SELECT 1 FROM ref.resolution m JOIN ref.resolution o ON o.supersedes = m.resolution_id
                    WHERE m.method = 'model' AND m.outcome = 'linked' AND o.method = 'manual');
END $$;

-- 11. The resolution record keeps methods apart ----------------------------------------------

DO $$
BEGIN
    -- A model decision without its raw output, or a rule decision dressed as a model's: refused.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, model_id, program_version,
                                    input_sha256, outcome, decided_at)
                                VALUES ('series', '{}', 'model', 'm', 'v1', repeat('0', 64), 'linked', now())$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version,
                                    model_id, outcome, decided_at)
                                VALUES ('series', '{}', 'rule', 'r', '1', 'm', 'linked', now())$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, outcome, decided_at)
                                VALUES ('series', '{}', 'manual', 'linked', now())$q$, '23514');
END $$;

-- 12. Operating and segment MICs --------------------------------------------------------------

DO $$
BEGIN
    -- An operating MIC names no operating MIC; a segment must name an operating one. (The rows
    -- are dated in 2000 so that only the rule under test can refuse them.)
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, known, resolution_id)
                                VALUES (301, 'OPRT', 303, 'x', '[2000-01-01,2000-01-02)', 1)$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, known, resolution_id)
                                VALUES (302, 'SGMT', 304, 'x', '[2000-01-01,2000-01-02)', 2)$q$, '23503');
END $$;

ROLLBACK;
