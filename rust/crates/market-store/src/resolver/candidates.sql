-- Read the ISIN, market, admitted lines and published conventions in one snapshot.
WITH request AS (
    SELECT s.*, date '1970-01-01' + $2::integer AS day, market.floor_micros($3) AS at,
           s.mic IN ('XOFF', 'XXXX') AS off_venue
      FROM ref.series s WHERE s.series_id = $1
), facts AS (
    SELECT r.*, i.instrument_id, i.class, h.resolution_id AS assignment,
           vd.resolution_id AS market,
           r.notation IS NULL OR EXISTS (
               SELECT FROM ref.notation_class n WHERE n.class = i.class AND n.notation = r.notation
           ) AS fits
      FROM request r
      LEFT JOIN LATERAL ref.identifier_holder('isin', r.isin, r.day, r.at) h ON true
      LEFT JOIN ref.instrument i ON i.instrument_id = h.object_id
      LEFT JOIN ref.venue v ON v.mic = r.mic
      LEFT JOIN ref.venue_detail vd ON vd.venue_id = v.venue_id AND vd.valid @> r.day AND vd.known @> r.at
)
SELECT f.instrument_id, l.listing_id, f.off_venue AND f.market IS NOT NULL AS off_market,
       f.fits OR n.resolution_id IS NOT NULL AS notation_ok,
       f.currency IS NULL OR f.off_venue OR f.currency = l.quote_currency AS exact_currency,
       c.resolution_id IS NOT NULL AS converted,
       n.resolution_id IS NOT NULL AS notation_convention,
       array_remove(ARRAY[f.assignment, f.market, l.resolution_id, l.period, l.segment,
                          n.resolution_id, c.resolution_id], NULL) AS basis
  FROM facts f
  LEFT JOIN LATERAL (
      SELECT a.listing_id, a.quote_currency, a.resolution_id, p.resolution_id AS period,
             d.resolution_id AS segment
        FROM ref.listings_as_of(f.day, f.at) x
        JOIN ref.listing a USING (listing_id)
        JOIN ref.listing_period p ON p.listing_id = a.listing_id AND p.valid @> f.day AND p.known @> f.at
        JOIN ref.venue_detail d ON d.venue_id = a.venue_id AND d.valid @> f.day AND d.known @> f.at
       WHERE x.instrument_id = f.instrument_id AND f.mic IN (x.mic, x.operating_mic)
  ) l ON f.market IS NOT NULL AND NOT f.off_venue
  LEFT JOIN ref.feed_convention n ON NOT f.fits AND n.feed = f.feed AND n.field = 'notation'
       AND n.reported = f.notation AND n.means = f.class AND n.valid @> f.day AND n.known @> f.at
  LEFT JOIN ref.feed_convention c ON c.feed = f.feed AND c.field = 'currency'
       AND c.reported = f.currency AND c.means = l.quote_currency AND f.currency <> c.means
       AND c.valid @> f.day AND c.known @> f.at
 ORDER BY l.listing_id
