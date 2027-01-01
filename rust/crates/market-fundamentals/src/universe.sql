-- Turns the rows of `incoming` (one per symbol, temporary) into companies, instruments and
-- listings, in the caller's transaction, each new link with its decision and evidence. What is
-- there already is kept: a symbol whose ticker a listing holds on that market is that listing,
-- and a CIK that a company holds is that company. `evidence` has the source records.

CREATE TEMP TABLE new_company ON COMMIT DROP AS
SELECT cik, min(company) AS name,
       nextval(pg_get_serial_sequence('ref.legal_entity', 'entity_id')) AS entity_id,
       nextval(pg_get_serial_sequence('ref.resolution', 'resolution_id')) AS resolution_id
  FROM incoming i
 WHERE cik IS NOT NULL
   AND NOT EXISTS (SELECT FROM ref.identifier d WHERE d.scheme = 'cik' AND d.scope = '' AND d.value = i.cik AND upper_inf(d.known))
 GROUP BY cik;

INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, reason)
SELECT resolution_id, 'entity', jsonb_build_object('cik', cik), 'rule', 'sec-registrant', '1', 'linked',
       'no company held the CIK: a new one, named as the SEC names it'
  FROM new_company;
INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
SELECT resolution_id, (SELECT source_record_id FROM evidence WHERE source = 'sec-edgar') FROM new_company;
INSERT INTO ref.legal_entity (entity_id) SELECT entity_id FROM new_company;
INSERT INTO ref.entity_detail (entity_id, legal_name, resolution_id) SELECT entity_id, name, resolution_id FROM new_company;
INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id) SELECT 'cik', cik, entity_id, resolution_id FROM new_company;

-- The operating MIC scopes a ticker; a segment's comes from its details.
CREATE TEMP TABLE market ON COMMIT DROP AS
SELECT v.venue_id, v.mic, coalesce(o.mic, v.mic) AS operating_mic
  FROM ref.venue v
  LEFT JOIN ref.venue_detail d ON d.venue_id = v.venue_id AND upper_inf(d.known) AND current_date <@ d.valid
  LEFT JOIN ref.venue o ON o.venue_id = d.operating_venue_id;

CREATE TEMP TABLE line ON COMMIT DROP AS
SELECT i.symbol, m.venue_id, m.operating_mic, held.listing_id IS NULL AS is_new,
       coalesce(l.instrument_id, nextval(pg_get_serial_sequence('ref.instrument', 'instrument_id'))) AS instrument_id,
       coalesce(held.listing_id, nextval(pg_get_serial_sequence('ref.listing', 'listing_id'))) AS listing_id,
       nextval(pg_get_serial_sequence('ref.resolution', 'resolution_id')) AS resolution_id,
       nextval(pg_get_serial_sequence('ref.resolution', 'resolution_id')) AS issuer_resolution_id
  FROM incoming i
  JOIN market m ON m.mic = i.mic
  LEFT JOIN ref.identifier held ON held.scheme = 'ticker' AND held.scope = m.operating_mic AND held.value = i.symbol
        AND upper_inf(held.known) AND $observed$::date <@ held.valid
  LEFT JOIN ref.listing l ON l.listing_id = held.listing_id;

INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, reason)
SELECT resolution_id, 'listing', jsonb_build_object('source', 'nasdaq-screener', 'symbol', symbol, 'mic', operating_mic),
       'rule', 'screener-symbol', '1', 'linked', 'no listing held the ticker on this market: a new security and its line'
  FROM line WHERE is_new;
INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
SELECT resolution_id, (SELECT source_record_id FROM evidence WHERE source = 'nasdaq-screener') FROM line WHERE is_new;
INSERT INTO ref.instrument (instrument_id, class)
SELECT instrument_id, i.class FROM line JOIN incoming i USING (symbol) WHERE is_new;
INSERT INTO ref.instrument_detail (instrument_id, name, resolution_id)
SELECT instrument_id, i.name, resolution_id FROM line JOIN incoming i USING (symbol) WHERE is_new;
INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id)
SELECT listing_id, instrument_id, venue_id, i.currency, resolution_id FROM line JOIN incoming i USING (symbol) WHERE is_new;
-- Listed on the day observed; since when is not in the source, so it is not claimed.
INSERT INTO ref.listing_period (listing_id, valid, resolution_id)
SELECT listing_id, daterange($observed$::date, NULL), resolution_id FROM line WHERE is_new;
INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
SELECT 'ticker', operating_mic, symbol, listing_id, daterange($observed$::date, NULL), resolution_id FROM line WHERE is_new;

-- The issuer, where the SEC maps the symbol to a company and the security has none yet.
CREATE TEMP TABLE issued ON COMMIT DROP AS
SELECT l.instrument_id, l.issuer_resolution_id AS resolution_id, d.entity_id, l.symbol, i.cik
  FROM line l JOIN incoming i USING (symbol)
  JOIN ref.identifier d ON d.scheme = 'cik' AND d.scope = '' AND d.value = i.cik AND upper_inf(d.known)
 WHERE NOT EXISTS (SELECT FROM ref.instrument_party p
                    WHERE p.instrument_id = l.instrument_id AND p.role = 'issuer' AND upper_inf(p.known));
INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, reason)
SELECT resolution_id, 'party', jsonb_build_object('symbol', symbol, 'cik', cik, 'role', 'issuer'), 'rule', 'sec-ticker-issuer', '1',
       'linked', 'the SEC''s ticker map gives the symbol to this registrant'
  FROM issued;
INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
SELECT resolution_id, source_record_id FROM issued CROSS JOIN evidence;
INSERT INTO ref.instrument_party (instrument_id, role, entity_id, resolution_id)
SELECT instrument_id, 'issuer', entity_id, resolution_id FROM issued;

UPDATE fundamentals.universe_member m
   SET last_seen = greatest(m.last_seen, $observed$::date), name = i.name, kind = i.kind, country_name = i.country_name,
       sector = i.sector, industry = i.industry, ipo_year = i.ipo_year
  FROM line l JOIN incoming i USING (symbol)
 WHERE m.universe = $universe$ AND m.symbol = l.symbol AND m.listing_id = l.listing_id;
INSERT INTO fundamentals.universe_member
    (universe, symbol, listing_id, name, kind, country_name, sector, industry, ipo_year, first_seen, last_seen)
SELECT $universe$, l.symbol, l.listing_id, i.name, i.kind, i.country_name, i.sector, i.industry, i.ipo_year,
       $observed$::date, $observed$::date
  FROM line l JOIN incoming i USING (symbol)
 WHERE NOT EXISTS (SELECT FROM fundamentals.universe_member m
                    WHERE m.universe = $universe$ AND m.symbol = l.symbol AND m.listing_id = l.listing_id);

INSERT INTO fundamentals.reporter (source, source_key, entity_id)
SELECT DISTINCT 'sec-edgar', i.cik, d.entity_id
  FROM incoming i JOIN ref.identifier d ON d.scheme = 'cik' AND d.scope = '' AND d.value = i.cik AND upper_inf(d.known)
ON CONFLICT (source, source_key) DO NOTHING;
