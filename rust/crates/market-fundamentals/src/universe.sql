-- Turns the rows of `incoming` (one per symbol, temporary) into companies, instruments and
-- listings, in the caller's transaction, each new link with its decision and evidence. What is
-- there already is kept, and ended when it no longer holds; a CIK that a company holds is that
-- company. `evidence` has the source records.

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

-- What each symbol was when last seen: its listing, whether that is still open, and whose it is.
CREATE TEMP TABLE before ON COMMIT DROP AS
SELECT DISTINCT ON (m.symbol) m.symbol, m.last_seen, m.listing_id, l.instrument_id, l.venue_id,
       p.listing_id IS NOT NULL AS is_open, p.valid AS period, p.resolution_id AS decision, c.value AS cik
  FROM fundamentals.universe_member m
  JOIN ref.listing l USING (listing_id)
  LEFT JOIN ref.listing_period p ON p.listing_id = m.listing_id AND upper_inf(p.known) AND upper_inf(p.valid)
  LEFT JOIN ref.instrument_party i ON i.instrument_id = l.instrument_id AND i.role = 'issuer' AND upper_inf(i.known) AND upper_inf(i.valid)
  LEFT JOIN ref.identifier c ON c.entity_id = i.entity_id AND c.scheme = 'cik' AND upper_inf(c.known)
 WHERE m.universe = $universe$
 ORDER BY m.symbol, m.last_seen DESC, p.listing_id IS NOT NULL DESC, m.listing_id DESC;

-- A symbol stays its listing while the market and the company stay. Another market is another
-- listing of the same security; another company is another security. The company is another one
-- only when the SEC names both and they differ.
CREATE TEMP TABLE line ON COMMIT DROP AS
SELECT s.symbol, s.venue_id, s.operating_mic, s.same_company, s.kept,
       CASE WHEN s.kept THEN s.old_listing_id ELSE nextval(pg_get_serial_sequence('ref.listing', 'listing_id')) END AS listing_id,
       NOT s.kept AS is_new,
       CASE WHEN s.same_company THEN s.old_instrument_id ELSE nextval(pg_get_serial_sequence('ref.instrument', 'instrument_id')) END AS instrument_id,
       NOT s.same_company AS is_new_security,
       nextval(pg_get_serial_sequence('ref.resolution', 'resolution_id')) AS resolution_id,
       nextval(pg_get_serial_sequence('ref.resolution', 'resolution_id')) AS issuer_resolution_id
  FROM (SELECT i.symbol, m.venue_id, m.operating_mic, b.listing_id AS old_listing_id, b.instrument_id AS old_instrument_id,
               b.symbol IS NOT NULL AND (b.cik IS NULL OR i.cik IS NULL OR b.cik = i.cik) AS same_company,
               coalesce(b.is_open AND b.venue_id = m.venue_id AND (b.cik IS NULL OR i.cik IS NULL OR b.cik = i.cik), false) AS kept
          FROM incoming i JOIN market m ON m.mic = i.mic LEFT JOIN before b ON b.symbol = i.symbol) s;
DO $check$ BEGIN
    IF (SELECT count(*) FROM line) <> (SELECT count(*) FROM incoming) THEN
        RAISE EXCEPTION 'symbols on a market that is not in the reference data: %',
            (SELECT string_agg(DISTINCT mic, ', ') FROM incoming WHERE mic NOT IN (SELECT mic FROM market));
    END IF;
END $check$;

-- Listings that ended: of a symbol that is another listing now, the day before; and of a symbol
-- not seen for more than a week (a shorter gap may be the source's), the day after it was last seen.
CREATE TEMP TABLE ended ON COMMIT DROP AS
SELECT e.*, nextval(pg_get_serial_sequence('ref.resolution', 'resolution_id')) AS resolution_id
  FROM (SELECT b.symbol, b.listing_id, b.period, b.decision, $observed$::date AS ends,
               CASE WHEN l.same_company THEN 'moved' ELSE 'other' END AS end_reason,
               CASE WHEN l.same_company THEN 'the symbol is listed on another market'
                    ELSE 'the SEC gives the symbol to another registrant' END AS reason
          FROM before b JOIN line l USING (symbol) WHERE b.is_open AND NOT l.kept
        UNION ALL
        SELECT b.symbol, b.listing_id, b.period, b.decision, b.last_seen + 1, NULL, 'the screener no longer has the symbol'
          FROM before b
         WHERE b.is_open AND b.last_seen < $observed$::date - 7 AND NOT EXISTS (SELECT FROM incoming i WHERE i.symbol = b.symbol)) e;
INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, reason, supersedes)
SELECT resolution_id, 'listing', jsonb_build_object('source', 'nasdaq-screener', 'symbol', symbol, 'listing', listing_id, 'ends', ends),
       'rule', 'screener-symbol', '1', 'linked', reason, decision
  FROM ended;
INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) SELECT resolution_id, source_record_id FROM ended CROSS JOIN evidence;
UPDATE ref.listing_period p SET known = tstzrange(lower(p.known), r.decided_at)
  FROM ended e JOIN ref.resolution r USING (resolution_id)
 WHERE p.listing_id = e.listing_id AND p.resolution_id = e.decision AND upper_inf(p.known);
UPDATE ref.identifier d SET known = tstzrange(lower(d.known), r.decided_at)
  FROM ended e JOIN ref.resolution r USING (resolution_id)
 WHERE d.listing_id = e.listing_id AND d.scheme = 'ticker' AND d.resolution_id = e.decision AND upper_inf(d.known);
-- A listing first seen on the day it ends was never one.
INSERT INTO ref.listing_period (listing_id, valid, end_reason, resolution_id)
SELECT listing_id, daterange(lower(period), ends), end_reason, resolution_id FROM ended WHERE lower(period) < ends;
INSERT INTO ref.identifier (scheme, scope, value, listing_id, valid, resolution_id)
SELECT DISTINCT 'ticker', d.scope, d.value, e.listing_id, daterange(lower(e.period), e.ends), e.resolution_id
  FROM ended e JOIN ref.identifier d ON d.listing_id = e.listing_id AND d.scheme = 'ticker' AND d.resolution_id = e.decision
 WHERE lower(e.period) < e.ends;

INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome, reason)
SELECT resolution_id, 'listing', jsonb_build_object('source', 'nasdaq-screener', 'symbol', symbol, 'mic', operating_mic),
       'rule', 'screener-symbol', '1', 'linked',
       CASE WHEN is_new_security THEN 'no security of this company had the symbol: a new one and its line'
            ELSE 'the security had no open line on this market: a new line' END
  FROM line WHERE is_new;
INSERT INTO ref.resolution_evidence (resolution_id, source_record_id)
SELECT resolution_id, (SELECT source_record_id FROM evidence WHERE source = 'nasdaq-screener') FROM line WHERE is_new;
INSERT INTO ref.instrument (instrument_id, class)
SELECT instrument_id, i.class FROM line JOIN incoming i USING (symbol) WHERE is_new_security;
INSERT INTO ref.instrument_detail (instrument_id, name, resolution_id)
SELECT instrument_id, i.name, resolution_id FROM line JOIN incoming i USING (symbol) WHERE is_new_security;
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
