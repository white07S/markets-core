-- As-of queries over the worked rows, and the guards, as tests. Run after sql/reference_data.sql
-- and sql/reference_data_examples.sql:
--
--   psql -v ON_ERROR_STOP=1 -f sql/tests/reference_data_test.sql
--
-- Each block raises an error when an assertion fails. Everything runs in one transaction that
-- is rolled back, so the tests leave the database as they found it.

BEGIN;
SET LOCAL plpgsql.check_asserts = on;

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

-- A new decision made now, citing one source record; returns its id.
CREATE FUNCTION pg_temp.decide(p_method text, p_outcome text DEFAULT 'linked', p_evidence bigint DEFAULT 1084,
                               p_supersedes bigint DEFAULT NULL, p_held text DEFAULT NULL) RETURNS bigint
LANGUAGE plpgsql AS $$
DECLARE id bigint;
BEGIN
    INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, model_id,
                                program_version, input_sha256, raw_output, decided_by, outcome,
                                held_because, supersedes, decided_at)
    VALUES ('series', '{"test":true}', p_method,
            CASE WHEN p_method = 'rule' THEN 'test-rule' END, CASE WHEN p_method = 'rule' THEN '1' END,
            CASE WHEN p_method = 'model' THEN 'test-model' END, CASE WHEN p_method = 'model' THEN 'v1' END,
            CASE WHEN p_method = 'model' THEN repeat('0', 64) END, CASE WHEN p_method = 'model' THEN '{}' END,
            CASE WHEN p_method = 'manual' THEN 'tester@example.org' END,
            p_outcome, p_held, p_supersedes, now())
    RETURNING resolution_id INTO id;
    INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (id, p_evidence);
    RETURN id;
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
                                VALUES ('ticker', 'ZZCX', 405, 56)$q$, 'RD007');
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
        SELECT resolution_id, known FROM ref.venue_detail        UNION ALL
        SELECT resolution_id, known FROM ref.listing_period      UNION ALL
        SELECT resolution_id, known FROM ref.identifier          UNION ALL
        SELECT resolution_id, known FROM ref.series_link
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

-- Review finding 1: a merge is never a model's --------------------------------------------------

DO $$
DECLARE model_id bigint := pg_temp.decide('model'); manual_id bigint := pg_temp.decide('manual');
BEGIN
    -- 201 and 204 hold different ISINs; a model may not declare one a duplicate of the other.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, resolution_id)
                                       VALUES (204, 201, 'duplicate', '2025-07-01', %s)$q$, model_id), 'RD005');
    -- Nor merge two entities by succession.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.entity_relationship (entity_id, kind, related_entity_id, resolution_id)
                                       VALUES (110, 'succeeded_by', 109, %s)$q$, model_id), 'RD005');
    -- A person may.
    INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, resolution_id)
    VALUES (207, 206, 'duplicate', '2025-07-01', manual_id);
END $$;

-- Review finding 2: a series link agrees with the feed's ISIN and MIC ------------------------------

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule');
BEGIN
    -- Series 501 (ISIN of 201, ZXAB, EUR) to instrument 204 and its USD line on ZXBB.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (501, 204, 406, '[2025-06-02,)', %s)$q$, rule_id), 'RD006');
    -- Series 502 (ZXBB) to 201's line on ZXAB: right instrument, wrong venue.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (502, 201, 401, '[2016-11-07,)', %s)$q$, rule_id), 'RD006');
    -- An off-venue series (XOFF) with a listing.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (503, 201, 401, '[2012-06-18,)', %s)$q$, rule_id), 'RD006');
    -- A series on a venue without its listing.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (502, 201, NULL, '[2016-11-07,)', %s)$q$, rule_id), 'RD006');
END $$;

-- Review finding 3: a link covers only days its listing was admitted ---------------------------

DO $$
DECLARE rule_id bigint := pg_temp.decide('rule');
BEGIN
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-05-01', now()) WHERE series_id = 504),
        'listing 405 opened on 2025-06-02: no link in May';
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2025-06-01', now()) WHERE series_id = 504);
    ASSERT (SELECT listing_id FROM ref.series_as_of('2025-06-02', now()) WHERE series_id = 504) = 405;
    -- The delisted line: its last day, the day after, and what was believed before the end was known.
    ASSERT (SELECT listing_id FROM ref.series_as_of('2024-03-28', now()) WHERE series_id = 505) = 403;
    ASSERT NOT EXISTS (SELECT 1 FROM ref.series_as_of('2024-03-29', now()) WHERE series_id = 505);
    ASSERT (SELECT resolution_id FROM ref.series_as_of('2024-06-01', '2024-04-01') WHERE series_id = 505) = 77;
    -- Links reaching outside the listing's period are refused.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (502, 201, 402, '(,)', %s)$q$, rule_id), 'RD006');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (505, 202, 403, '[2024-03-20,2024-04-05)', %s)$q$, rule_id), 'RD006');
END $$;

-- Review finding 4: a ticker's scope is its operating MIC, one ticker per listing --------------

DO $$
BEGIN
    -- ZZCV under the segment MIC ZXBB, while 405 holds it under the operating MIC ZXBA.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXBB', 'ZZCV', 406, '[2025-06-02,)', 57)$q$, 'RD007');
    -- Under an unrelated operating MIC.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXAA', 'ZZQQ', 406, '[2025-06-02,)', 57)$q$, 'RD007');
    -- The same ticker on a second line under the right scope.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXBA', 'ZZCV', 406, '[2025-06-02,)', 57)$q$, '23P01');
    -- A second ticker on one listing at the same time.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
                                VALUES ('ticker', 'ZXBA', 'ZZCX', 405, '[2025-06-02,)', 56)$q$, '23P01');
    -- So the listing query gives one row per listing.
    ASSERT (SELECT count(*) = count(DISTINCT listing_id) FROM ref.listings_as_of('2025-07-01', now()));
