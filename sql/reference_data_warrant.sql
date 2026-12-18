-- The extension procedure of docs/REFERENCE_DATA.md, section 11, worked: adding warrants.
-- Load after sql/reference_data_examples.sql. Every value is invented like the examples'; the
-- LEI and the ISIN were checked the same way, on 2026-12-18.
--
-- What a new family needs, and what this file adds:
--   1. a class:                     ref.instrument_class 'warrant';
--   2. the price notations it fits: ref.notation_class ('MONE', 'warrant');
--   3. its terms:                   a warrant has an option's terms (call or put, strike,
--                                   expiry, exercise style, settlement; the ratio is its
--                                   multiplier and deliverable), so ref.terms_class
--                                   ('option_terms', 'warrant'); no new table;
--   4. roles:                       none new; the issuing bank is the `issuer`;
--   5. identity:                    an ISIN names one warrant whatever market lists it, so two
--                                   records with the same ISIN are one instrument, as for a
--                                   share class; without an ISIN, the issuer, the underlying and
--                                   every option term must agree: put or call, exercise style,
--                                   strike and its currency, expiry, ratio (multiplier and
--                                   deliverable) and settlement. ref.warrants_with_terms, below,
--                                   is that rule (section 11).
-- Everything else is reused: the instrument, its details and parties, identifiers, the listing
-- and its ticker, the underlying as an instrument_relationship, and the resolution record. No
-- existing row changes, so every existing id and query result stays as it was (tested in
-- python/tests/test_reference_data.py).
--
-- The story: on 2026-03-10 Example Bank AG issues a call warrant on Brightwater. Its final terms
-- name the underlying only as "Brightwater Holdings N.V. ordinary shares", with no ISIN. Brightwater
-- has two share classes, so the rule holds the underlying as ambiguous; a model chooses class A
-- from the strike and the share prices, and its link is published as a model's.

BEGIN;

-- Its decisions are dated in 2026, before this file is loaded: a declared backfill, as for the
-- examples.
INSERT INTO ref.backfill (reason, declared_by)
VALUES ('the worked extension: warrants, dated from 2026-03-10', 'sql/reference_data_warrant.sql');

INSERT INTO ref.instrument_class (class, description) VALUES
    ('warrant', 'A warrant: a securitised option issued by one issuer, with an option''s terms.')
ON CONFLICT (class) DO NOTHING;
INSERT INTO ref.notation_class (notation, class) VALUES ('MONE', 'warrant') ON CONFLICT DO NOTHING;
INSERT INTO ref.terms_class (terms, class) VALUES ('option_terms', 'warrant') ON CONFLICT DO NOTHING;

