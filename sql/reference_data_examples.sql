-- Worked rows for docs/REFERENCE_DATA.md, section "Worked examples". Load once into an empty
-- `ref` schema, after sql/reference_data.sql. sql/tests/reference_data_test.sql reads them.
--
-- Every company, LEI, ISIN, CIK, FIGI, ticker and trading-line id here is invented, and so is
-- every venue except XOFF (below), which is real. What was checked, on 2026-12-18:
--   ISINs start QZ, an ISO 3166 user-assigned code that is never a country, so no numbering
--   agency allocates it; check digits correct (ISO 6166). OpenFIGI's mapping API knows none.
--   LEIs start ZZZZ; check digits correct (ISO 17442). GLEIF's API has no record for any of
--   them, nor any LEI starting ZZZZ; that is not a reservation, only the state on that day.
--   CIKs are 00999900nn, above the numbers EDGAR has allocated; EDGAR's submissions API has
--   none of them. The range is not reserved either.
--   MICs ZXAA, ZXAB, ZXBA and ZXBB are not in the ISO 10383 list. XOFF is real: ISO 10383's
--   own code for off-exchange trades in listed instruments, copied from the published list.
--   FIGIs start ZZG; OpenFIGI's mapping API knows neither.
--   Tickers (ZZAM, ZZAL, ZZCV, ZZCG, ZZCU) and trading-line ids were not checked against every
--   venue in the world and may exist somewhere; a ticker means something only under its
--   operating MIC, and these are scoped to the invented MICs above.
--
-- The story, in the order the database learned it:
--   2023-01-09  venues, entities, instruments and listings loaded from their sources.
--   2023-05-02  Aldermoor Industries N.V. renamed Aldermoor Holdings N.V. (effective 2023-05-01).
--   2023-06-01  OpenFIGI names Aldermoor's shares (what the prototype does today).
--   2023-06-12  a model links an EDGAR filer (CIK) to Aldermoor; a look-alike is rejected.
--   2024-01-10  a model links another filer, ALDERMOOR CAPITAL LLC, to Aldermoor Capital Ltd;
--               a person overrides it on 2024-01-15: a different, Delaware company.
--   2024-02-05  two unrelated filers named Harbour Lane Trading Ltd, neither with an LEI.
--   2024-02-06  a model proposes they are one; the CIKs conflict, so it is held, and a person
--               rejects it on 2024-02-08.
--   2024-03-28  a feed row for Corvid Mining's line; linked by a rule.
--   2024-04-03  Corvid Mining's shares delisted (last day 2024-03-28) and succeeded by Corvid
--               Mining Group's new shares (merger by amalgamation); the ticker ZZCV is freed,
--               and the series on the old line is re-decided to end with it.
--   2024-09-20  an unlisted bond with two co-issuers.
--   2025-05-20  Carver Digital plc listed from 2025-06-02 on venue B in GBX and USD; it takes
--               the ticker ZZCV.
--   2025-06-30  feed rows: Aldermoor on venue A, on venue B, and off-venue (XOFF).
--   2025-07-02  a feed row for Carver in "GBP". No line is in GBP: the rule holds it as a
--               contradiction; on 2025-07-03 a model proposes the USD line, but a model cannot
--               settle a currency mismatch, so its decision is held too; on 2025-07-10 a rule
--               (the venue's published reporting convention) links it to the GBX line.

BEGIN;

-- Sources --------------------------------------------------------------------------------------

INSERT INTO ref.source (source, kind, name, url) VALUES
    ('iso10383',  'registry', 'ISO 10383 Market Identifier Codes', 'https://www.iso20022.org/market-identifier-codes'),
    ('gleif',     'registry', 'GLEIF Golden Copy',                 'https://www.gleif.org/en/lei-data/gleif-golden-copy/download-the-golden-copy/'),
    ('sec-edgar', 'registry', 'SEC EDGAR submissions',             'https://www.sec.gov/search-filings/edgar-search-assistance/accessing-edgar-data'),
    ('nna',       'registry', 'A national numbering agency (ISIN allocation)', 'https://anna-web.org/'),
    ('openfigi',  'vendor',   'OpenFIGI mapping API',              'https://www.openfigi.com/api'),
    ('venue-a',   'venue',    'Example Exchange A reference data', 'https://venue-a.example.com/reference'),
    ('venue-b',   'venue',    'Example Exchange B reference data and notices', 'https://venue-b.example.com/reference'),
    ('issuer-docs', 'issuer', 'Offering documents published by issuers', NULL),
    ('feed.venue-a-trades', 'feed', 'Post-trade feed of venue A', NULL),
    ('feed.venue-b-trades', 'feed', 'Post-trade feed of venue B', NULL),
    ('feed.apa-trades',     'feed', 'Post-trade feed of an approved publication arrangement', NULL);

-- Source records: what was retrieved, and when ------------------------------------------------

INSERT INTO ref.source_record (source_record_id, source, record_key, retrieved_at, content) VALUES
    (1001, 'iso10383', 'ZXAA', '2023-01-09 07:50Z', '{"mic":"ZXAA","operating_mic":"ZXAA","type":"OPRT","name":"EXAMPLE EXCHANGE A","lei":"ZZZZ00XCHA0A1B2C3D75","category":"RMKT","country":"NL","status":"ACTIVE","created":"20100301"}'),
    (1002, 'iso10383', 'ZXAB', '2023-01-09 07:50Z', '{"mic":"ZXAB","operating_mic":"ZXAA","type":"SGMT","name":"EXAMPLE EXCHANGE A - MAIN MARKET","category":"RMKT","country":"NL","status":"ACTIVE","created":"20100301"}'),
    (1003, 'iso10383', 'ZXBA', '2023-01-09 07:50Z', '{"mic":"ZXBA","operating_mic":"ZXBA","type":"OPRT","name":"EXAMPLE EXCHANGE B","lei":"ZZZZ00XCHB0E4F5G6H68","category":"RMKT","country":"GB","status":"ACTIVE","created":"20080512"}'),
    (1004, 'iso10383', 'ZXBB', '2023-01-09 07:50Z', '{"mic":"ZXBB","operating_mic":"ZXBA","type":"SGMT","name":"EXAMPLE EXCHANGE B - MAIN BOARD","category":"RMKT","country":"GB","status":"ACTIVE","created":"20080512"}'),
    (1005, 'iso10383', 'XOFF', '2023-01-09 07:50Z', '{"mic":"XOFF","operating_mic":"XOFF","type":"OPRT","name":"OFF-EXCHANGE TRANSACTIONS - LISTED INSTRUMENTS","category":"NSPD","country":"ZZ","status":"ACTIVE","created":"20151026"}'),

    (1011, 'gleif', 'ZZZZ00ALDRMR4H7Q2K28', '2023-01-09 06:00Z', '{"legal_name":"Aldermoor Industries N.V.","jurisdiction":"NL","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1012, 'gleif', 'ZZZZ00XCHA0A1B2C3D75', '2023-01-09 06:00Z', '{"legal_name":"Example Exchange A N.V.","jurisdiction":"NL","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1013, 'gleif', 'ZZZZ00XCHB0E4F5G6H68', '2023-01-09 06:00Z', '{"legal_name":"Example Exchange B plc","jurisdiction":"GB","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1014, 'gleif', 'ZZZZ00CRVDM9T3W1PL96', '2023-01-09 06:00Z', '{"legal_name":"Corvid Mining plc","jurisdiction":"GB","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1015, 'gleif', 'ZZZZ00ALDCAP3V5X7Z16', '2023-01-09 06:00Z', '{"legal_name":"Aldermoor Capital Ltd","jurisdiction":"GB","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1016, 'gleif', 'ZZZZ00ALDRMR4H7Q2K28', '2023-05-02 06:00Z', '{"legal_name":"Aldermoor Holdings N.V.","other_names":["Aldermoor Industries N.V."],"jurisdiction":"NL","entity_status":"ACTIVE","registration_status":"ISSUED","last_update":"2023-05-01"}'),
    (1017, 'gleif', 'ZZZZ00CRVDG6N8Q2RX59', '2024-03-01 06:00Z', '{"legal_name":"Corvid Mining Group plc","jurisdiction":"GB","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1018, 'gleif', 'ZZZZ00KSTRLF2M4P6V69', '2024-09-20 06:00Z', '{"legal_name":"Kestrel Finance B.V.","jurisdiction":"NL","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1019, 'gleif', 'ZZZZ00KSTRLG8R1T3Y27', '2024-09-20 06:00Z', '{"legal_name":"Kestrel Group SE","jurisdiction":"DE","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1020, 'gleif', 'ZZZZ00CARVD5J7K9ZS31', '2025-05-20 06:00Z', '{"legal_name":"Carver Digital plc","jurisdiction":"GB","entity_status":"ACTIVE","registration_status":"ISSUED"}'),
    (1021, 'gleif', 'RR:ZZZZ00CRVDM9T3W1PL96>ZZZZ00CRVDG6N8Q2RX59', '2024-04-10 06:00Z', '{"start":"ZZZZ00CRVDM9T3W1PL96","end":"ZZZZ00CRVDG6N8Q2RX59","type":"IS_DIRECTLY_CONSOLIDATED_BY","period_start":"2024-04-02"}'),

    (1031, 'sec-edgar', 'CIK0099990001', '2023-06-12 14:00Z', '{"cik":"0099990001","name":"ALDERMOOR HOLDINGS N.V.","formerNames":[{"name":"ALDERMOOR INDUSTRIES N.V.","to":"2023-05-01"}],"stateOfIncorporation":"P7","addresses":{"business":{"city":"ROTTERDAM","country":"NETHERLANDS"}}}'),
    (1032, 'sec-edgar', 'CIK0099990002', '2024-02-05 10:00Z', '{"cik":"0099990002","name":"HARBOUR LANE TRADING LTD","stateOfIncorporation":"X0","addresses":{"business":{"city":"LEEDS","country":"UNITED KINGDOM"}}}'),
    (1034, 'sec-edgar', 'CIK0099990004', '2024-01-10 09:00Z', '{"cik":"0099990004","name":"ALDERMOOR CAPITAL LLC","stateOfIncorporation":"DE","addresses":{"business":{"city":"WILMINGTON","country":"UNITED STATES"}}}'),
    (1033, 'sec-edgar', 'CIK0099990003', '2024-02-05 10:00Z', '{"cik":"0099990003","name":"HARBOUR LANE TRADING LTD","stateOfIncorporation":"E9","addresses":{"business":{"city":"GEORGE TOWN","country":"CAYMAN ISLANDS"}}}'),

    (1041, 'nna', 'QZ4417020139', '2023-01-09 06:30Z', '{"isin":"QZ4417020139","cfi":"ESVUFR","issuer_lei":"ZZZZ00ALDRMR4H7Q2K28","description":"ORD SHS"}'),
    (1042, 'nna', 'QZ6629051745', '2023-01-09 06:30Z', '{"isin":"QZ6629051745","cfi":"ESVUFR","issuer_lei":"ZZZZ00CRVDM9T3W1PL96","description":"ORD SHS"}'),
    (1043, 'nna', 'QZ6629051828', '2024-03-01 06:30Z', '{"isin":"QZ6629051828","cfi":"ESVUFR","issuer_lei":"ZZZZ00CRVDG6N8Q2RX59","description":"ORD SHS","first_dealing":"2024-04-02"}'),
    (1044, 'nna', 'CA:QZ6629051745>QZ6629051828', '2024-04-03 06:30Z', '{"event":"merger by amalgamation","old_isin":"QZ6629051745","new_isin":"QZ6629051828","effective":"2024-04-02","old_isin_status":"inactive"}'),
    (1045, 'nna', 'QZ27K0319550', '2024-09-20 06:30Z', '{"isin":"QZ27K0319550","cfi":"DBFTFB","issuer_lei":["ZZZZ00KSTRLF2M4P6V69","ZZZZ00KSTRLG8R1T3Y27"],"description":"4.25% NOTES 2031","issue_date":"2024-09-16","maturity":"2031-09-16"}'),
    (1046, 'nna', 'QZ8301145068', '2025-05-20 06:30Z', '{"isin":"QZ8301145068","cfi":"ESVUFR","issuer_lei":"ZZZZ00CARVD5J7K9ZS31","description":"ORD SHS"}'),

    (1051, 'openfigi', 'ID_ISIN:QZ4417020139', '2023-06-01 09:00Z', '{"isin":"QZ4417020139","name":"ALDERMOOR HOLDINGS NV","ticker":"ZZAM","exchCode":"XA","securityType2":"Common Stock","marketSector":"Equity","figi":"ZZG000ALDM17","shareClassFIGI":"ZZG001ALDM05"}'),

    (1061, 'venue-a', 'line:100234', '2023-01-09 07:00Z', '{"line":"100234","isin":"QZ4417020139","mic":"ZXAB","currency":"EUR","ticker":"ZZAM","admitted":"2012-06-18"}'),
    (1062, 'venue-b', 'line:L00417', '2023-01-09 07:00Z', '{"line":"L00417","isin":"QZ4417020139","mic":"ZXBB","currency":"GBX","ticker":"ZZAL","admitted":"2016-11-07"}'),
    (1063, 'venue-b', 'line:L00122', '2023-01-09 07:00Z', '{"line":"L00122","isin":"QZ6629051745","mic":"ZXBB","currency":"GBX","ticker":"ZZCV","admitted":"2015-03-02"}'),
    (1064, 'venue-b', 'line:L00122', '2024-04-03 07:00Z', '{"line":"L00122","isin":"QZ6629051745","mic":"ZXBB","currency":"GBX","ticker":"ZZCV","admitted":"2015-03-02","last_trading_day":"2024-03-28","reason":"scheme of arrangement"}'),
    (1065, 'venue-b', 'line:L00988', '2024-04-02 07:00Z', '{"line":"L00988","isin":"QZ6629051828","mic":"ZXBB","currency":"GBX","ticker":"ZZCG","admitted":"2024-04-02"}'),
    (1066, 'venue-b', 'line:L01377', '2025-05-20 07:00Z', '{"line":"L01377","isin":"QZ8301145068","mic":"ZXBB","currency":"GBX","ticker":"ZZCV","admitted":"2025-06-02"}'),
    (1067, 'venue-b', 'line:L01378', '2025-05-20 07:00Z', '{"line":"L01378","isin":"QZ8301145068","mic":"ZXBB","currency":"USD","ticker":"ZZCU","admitted":"2025-06-02"}'),
    (1068, 'venue-b', 'notice:2025-06-02/currency-reporting', '2025-07-10 14:30Z', '{"text":"Trades on GBX lines are reported in post-trade files with currency GBP and prices in pounds."}'),

    (1071, 'issuer-docs', 'harbour-lane-gb/loan-notes-2027.pdf', '2024-02-05 11:00Z', '{"issuer":"Harbour Lane Trading Ltd","jurisdiction":"GB","title":"6% loan notes 2027","isin":null}'),
    (1072, 'issuer-docs', 'harbour-lane-ky/loan-notes-2027.pdf', '2024-02-05 11:00Z', '{"issuer":"Harbour Lane Trading Ltd","jurisdiction":"KY","title":"6% loan notes 2027","isin":null}'),

    (1081, 'feed.venue-a-trades', '2025-06-30/0931.csv#17', '2025-06-30 09:47Z', '{"isin":"QZ4417020139","mic":"ZXAB","currency":"EUR","notation":"MONE","price":"23.415"}'),
    (1082, 'feed.venue-b-trades', '2025-06-30/0931.csv#4',  '2025-06-30 09:47Z', '{"isin":"QZ4417020139","mic":"ZXBB","currency":"GBX","notation":"MONE","price":"1987.5"}'),
    (1083, 'feed.apa-trades',     '2025-06-30/1402.csv#88', '2025-06-30 14:18Z', '{"isin":"QZ4417020139","mic":"XOFF","currency":"EUR","notation":"MONE","price":"23.40"}'),
    (1085, 'feed.venue-b-trades', '2024-03-28/1003.csv#9',  '2024-03-28 09:47Z', '{"isin":"QZ6629051745","mic":"ZXBB","currency":"GBX","notation":"MONE","price":"412.0"}'),
    (1084, 'feed.venue-b-trades', '2025-07-02/0912.csv#1-240', '2025-07-02 09:28Z', '{"isin":"QZ8301145068","mic":"ZXBB","currency":"GBP","notation":"MONE","price_range":["1.405","1.431"],"rows":240}');

-- Decisions ------------------------------------------------------------------------------------
-- Rule decisions name the rule and its version; model decisions carry the model, the program
-- version, a hash of the input and the raw output; manual decisions name who decided.

INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version,
                            model_id, program_version, input_sha256, raw_output, decided_by,
                            outcome, confidence, reason, supersedes, decided_at, held_because) VALUES
    -- Venues from the MIC list.
    (1,  'venue', '{"mic":"ZXAA"}', 'rule', 'iso10383-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, NULL, NULL, '2023-01-09 08:00Z', NULL),
    (2,  'venue', '{"mic":"ZXAB"}', 'rule', 'iso10383-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, NULL, NULL, '2023-01-09 08:00Z', NULL),
    (3,  'venue', '{"mic":"ZXBA"}', 'rule', 'iso10383-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, NULL, NULL, '2023-01-09 08:00Z', NULL),
    (4,  'venue', '{"mic":"ZXBB"}', 'rule', 'iso10383-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, NULL, NULL, '2023-01-09 08:00Z', NULL),
    (5,  'venue', '{"mic":"XOFF"}', 'rule', 'iso10383-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, NULL, NULL, '2023-01-09 08:00Z', NULL),

    -- Entities from GLEIF: one decision per Level 1 record, binding the LEI and the details.
    (11, 'entity', '{"lei":"ZZZZ00ALDRMR4H7Q2K28"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2023-01-09 07:55Z', NULL),
    (12, 'entity', '{"lei":"ZZZZ00XCHA0A1B2C3D75"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2023-01-09 07:55Z', NULL),
    (13, 'entity', '{"lei":"ZZZZ00XCHB0E4F5G6H68"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2023-01-09 07:55Z', NULL),
    (14, 'entity', '{"lei":"ZZZZ00CRVDM9T3W1PL96"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2023-01-09 07:55Z', NULL),
    (15, 'entity', '{"lei":"ZZZZ00ALDCAP3V5X7Z16"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2023-01-09 07:55Z', NULL),
    (16, 'entity', '{"lei":"ZZZZ00ALDRMR4H7Q2K28"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'legal name changed; previous name kept as of before 2023-05-01', 11, '2023-05-02 07:55Z', NULL),
    (17, 'entity', '{"lei":"ZZZZ00CRVDG6N8Q2RX59"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2024-03-01 07:55Z', NULL),
    (18, 'entity', '{"lei":"ZZZZ00KSTRLF2M4P6V69"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2024-09-20 07:55Z', NULL),
    (19, 'entity', '{"lei":"ZZZZ00KSTRLG8R1T3Y27"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2024-09-20 07:55Z', NULL),
    (20, 'entity', '{"lei":"ZZZZ00CARVD5J7K9ZS31"}', 'rule', 'gleif-level1-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this LEI: new entity', NULL, '2025-05-20 07:55Z', NULL),
    (21, 'relationship', '{"lei":"ZZZZ00CRVDM9T3W1PL96","related_lei":"ZZZZ00CRVDG6N8Q2RX59","type":"IS_DIRECTLY_CONSOLIDATED_BY"}', 'rule', 'gleif-level2-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'both LEIs held by entities', NULL, '2024-04-10 07:55Z', NULL),

    -- EDGAR. A filer record carries no LEI, so tying a CIK to a GLEIF entity is a judgement.
    (22, 'identifier', '{"cik":"0099990001"}', 'model', NULL, NULL, 'example-matcher-2026-01', 'cik-lei-match v3',
         '85740f41235acf244a78c5d1103f4c7b729d18edfda72e5ee0a994968513ce76',
         '{"entity_id":101,"confidence":0.93,"why":"legal name and former name match; Dutch N.V.; business address in the Netherlands"}',
         NULL, 'linked', 0.930, 'no conflicting identifier: entity 101 had no CIK', NULL, '2023-06-12 14:05Z', NULL),
    (23, 'entity', '{"cik":"0099990002"}', 'rule', 'edgar-new-filer', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this CIK and the record names no LEI: new entity', NULL, '2024-02-05 10:05Z', NULL),
    (24, 'entity', '{"cik":"0099990003"}', 'rule', 'edgar-new-filer', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no entity held this CIK and the record names no LEI: new entity', NULL, '2024-02-05 10:05Z', NULL),
    (25, 'same_entity', '{"entity_ids":[109,110]}', 'model', NULL, NULL, 'example-matcher-2026-01', 'same-entity v2',
         '746bf76deb67c060ccdaceeab2a0201b428396049393feeb374e9f49e65bc48a',
         '{"same":true,"confidence":0.88,"why":"identical legal name"}',
         NULL, 'held', 0.880, 'held: the two entities hold different CIKs; a model may not join records with conflicting identifiers', NULL, '2024-02-06 03:00Z', 'contradiction'),
    (26, 'same_entity', '{"entity_ids":[109,110]}', 'manual', NULL, NULL, NULL, NULL, NULL, NULL, 'reviewer@example.org',
         'rejected', NULL, 'different jurisdictions (GB and KY), different CIKs, different addresses: two unrelated filers', 25, '2024-02-08 11:20Z', NULL),

    -- Instruments from numbering-agency records: the ISIN, and the issuer by its LEI.
    (31, 'instrument', '{"isin":"QZ4417020139"}', 'rule', 'nna-isin-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no instrument held this ISIN: new instrument; issuer by LEI', NULL, '2023-01-09 08:10Z', NULL),
    (32, 'instrument', '{"isin":"QZ6629051745"}', 'rule', 'nna-isin-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no instrument held this ISIN: new instrument; issuer by LEI', NULL, '2023-01-09 08:10Z', NULL),
    (33, 'instrument', '{"isin":"QZ6629051828"}', 'rule', 'nna-isin-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no instrument held this ISIN: new instrument; issuer by LEI', NULL, '2024-03-01 08:10Z', NULL),
    (34, 'instrument', '{"isin":"QZ27K0319550"}', 'rule', 'nna-isin-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no instrument held this ISIN: new instrument; two issuers by LEI', NULL, '2024-09-20 08:10Z', NULL),
    (35, 'instrument', '{"isin":"QZ8301145068"}', 'rule', 'nna-isin-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no instrument held this ISIN: new instrument; issuer by LEI', NULL, '2025-05-20 08:10Z', NULL),
    (36, 'succession', '{"old_isin":"QZ6629051745","new_isin":"QZ6629051828"}', 'rule', 'nna-corporate-action', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'merger by amalgamation: new ISIN for the new company''s equity; 202''s life ends', 32, '2024-04-03 08:10Z', NULL),
    (37, 'instrument', '{"isin":"QZ4417020139","source":"openfigi"}', 'rule', 'openfigi-isin-name', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 201: name and share-class FIGI attached', NULL, '2023-06-01 09:05Z', NULL),
    (38, 'instrument', '{"document":"harbour-lane-gb/loan-notes-2027.pdf"}', 'rule', 'offering-document-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no ISIN: new instrument, never matched by name', NULL, '2024-02-05 11:10Z', NULL),
    (39, 'instrument', '{"document":"harbour-lane-ky/loan-notes-2027.pdf"}', 'rule', 'offering-document-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'no ISIN: new instrument, never matched by name', NULL, '2024-02-05 11:10Z', NULL),

    -- Listings from venue reference data: instrument by ISIN, venue by MIC.
    (51, 'listing', '{"venue_line":"100234","mic":"ZXAB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 201; no listing held this line: new listing', NULL, '2023-01-09 08:20Z', NULL),
    (52, 'listing', '{"venue_line":"L00417","mic":"ZXBB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 201; no listing held this line: new listing', NULL, '2023-01-09 08:20Z', NULL),
    (53, 'listing', '{"venue_line":"L00122","mic":"ZXBB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 202; no listing held this line: new listing', NULL, '2023-01-09 08:20Z', NULL),
    (54, 'listing', '{"venue_line":"L00122","mic":"ZXBB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'line ended: last trading day 2024-03-28; ticker freed', 53, '2024-04-03 08:20Z', NULL),
    (55, 'listing', '{"venue_line":"L00988","mic":"ZXBB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 203; no listing held this line: new listing', NULL, '2024-04-02 08:20Z', NULL),
    (56, 'listing', '{"venue_line":"L01377","mic":"ZXBB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 204; no listing held this line: new listing', NULL, '2025-05-20 08:20Z', NULL),
    (57, 'listing', '{"venue_line":"L01378","mic":"ZXBB"}', 'rule', 'venue-line-load', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'ISIN held by instrument 204; no listing held this line: new listing', NULL, '2025-05-20 08:20Z', NULL),

    -- Series: a feed's key (feed, ISIN, MIC, currency, notation) to a listing and instrument.
    (71, 'series', '{"feed":"venue-a-trades","isin":"QZ4417020139","mic":"ZXAB","currency":"EUR","notation":"MONE"}', 'rule', 'series-by-isin-mic-currency', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'exactly one listing of the ISIN''s instrument on ZXAB in EUR', NULL, '2025-06-30 09:48Z', NULL),
    (72, 'series', '{"feed":"venue-b-trades","isin":"QZ4417020139","mic":"ZXBB","currency":"GBX","notation":"MONE"}', 'rule', 'series-by-isin-mic-currency', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'exactly one listing of the ISIN''s instrument on ZXBB in GBX', NULL, '2025-06-30 09:48Z', NULL),
    (73, 'series', '{"feed":"apa-trades","isin":"QZ4417020139","mic":"XOFF","currency":"EUR","notation":"MONE"}', 'rule', 'series-off-venue', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'MIC XOFF: an off-venue report; instrument only, no listing', NULL, '2025-06-30 14:19Z', NULL),
    (74, 'series', '{"feed":"venue-b-trades","isin":"QZ8301145068","mic":"ZXBB","currency":"GBP","notation":"MONE"}', 'rule', 'series-by-isin-mic-currency', '1', NULL, NULL, NULL, NULL, NULL, 'held', NULL, 'no listing of the instrument on ZXBB in GBP; two lines in other currencies', NULL, '2025-07-02 09:29Z', 'contradiction'),
    (75, 'series', '{"feed":"venue-b-trades","isin":"QZ8301145068","mic":"ZXBB","currency":"GBP","notation":"MONE"}', 'model', NULL, NULL, 'example-matcher-2026-01', 'line-picker v1',
         '3c2d476bf859932e0befaed4c4ef3eda451f8ffc2be2c8e102aab25e4e10074e',
         '{"listing_id":406,"confidence":0.62,"why":"prices near 1.42 are in major units, so not the pence (GBX) line"}',
         NULL, 'held', 0.620, 'held: the proposal contradicts the feed''s currency, which only a rule can settle', 74, '2025-07-03 12:00Z', 'contradiction'),
    (76, 'series', '{"feed":"venue-b-trades","isin":"QZ8301145068","mic":"ZXBB","currency":"GBP","notation":"MONE"}', 'rule', 'feed-currency-convention', '1', NULL, NULL, NULL, NULL, NULL,
         'linked', NULL, 'venue B''s published convention: trades on its GBX lines are reported as GBP in pounds; so GBP on ZXBB is the GBX line', 75, '2025-07-10 15:00Z', NULL),
    -- Venue B's published convention, recorded as a fact that rule 76 relies on.
    (79, 'series', '{"feed":"venue-b-trades","field":"currency","reported":"GBP"}', 'rule', 'venue-notice-load', '1', NULL, NULL, NULL, NULL, NULL,
         'linked', NULL, 'the venue''s notice: GBX lines are reported as GBP in pounds', NULL, '2025-07-10 14:45Z', NULL),
    -- The delisted line: a rule links the series on 2024-03-28, then bounds the link when the
    -- delisting is learned.
    (77, 'series', '{"feed":"venue-b-trades","isin":"QZ6629051745","mic":"ZXBB","currency":"GBX","notation":"MONE"}', 'rule', 'series-by-isin-mic-currency', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'exactly one listing of the ISIN''s instrument on ZXBB in GBX', NULL, '2024-03-28 09:48Z', NULL),
    (78, 'series', '{"feed":"venue-b-trades","isin":"QZ6629051745","mic":"ZXBB","currency":"GBX","notation":"MONE"}', 'rule', 'series-by-isin-mic-currency', '1', NULL, NULL, NULL, NULL, NULL, 'linked', NULL, 'the listing ended on 2024-03-28: the link ends with it, decided with the listing''s correction', 77, '2024-04-03 08:20Z', NULL),
    -- A model's link overridden by a person: ALDERMOOR CAPITAL LLC is not Aldermoor Capital Ltd.
    (27, 'identifier', '{"cik":"0099990004"}', 'model', NULL, NULL, 'example-matcher-2026-01', 'cik-lei-match v3',
         '72b103c2d06798589db3a14fe650a07932966c659683e9e835d40cbf4e9d300f',
         '{"entity_id":111,"confidence":0.81,"why":"same name apart from the legal form"}',
         NULL, 'linked', 0.810, 'no conflicting identifier: entity 111 had no CIK', NULL, '2024-01-10 09:30Z', NULL),
    (28, 'identifier', '{"cik":"0099990004"}', 'manual', NULL, NULL, NULL, NULL, NULL, NULL, 'reviewer@example.org',
         'linked', NULL, 'override: the filer is a Delaware LLC, entity 111 an English company; a new entity holds the CIK', 27, '2024-01-15 11:00Z', NULL);

INSERT INTO ref.resolution_evidence (resolution_id, source_record_id, role) VALUES
    (1, 1001, 'input'), (1, 1012, 'support'), (2, 1002, 'input'), (3, 1003, 'input'), (3, 1013, 'support'),
    (4, 1004, 'input'), (5, 1005, 'input'),
    (11, 1011, 'input'), (12, 1012, 'input'), (13, 1013, 'input'), (14, 1014, 'input'), (15, 1015, 'input'),
    (16, 1016, 'input'), (17, 1017, 'input'), (18, 1018, 'input'), (19, 1019, 'input'), (20, 1020, 'input'),
    (21, 1021, 'input'),
    (22, 1031, 'input'), (22, 1016, 'support'), (22, 1015, 'support'),
    (23, 1032, 'input'), (24, 1033, 'input'),
    (25, 1032, 'input'), (25, 1033, 'conflict'),
    (26, 1032, 'input'), (26, 1033, 'input'),
    (31, 1041, 'input'), (31, 1011, 'support'), (32, 1042, 'input'), (32, 1014, 'support'),
    (33, 1043, 'input'), (33, 1017, 'support'), (34, 1045, 'input'), (34, 1018, 'support'), (34, 1019, 'support'),
    (35, 1046, 'input'), (35, 1020, 'support'), (36, 1044, 'input'), (37, 1051, 'input'),
    (38, 1071, 'input'), (39, 1072, 'input'),
    (51, 1061, 'input'), (52, 1062, 'input'), (53, 1063, 'input'), (54, 1064, 'input'), (55, 1065, 'input'),
    (56, 1066, 'input'), (57, 1067, 'input'),
    (71, 1081, 'input'), (71, 1061, 'support'), (72, 1082, 'input'), (72, 1062, 'support'), (73, 1083, 'input'),
    (74, 1084, 'input'), (74, 1066, 'support'), (74, 1067, 'support'),
    (75, 1084, 'input'), (75, 1066, 'support'), (75, 1067, 'support'),
    (76, 1084, 'input'), (76, 1068, 'support'), (76, 1066, 'support'), (76, 1067, 'support'),
    (77, 1085, 'input'), (77, 1063, 'support'), (78, 1085, 'input'), (78, 1064, 'support'),
    (79, 1068, 'input'),
    (27, 1034, 'input'), (27, 1015, 'support'), (28, 1034, 'input'), (28, 1015, 'support');

-- What each series decision derives from: the ISIN's assignment, the listing and its periods,
-- and the feed convention it applies. None of these is a model's, so all publish as rules.
INSERT INTO ref.resolution_basis (resolution_id, basis_id) VALUES
    (71, 31), (71, 51), (72, 31), (72, 52), (73, 31),
    (76, 35), (76, 56), (76, 79),
    (77, 32), (77, 53), (78, 32), (78, 53), (78, 54);

INSERT INTO ref.resolution_alternative (resolution_id, ordinal, candidate_kind, candidate_id, score, rejected_because) VALUES
    (22, 1, 'legal_entity', 111, 0.410, 'Aldermoor Capital Ltd: English company, no former name matching the filer''s'),
    (25, 1, 'legal_entity', 110, NULL,  'kept apart: entity 110 holds CIK 0099990003, entity 109 holds CIK 0099990002'),
    (74, 1, 'listing', 405, NULL, 'quote currency GBX, not GBP'),
    (74, 2, 'listing', 406, NULL, 'quote currency USD, not GBP'),
    (75, 1, 'listing', 405, 0.380, 'prices near 1.42 look like major units, not pence'),
    (76, 1, 'listing', 406, NULL, 'the convention maps GBP to GBX lines only; the USD line traded near 1.80'),
    (28, 1, 'legal_entity', 111, NULL, 'Aldermoor Capital Ltd is an English company; the filer is incorporated in Delaware');

-- Entities -------------------------------------------------------------------------------------

INSERT INTO ref.legal_entity (entity_id, created_at) VALUES
    (101, '2023-01-09 07:55Z'), (102, '2023-01-09 07:55Z'), (103, '2023-01-09 07:55Z'),
    (104, '2023-01-09 07:55Z'), (111, '2023-01-09 07:55Z'), (105, '2024-03-01 07:55Z'),
    (107, '2024-09-20 07:55Z'), (108, '2024-09-20 07:55Z'), (106, '2025-05-20 07:55Z'),
    (109, '2024-02-05 10:05Z'), (110, '2024-02-05 10:05Z'), (112, '2024-01-15 11:00Z');

INSERT INTO ref.entity_detail (entity_id, legal_name, jurisdiction, entity_status, valid, known, resolution_id) VALUES
    -- The rename: first believed as one name for all time; on 2023-05-02 that belief is closed
    -- and replaced by two periods, the old name before 2023-05-01 and the new one from then.
    (101, 'Aldermoor Industries N.V.', 'NL', 'active', '(,)',           '[2023-01-09 07:55Z, 2023-05-02 07:55Z)', 11),
    (101, 'Aldermoor Industries N.V.', 'NL', 'active', '(,2023-05-01)', '[2023-05-02 07:55Z,)', 16),
    (101, 'Aldermoor Holdings N.V.',   'NL', 'active', '[2023-05-01,)', '[2023-05-02 07:55Z,)', 16),
    (102, 'Example Exchange A N.V.',   'NL', 'active', '(,)', '[2023-01-09 07:55Z,)', 12),
    (103, 'Example Exchange B plc',    'GB', 'active', '(,)', '[2023-01-09 07:55Z,)', 13),
    (104, 'Corvid Mining plc',         'GB', 'active', '(,)', '[2023-01-09 07:55Z,)', 14),
    (111, 'Aldermoor Capital Ltd',     'GB', 'active', '(,)', '[2023-01-09 07:55Z,)', 15),
    (105, 'Corvid Mining Group plc',   'GB', 'active', '(,)', '[2024-03-01 07:55Z,)', 17),
    (107, 'Kestrel Finance B.V.',      'NL', 'active', '(,)', '[2024-09-20 07:55Z,)', 18),
    (108, 'Kestrel Group SE',          'DE', 'active', '(,)', '[2024-09-20 07:55Z,)', 19),
    (106, 'Carver Digital plc',        'GB', 'active', '(,)', '[2025-05-20 07:55Z,)', 20),
    (109, 'Harbour Lane Trading Ltd',  'GB', NULL,     '(,)', '[2024-02-05 10:05Z,)', 23),
    (110, 'Harbour Lane Trading Ltd',  'KY', NULL,     '(,)', '[2024-02-05 10:05Z,)', 24),
    (112, 'Aldermoor Capital LLC',     'US-DE', NULL,  '(,)', '[2024-01-15 11:00Z,)', 28);

INSERT INTO ref.entity_relationship (entity_id, kind, related_entity_id, valid, known, resolution_id) VALUES
    (104, 'directly_consolidated_by', 105, '[2024-04-02,)', '[2024-04-10 07:55Z,)', 21);

-- Venues ---------------------------------------------------------------------------------------

INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES
    (301, 'ZXAA', 'OPRT'), (302, 'ZXAB', 'SGMT'), (303, 'ZXBA', 'OPRT'), (304, 'ZXBB', 'SGMT'),
    (305, 'XOFF', 'OPRT');

INSERT INTO ref.venue_detail (venue_id, mic_type, operating_venue_id, name, country, market_category,
                              operator_entity_id, valid, known, resolution_id) VALUES
    (301, 'OPRT', NULL, 'Example Exchange A',                    'NL', 'RMKT', 102,  '[2010-03-01,)', '[2023-01-09 08:00Z,)', 1),
    (302, 'SGMT', 301,  'Example Exchange A - Main Market',      'NL', 'RMKT', NULL, '[2010-03-01,)', '[2023-01-09 08:00Z,)', 2),
    (303, 'OPRT', NULL, 'Example Exchange B',                    'GB', 'RMKT', 103,  '[2008-05-12,)', '[2023-01-09 08:00Z,)', 3),
    (304, 'SGMT', 303,  'Example Exchange B - Main Board',       'GB', 'RMKT', NULL, '[2008-05-12,)', '[2023-01-09 08:00Z,)', 4),
    (305, 'OPRT', NULL, 'Off-exchange transactions - listed instruments', 'ZZ', 'NSPD', NULL, '[2015-10-26,)', '[2023-01-09 08:00Z,)', 5);

-- Instruments ----------------------------------------------------------------------------------

INSERT INTO ref.instrument (instrument_id, class, created_at) VALUES
    (201, 'share_class', '2023-01-09 08:10Z'), (202, 'share_class', '2023-01-09 08:10Z'),
    (203, 'share_class', '2024-03-01 08:10Z'), (204, 'share_class', '2025-05-20 08:10Z'),
    (205, 'debt',        '2024-09-20 08:10Z'),
    (206, 'debt',        '2024-02-05 11:10Z'), (207, 'debt', '2024-02-05 11:10Z');

INSERT INTO ref.instrument_detail (instrument_id, name, valid, known, resolution_id) VALUES
    -- 201's name comes from OpenFIGI (decision 37), the way the prototype names ISINs today.
    (201, 'ALDERMOOR HOLDINGS NV',                       '(,)', '[2023-06-01 09:05Z,)', 37),
    -- 202 ends where its successor starts; that was learned with the corporate action.
    (202, 'Corvid Mining plc ordinary shares',           '(,)',           '[2023-01-09 08:10Z, 2024-04-03 08:10Z)', 32),
    (202, 'Corvid Mining plc ordinary shares',           '(,2024-04-02)', '[2024-04-03 08:10Z,)', 36),
    (203, 'Corvid Mining Group plc ordinary shares',     '[2024-04-02,)', '[2024-03-01 08:10Z,)', 33),
    (204, 'Carver Digital plc ordinary shares',          '(,)', '[2025-05-20 08:10Z,)', 35),
    (205, 'Kestrel 4.25% notes 2031',                    '[2024-09-16,2031-09-16)', '[2024-09-20 08:10Z,)', 34),
    (206, 'Harbour Lane Trading Ltd 6% loan notes 2027', '(,)', '[2024-02-05 11:10Z,)', 38),
    (207, 'Harbour Lane Trading Ltd 6% loan notes 2027', '(,)', '[2024-02-05 11:10Z,)', 39);

INSERT INTO ref.instrument_party (instrument_id, role, entity_id, valid, known, resolution_id) VALUES
    (201, 'issuer', 101, '(,)', '[2023-01-09 08:10Z,)', 31),
    (202, 'issuer', 104, '(,)', '[2023-01-09 08:10Z,)', 32),
    (203, 'issuer', 105, '(,)', '[2024-03-01 08:10Z,)', 33),
    (204, 'issuer', 106, '(,)', '[2025-05-20 08:10Z,)', 35),
    -- Co-issuers: two issuer rows over the same period.
    (205, 'issuer', 107, '[2024-09-16,)', '[2024-09-20 08:10Z,)', 34),
    (205, 'issuer', 108, '[2024-09-16,)', '[2024-09-20 08:10Z,)', 34),
    (206, 'issuer', 109, '(,)', '[2024-02-05 11:10Z,)', 38),
    (207, 'issuer', 110, '(,)', '[2024-02-05 11:10Z,)', 39);

INSERT INTO ref.instrument_succession (predecessor_id, successor_id, kind, effective_on, known, resolution_id) VALUES
    (202, 203, 'merger_by_amalgamation', '2024-04-02', '[2024-04-03 08:10Z,)', 36);

-- Listings -------------------------------------------------------------------------------------

INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, created_at, resolution_id) VALUES
    -- One share class (201) on two venues.
    (401, 201, 302, 'EUR', '2023-01-09 08:20Z', 51),
    (402, 201, 304, 'GBX', '2023-01-09 08:20Z', 52),
    -- The ticker ZZCV: Corvid Mining (202) until 2024-03-28, then Carver Digital (204).
    (403, 202, 304, 'GBX', '2023-01-09 08:20Z', 53),
    (404, 203, 304, 'GBX', '2024-04-02 08:20Z', 55),
    -- Two currency lines of one instrument on one venue.
    (405, 204, 304, 'GBX', '2025-05-20 08:20Z', 56),
    (406, 204, 304, 'USD', '2025-05-20 08:20Z', 57);
    -- The Kestrel notes (205) have no listing.

INSERT INTO ref.listing_period (listing_id, valid, end_reason, known, resolution_id) VALUES
    (401, '[2012-06-18,)', NULL, '[2023-01-09 08:20Z,)', 51),
    (402, '[2016-11-07,)', NULL, '[2023-01-09 08:20Z,)', 52),
    -- Believed open-ended until the venue's record of 2024-04-03, then closed at the last day.
    (403, '[2015-03-02,)',           NULL,     '[2023-01-09 08:20Z, 2024-04-03 08:20Z)', 53),
    (403, '[2015-03-02,2024-03-29)', 'merged', '[2024-04-03 08:20Z,)', 54),
    (404, '[2024-04-02,)', NULL, '[2024-04-02 08:20Z,)', 55),
    (405, '[2025-06-02,)', NULL, '[2025-05-20 08:20Z,)', 56),
    (406, '[2025-06-02,)', NULL, '[2025-05-20 08:20Z,)', 57);

-- Identifiers, each at its own level -----------------------------------------------------------

INSERT INTO ref.identifier (scheme, scope, value, entity_id, instrument_id, listing_id, valid, known, resolution_id) VALUES
    -- Entities: LEIs from GLEIF.
    ('lei', '', 'ZZZZ00ALDRMR4H7Q2K28', 101, NULL, NULL, '(,)', '[2023-01-09 07:55Z,)', 11),
    ('lei', '', 'ZZZZ00XCHA0A1B2C3D75', 102, NULL, NULL, '(,)', '[2023-01-09 07:55Z,)', 12),
    ('lei', '', 'ZZZZ00XCHB0E4F5G6H68', 103, NULL, NULL, '(,)', '[2023-01-09 07:55Z,)', 13),
    ('lei', '', 'ZZZZ00CRVDM9T3W1PL96', 104, NULL, NULL, '(,)', '[2023-01-09 07:55Z,)', 14),
    ('lei', '', 'ZZZZ00ALDCAP3V5X7Z16', 111, NULL, NULL, '(,)', '[2023-01-09 07:55Z,)', 15),
    ('lei', '', 'ZZZZ00CRVDG6N8Q2RX59', 105, NULL, NULL, '(,)', '[2024-03-01 07:55Z,)', 17),
    ('lei', '', 'ZZZZ00KSTRLF2M4P6V69', 107, NULL, NULL, '(,)', '[2024-09-20 07:55Z,)', 18),
    ('lei', '', 'ZZZZ00KSTRLG8R1T3Y27', 108, NULL, NULL, '(,)', '[2024-09-20 07:55Z,)', 19),
    ('lei', '', 'ZZZZ00CARVD5J7K9ZS31', 106, NULL, NULL, '(,)', '[2025-05-20 07:55Z,)', 20),
    -- Entities: CIKs. A European company (101) is an SEC filer too; 109 and 110 have no LEI.
    ('cik', '', '0099990001', 101, NULL, NULL, '(,)', '[2023-06-12 14:05Z,)', 22),
    ('cik', '', '0099990002', 109, NULL, NULL, '(,)', '[2024-02-05 10:05Z,)', 23),
    ('cik', '', '0099990003', 110, NULL, NULL, '(,)', '[2024-02-05 10:05Z,)', 24),
    -- The model's link of CIK 0099990004 to 111, closed when the person overrode it.
    ('cik', '', '0099990004', 111, NULL, NULL, '(,)', '[2024-01-10 09:30Z, 2024-01-15 11:00Z)', 27),
    ('cik', '', '0099990004', 112, NULL, NULL, '(,)', '[2024-01-15 11:00Z,)', 28),
    -- Instruments: ISINs. 206 and 207 have none.
    ('isin', '', 'QZ4417020139', NULL, 201, NULL, '(,)', '[2023-01-09 08:10Z,)', 31),
    ('isin', '', 'QZ6629051745', NULL, 202, NULL, '(,)', '[2023-01-09 08:10Z,)', 32),
    ('isin', '', 'QZ6629051828', NULL, 203, NULL, '(,)', '[2024-03-01 08:10Z,)', 33),
    ('isin', '', 'QZ27K0319550', NULL, 205, NULL, '(,)', '[2024-09-20 08:10Z,)', 34),
    ('isin', '', 'QZ8301145068', NULL, 204, NULL, '(,)', '[2025-05-20 08:10Z,)', 35),
    -- Vendor identifiers, scoped by provider (the scheme) and by level (the table column).
    ('openfigi.share_class_figi', '', 'ZZG001ALDM05', NULL, 201, NULL, '(,)', '[2023-06-01 09:05Z,)', 37),
    -- Listings: the venue's trading-line ids, scoped by the MIC that assigned them.
    ('venue_line', 'ZXAA', '100234', NULL, NULL, 401, '[2012-06-18,)', '[2023-01-09 08:20Z,)', 51),
    ('venue_line', 'ZXBA', 'L00417', NULL, NULL, 402, '[2016-11-07,)', '[2023-01-09 08:20Z,)', 52),
    ('venue_line', 'ZXBA', 'L00122', NULL, NULL, 403, '[2015-03-02,)', '[2023-01-09 08:20Z,)', 53),
    ('venue_line', 'ZXBA', 'L00988', NULL, NULL, 404, '[2024-04-02,)', '[2024-04-02 08:20Z,)', 55),
    ('venue_line', 'ZXBA', 'L01377', NULL, NULL, 405, '[2025-06-02,)', '[2025-05-20 08:20Z,)', 56),
    ('venue_line', 'ZXBA', 'L01378', NULL, NULL, 406, '[2025-06-02,)', '[2025-05-20 08:20Z,)', 57),
    -- Listings: local tickers, scoped by the operating MIC. ZZCV is reused.
    ('ticker', 'ZXAA', 'ZZAM', NULL, NULL, 401, '[2012-06-18,)', '[2023-01-09 08:20Z,)', 51),
    ('ticker', 'ZXBA', 'ZZAL', NULL, NULL, 402, '[2016-11-07,)', '[2023-01-09 08:20Z,)', 52),
    ('ticker', 'ZXBA', 'ZZCV', NULL, NULL, 403, '[2015-03-02,)',           '[2023-01-09 08:20Z, 2024-04-03 08:20Z)', 53),
    ('ticker', 'ZXBA', 'ZZCV', NULL, NULL, 403, '[2015-03-02,2024-03-29)', '[2024-04-03 08:20Z,)', 54),
    ('ticker', 'ZXBA', 'ZZCG', NULL, NULL, 404, '[2024-04-02,)', '[2024-04-02 08:20Z,)', 55),
    ('ticker', 'ZXBA', 'ZZCV', NULL, NULL, 405, '[2025-06-02,)', '[2025-05-20 08:20Z,)', 56),
    ('ticker', 'ZXBA', 'ZZCU', NULL, NULL, 406, '[2025-06-02,)', '[2025-05-20 08:20Z,)', 57);

-- Feed conventions ------------------------------------------------------------------------------

INSERT INTO ref.feed_convention (feed, field, reported, means, valid, known, resolution_id) VALUES
    ('venue-b-trades', 'currency', 'GBP', 'GBX', '[2025-06-02,)', '[2025-07-10 14:45Z,)', 79);

-- Series and what they resolve to -------------------------------------------------------------

INSERT INTO ref.series (series_id, feed, isin, mic, currency, notation, first_seen_at) VALUES
    (501, 'venue-a-trades', 'QZ4417020139', 'ZXAB', 'EUR', 'MONE', '2025-06-30 09:47Z'),
    (502, 'venue-b-trades', 'QZ4417020139', 'ZXBB', 'GBX', 'MONE', '2025-06-30 09:47Z'),
    (503, 'apa-trades',     'QZ4417020139', 'XOFF', 'EUR', 'MONE', '2025-06-30 14:18Z'),
    (504, 'venue-b-trades', 'QZ8301145068', 'ZXBB', 'GBP', 'MONE', '2025-07-02 09:28Z'),
    (505, 'venue-b-trades', 'QZ6629051745', 'ZXBB', 'GBX', 'MONE', '2024-03-28 09:47Z');

INSERT INTO ref.series_link (series_id, instrument_id, listing_id, valid, known, resolution_id) VALUES
    -- A link to a listing covers at most the listing's period, as known when decided.
    (501, 201, 401,  '[2012-06-18,)', '[2025-06-30 09:48Z,)', 71),
    (502, 201, 402,  '[2016-11-07,)', '[2025-06-30 09:48Z,)', 72),
    (503, 201, NULL, '(,)',           '[2025-06-30 14:19Z,)', 73),
    -- 504: nothing while held (rule, then model); the GBX line from the rule of 2025-07-10.
    (504, 204, 405,  '[2025-06-02,)', '[2025-07-10 15:00Z,)', 76),
    -- 505: open-ended while the line was believed open; bounded once its end was learned.
    (505, 202, 403,  '[2015-03-02,)',           '[2024-03-28 09:48Z, 2024-04-03 08:20Z)', 77),
    (505, 202, 403,  '[2015-03-02,2024-03-29)', '[2024-04-03 08:20Z,)', 78);

DO $$
BEGIN
    PERFORM setval(pg_get_serial_sequence('ref.source_record', 'source_record_id'), max(source_record_id)) FROM ref.source_record;
    PERFORM setval(pg_get_serial_sequence('ref.resolution', 'resolution_id'), max(resolution_id)) FROM ref.resolution;
    PERFORM setval(pg_get_serial_sequence('ref.legal_entity', 'entity_id'), max(entity_id)) FROM ref.legal_entity;
    PERFORM setval(pg_get_serial_sequence('ref.instrument', 'instrument_id'), max(instrument_id)) FROM ref.instrument;
    PERFORM setval(pg_get_serial_sequence('ref.venue', 'venue_id'), max(venue_id)) FROM ref.venue;
    PERFORM setval(pg_get_serial_sequence('ref.listing', 'listing_id'), max(listing_id)) FROM ref.listing;
    PERFORM setval(pg_get_serial_sequence('ref.series', 'series_id'), max(series_id)) FROM ref.series;
END
$$;

COMMIT;