END $$;

-- Review finding 5: blank identifiers never key a series -----------------------------------------

DO $$
BEGIN
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series (feed, isin, mic, currency, notation)
                                VALUES ('venue-b-trades', '   ', 'ZXBB', 'GBX', 'MONE')$q$, '23514');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series (feed, isin, mic, currency, notation)
                                       VALUES ('venue-b-trades', %L, 'ZXBB', 'GBX', 'MONE')$q$, E'\t'), '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series (feed, isin, mic, currency, notation)
                                VALUES ('venue-b-trades', 'QZ8301145068', ' ', 'GBX', 'MONE')$q$, '23514');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.identifier (scheme, value, listing_id, resolution_id)
                                VALUES ('openfigi.figi', '   ', 405, 56)$q$, '23514');
END $$;

-- Review finding 6: history cannot be rewritten or left without evidence --------------------------

DO $$
DECLARE before jsonb := ref.why(75); open_id bigint; d bigint;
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
    -- Evidence retrieved after the decision, and a decision earlier than the one it supersedes.
    ASSERT pg_temp.fails_with(ARRAY[
        $q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
           VALUES ('series', '{}', 'rule', 'r', '1', 'linked', '2025-07-01 00:00Z')$q$,
        $q$INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
           VALUES (currval(pg_get_serial_sequence('ref.resolution', 'resolution_id')), 1084)$q$], 'RD002');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, supersedes, decided_at)
                                VALUES ('series', '{}', 'rule', 'r', '1', 'linked', 76, '2025-07-01 00:00Z')$q$, 'RD002');
    -- Facts: known starts at the decision, never unbounded or elsewhere.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, valid, known, resolution_id)
                                VALUES (112, 'x', '[2030-01-01,)', '(,)', 28)$q$, 'RD002');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.entity_detail (entity_id, legal_name, valid, known, resolution_id)
                                VALUES (112, 'x', '[2030-01-01,)', '[2024-01-01 00:00Z,)', 28)$q$, 'RD002');
    -- A fact is never deleted, and its only update closes an open known range.
    ASSERT pg_temp.fails_with($q$DELETE FROM ref.series_link WHERE series_id = 501$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.series_link SET listing_id = 402 WHERE series_id = 501$q$, 'RD001');
    ASSERT pg_temp.fails_with($q$UPDATE ref.listing_period SET known = tstzrange(lower(known), NULL)
                                 WHERE listing_id = 403 AND NOT upper_inf(known)$q$, 'RD001');
    UPDATE ref.entity_detail SET known = tstzrange(lower(known), now()) WHERE entity_id = 112 AND upper_inf(known);
    ASSERT NOT EXISTS (SELECT 1 FROM ref.entity_detail WHERE entity_id = 112 AND known @> now());
    -- A decision without evidence fails at commit (checked here at once).
    ASSERT pg_temp.fails_with(ARRAY[
        $q$INSERT INTO ref.resolution (subject_kind, subject, method, rule_name, rule_version, outcome, decided_at)
           VALUES ('series', '{}', 'rule', 'r', '1', 'linked', now())$q$,
        'SET CONSTRAINTS ALL IMMEDIATE'], 'RD003');
    SET CONSTRAINTS ALL DEFERRED;
END $$;

-- Review finding 7: a model never resolves what the feed or a rule contradicts -------------------

DO $$
DECLARE model_id bigint := pg_temp.decide('model'); manual_id bigint := pg_temp.decide('manual');
        rule_id bigint := pg_temp.decide('rule'); perc_id bigint; bare_id bigint;
BEGIN
    -- Superseding the held contradiction (75) with a model's link: refused.
    ASSERT pg_temp.fails_with($q$SELECT pg_temp.decide('model', 'linked', 1084, 75)$q$, 'RD005');
    -- A GBP series onto a GBX or USD line: not by a model, not by a person; by a rule only.
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (504, 204, 406, '[2025-06-02,)', %s)$q$, model_id), 'RD005');
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (504, 204, 406, '[2025-06-02,)', %s)$q$, manual_id), 'RD005');
    -- A notation that does not fit the instrument (PERC on a share class): the same.
    INSERT INTO ref.series (feed, isin, mic, currency, notation)
    VALUES ('venue-b-trades', 'QZ8301145068', 'ZXBB', 'GBX', 'PERC') RETURNING series_id INTO perc_id;
    ASSERT pg_temp.fails_with(format($q$INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
                                       VALUES (%s, 204, 405, '[2025-06-02,)', %s)$q$, perc_id, model_id), 'RD005');
    INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
    VALUES (perc_id, 204, 405, '[2025-06-02,)', rule_id);
    -- A feed with no currency field contradicts nothing: a model may choose the line.
    INSERT INTO ref.series (feed, isin, mic, currency, notation)
    VALUES ('venue-b-quotes', 'QZ8301145068', 'ZXBB', NULL, 'MONE') RETURNING series_id INTO bare_id;
    INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, resolution_id)
    VALUES (bare_id, 204, 405, '[2025-06-02,)', model_id);
END $$;

-- Review finding 8: every overlap guard refuses an overlap -------------------------------------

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
    -- And the series key is unique.
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series (feed, isin, mic, currency, notation)
                                VALUES ('venue-a-trades', 'QZ4417020139', 'ZXAB', 'EUR', 'MONE')$q$, '23505');
    ASSERT pg_temp.fails_with($q$INSERT INTO ref.series (feed, isin, mic, currency, notation)
                                VALUES ('apa-trades', 'QZ4417020139', 'XOFF', 'EUR', 'MONE')$q$, '23505');
END $$;

ROLLBACK;