INSERT INTO ref.source_record (source_record_id, source, record_key, retrieved_at, content) VALUES
    (1191, 'gleif', 'ZZZZ00XBANK6E8G1J309', '2026-03-10 06:00Z', '{"legal_name":"Example Bank AG","jurisdiction":"DE","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1192, 'nna', 'QZ61804001W2', '2026-03-10 06:30Z', '{"isin":"QZ61804001W2","issuer_lei":"ZZZZ00XBANK6E8G1J309","description":"CALL WTS BRIGHTWATER 50 EUR 2027"}'),
    (1193, 'issuer-docs', 'example-bank/final-terms/QZ61804001W2.pdf', '2026-03-10 07:00Z', '{"isin":"QZ61804001W2","type":"call","style":"american","strike":"50.00","currency":"EUR","ratio":"0.1","expiry":"2027-12-17","settlement":"cash","underlying":"Brightwater Holdings N.V. ordinary shares","first_trading_day":"2026-03-12"}'),
    (1195, 'venue-a', 'closing-prices:2026-03-09', '2026-03-10 06:45Z', '{"date":"2026-03-09","currency":"EUR","QZ51203311A9":"49.80","QZ51203312B5":"12.10"}'),
    (1194, 'venue-a', 'line:500021', '2026-03-10 07:00Z', '{"line":"500021","isin":"QZ61804001W2","mic":"ZXAB","currency":"EUR","ticker":"ZZBWW","admitted":"2026-03-12","last_trading_day":"2027-12-17"}');

INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version,
                            model_id, program_version, input_sha256, raw_output,
                            outcome, held_because, confidence, reason, supersedes, decided_at) VALUES
    (191, 'entity', '{"lei":"ZZZZ00XBANK6E8G1J309"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL,
         'linked', NULL, NULL, 'no entity held this LEI: new entity', NULL, '2026-03-10 07:55Z'),
    (192, 'instrument', '{"isin":"QZ61804001W2"}', 'rule', 'nna-isin-load', '1', NULL, NULL, NULL, NULL,
         'linked', NULL, NULL, 'no instrument held this ISIN: new instrument of class warrant; issuer by LEI', NULL, '2026-03-10 08:10Z'),
    (193, 'instrument', '{"isin":"QZ61804001W2","document":"final terms"}', 'rule', 'final-terms-load', '1', NULL, NULL, NULL, NULL,
         'linked', NULL, NULL, 'ISIN held by instrument 231: option terms from its final terms', NULL, '2026-03-10 08:12Z'),
    (194, 'underlying', '{"instrument_id":231,"underlying":"Brightwater Holdings N.V. ordinary shares"}', 'rule', 'underlying-by-issuer', '1', NULL, NULL, NULL, NULL,
         'held', 'ambiguous', NULL, 'no ISIN named; the issuer has two share classes, and nothing speaks against either', NULL, '2026-03-10 08:15Z'),
    (195, 'underlying', '{"instrument_id":231,"underlying":"Brightwater Holdings N.V. ordinary shares"}', 'model', NULL, NULL,
         'example-matcher-2026-01', 'underlying-picker v1', 'b3a1f0c2d4e5968778a9b0c1d2e3f405162738495a6b7c8d9e0f1a2b3c4d5e6f',
         '{"instrument_id":211,"confidence":0.86,"why":"strike 50 EUR is near class A''s price; class B trades near 12 EUR and is restricted voting"}',
         'linked', NULL, 0.860, 'ambiguous for the rule; nothing contradicts either class', 194, '2026-03-10 09:00Z'),
    (196, 'listing', '{"venue_line":"500021","mic":"ZXAB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL,
         'linked', NULL, NULL, 'ISIN held by instrument 231; no listing held this line: new listing', NULL, '2026-03-10 08:20Z');

INSERT INTO ref.resolution_evidence (resolution_id, source_record_id, role) VALUES
    (191, 1191, 'input'), (192, 1192, 'input'), (192, 1191, 'support'), (193, 1193, 'input'),
    (194, 1193, 'input'), (194, 1131, 'support'), (194, 1132, 'support'),
    (195, 1193, 'input'), (195, 1131, 'support'), (195, 1132, 'support'), (195, 1195, 'support'),
    (196, 1194, 'input');

INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES
    (193, 192), (194, 131), (194, 132), (195, 131), (195, 132), (195, 192);

INSERT INTO ref.resolution_alternative (resolution_id, ordinal, candidate_kind, candidate_id, score, rejected_because) VALUES
    (194, 1, 'instrument', 211, NULL, 'one of two share classes of the named issuer'),
    (194, 2, 'instrument', 212, NULL, 'one of two share classes of the named issuer'),
    (195, 1, 'instrument', 212, 0.140, 'class B trades near 12 EUR, far from a 50 EUR strike');

INSERT INTO ref.legal_entity (entity_id, created_at) VALUES (129, '2026-03-10 07:55Z');
INSERT INTO ref.entity_detail (entity_id, legal_name, jurisdiction, entity_status, known, resolution_id) VALUES
    (129, 'Example Bank AG', 'DE', 'active', '[2026-03-10 07:55Z,)', 191);

INSERT INTO ref.instrument (instrument_id, class, created_at) VALUES (231, 'warrant', '2026-03-10 08:10Z');
INSERT INTO ref.instrument_detail (instrument_id, name, valid, known, resolution_id) VALUES
    (231, 'Example Bank call warrant on Brightwater, 50 EUR, December 2027', '[2026-03-12,2027-12-18)', '[2026-03-10 08:10Z,)', 192);
INSERT INTO ref.instrument_party (instrument_id, role, entity_id, valid, known, resolution_id) VALUES
    (231, 'issuer', 129, '[2026-03-12,)', '[2026-03-10 08:10Z,)', 192);
INSERT INTO ref.option_terms (instrument_id, put_call, exercise_style, strike, strike_currency, expiry, multiplier,
                              deliverable_units, settlement, valid, known, resolution_id) VALUES
    (231, 'call', 'american', 50, 'EUR', '2027-12-17', 0.1, 0.1, 'cash', '[2026-03-12,2027-12-18)', '[2026-03-10 08:12Z,)', 193);
INSERT INTO ref.instrument_relationship (instrument_id, kind, related_id, valid, known, resolution_id) VALUES
    (231, 'has_underlying', 211, '[2026-03-12,2027-12-18)', '[2026-03-10 09:00Z,)', 195);

INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, created_at, resolution_id) VALUES
    (421, 231, 302, 'EUR', '2026-03-10 08:20Z', 196);
INSERT INTO ref.listing_period (listing_id, valid, end_reason, known, resolution_id) VALUES
    (421, '[2026-03-12,2027-12-18)', 'matured', '[2026-03-10 08:20Z,)', 196);

INSERT INTO ref.identifier (scheme, scope, value, entity_id, instrument_id, listing_id, valid, known, resolution_id) VALUES
    ('lei', '', 'ZZZZ00XBANK6E8G1J309', 129, NULL, NULL, '(,)', '[2026-03-10 07:55Z,)', 191),
    ('isin', '', 'QZ61804001W2', NULL, 231, NULL, '(,)', '[2026-03-10 08:10Z,)', 192),
    ('venue_line', 'ZXAA', '500021', NULL, NULL, 421, '[2026-03-12,2027-12-18)', '[2026-03-10 08:20Z,)', 196),
    ('ticker', 'ZXAA', 'ZZBWW', NULL, NULL, 421, '[2026-03-12,2027-12-18)', '[2026-03-10 08:20Z,)', 196);

-- The identity rule of a warrant without an ISIN: the warrants of issuer p_issuer_id on
-- underlying p_underlying_id whose option terms, every column, equal p_terms on on_date.
CREATE OR REPLACE FUNCTION ref.warrants_with_terms(p_issuer_id bigint, p_underlying_id bigint, p_terms jsonb,
                                                   on_date date, known_at timestamptz)
RETURNS TABLE (instrument_id bigint)
LANGUAGE sql STABLE AS $$
    SELECT t.instrument_id
    FROM ref.option_terms t
    JOIN ref.instrument i ON i.instrument_id = t.instrument_id AND i.class = 'warrant'
    WHERE t.valid @> on_date AND t.known @> known_at
      AND ref.option_terms_key(t) = jsonb_strip_nulls(p_terms)
      AND EXISTS (SELECT 1 FROM ref.instrument_party p
                   WHERE p.instrument_id = t.instrument_id AND p.role = 'issuer' AND p.entity_id = p_issuer_id
                     AND p.valid @> on_date AND p.known @> known_at)
      AND EXISTS (SELECT 1 FROM ref.instrument_relationship r
                   WHERE r.instrument_id = t.instrument_id AND r.kind = 'has_underlying'
                     AND r.related_id = p_underlying_id AND r.valid @> on_date AND r.known @> known_at)
$$;

DO $$
BEGIN
    PERFORM setval(pg_get_serial_sequence('ref.source_record', 'source_record_id'), max(source_record_id)) FROM ref.source_record;
    PERFORM setval(pg_get_serial_sequence('ref.resolution', 'resolution_id'), max(resolution_id)) FROM ref.resolution;
    PERFORM setval(pg_get_serial_sequence('ref.legal_entity', 'entity_id'), max(entity_id)) FROM ref.legal_entity;
    PERFORM setval(pg_get_serial_sequence('ref.instrument', 'instrument_id'), max(instrument_id)) FROM ref.instrument;
    PERFORM setval(pg_get_serial_sequence('ref.listing', 'listing_id'), max(listing_id)) FROM ref.listing;
END
$$;

COMMIT;
