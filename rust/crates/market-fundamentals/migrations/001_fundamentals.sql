-- Company fundamentals: what companies filed, and the normalised figures derived from it.
--
-- Companies, instruments, listings and their identifiers live in `ref`; nothing here repeats
-- them. A company is `ref.legal_entity`, whatever its country: a source's own key for it (the
-- SEC's CIK, another registry's number) is an identifier there. A new market is therefore new
-- rows (a source, a taxonomy, metric tags), never a new table.

CREATE SCHEMA fundamentals;

-- A named list of listings that a source publishes, such as one country's listed stocks.
CREATE TABLE fundamentals.universe (
    universe    text PRIMARY KEY CHECK (universe ~ '^[a-z][a-z0-9_-]*$'),
    country     text NOT NULL CHECK (country ~ '^[A-Z]{2}$'),
    source      text NOT NULL REFERENCES ref.source,
    description text NOT NULL
);

-- Membership as observed: a symbol and the listing it then was. A symbol that passes to another
-- company, or moves to another market, is another listing and another row. The source's own
-- classification is kept as it words it.
CREATE TABLE fundamentals.universe_member (
    universe     text   NOT NULL REFERENCES fundamentals.universe,
    symbol       text   NOT NULL CHECK (symbol ~ '^[!-~]+$'),
    listing_id   bigint NOT NULL REFERENCES ref.listing,
    name         text   NOT NULL,
    kind         text   NOT NULL CHECK (kind IN ('common', 'depositary', 'preferred', 'warrant', 'right', 'unit', 'note')),
    country_name text,
    sector       text,
    industry     text,
    ipo_year     smallint,
    first_seen   date   NOT NULL,
    last_seen    date   NOT NULL,
    PRIMARY KEY (universe, symbol, listing_id),
    CHECK (first_seen <= last_seen)
);
CREATE INDEX universe_member_listing ON fundamentals.universe_member (listing_id);

-- A company as one source reports it, and how far its load has come. fiscal_year_end is the
-- month and day (MMDD) the source states, used until the company has filed an annual report.
CREATE TABLE fundamentals.reporter (
    source             text   NOT NULL REFERENCES ref.source,
    source_key         text   NOT NULL,
    entity_id          bigint NOT NULL REFERENCES ref.legal_entity,
    fiscal_year_end    text   CHECK (fiscal_year_end ~ '^[0-1][0-9][0-3][0-9]$'),
    -- In the newest fiscal year with figures; an earlier year's figures may be in another.
    reporting_currency text   CHECK (reporting_currency ~ '^[A-Z]{3}$'),
    state              text   NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'loaded', 'no_data', 'failed')),
    content_sha256     text   CHECK (content_sha256 ~ '^[0-9a-f]{64}$'),
    checked_at         timestamptz,
    loaded_at          timestamptz,
    attempts           integer NOT NULL DEFAULT 0,
    last_error         text,
    PRIMARY KEY (source, source_key)
);
CREATE INDEX reporter_entity ON fundamentals.reporter (entity_id);
CREATE INDEX reporter_due ON fundamentals.reporter (source, state, checked_at NULLS FIRST);

-- One filing of one company. A joint filing is one row per company under the same key.
CREATE TABLE fundamentals.filing (
    filing_id     bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    source        text   NOT NULL REFERENCES ref.source,
    source_key    text   NOT NULL,
    entity_id     bigint NOT NULL REFERENCES ref.legal_entity,
    form          text   NOT NULL,
    report_date   date,
    filed_on      date   NOT NULL,
    accepted_at   timestamptz,
    items         text,
    document_url  text,
    first_seen_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE (source, source_key, entity_id)
);
CREATE INDEX filing_entity ON fundamentals.filing (entity_id, filed_on DESC);

CREATE TABLE fundamentals.concept (
    concept_id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    taxonomy   text NOT NULL,
    tag        text NOT NULL,
    label      text,
    UNIQUE (taxonomy, tag)
);

CREATE TABLE fundamentals.unit (
    unit_id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    unit    text NOT NULL UNIQUE
);

-- Every reported value as filed, restatements included: a later filing's value for the same
-- period is another row. period_start is null for a balance at a date.
CREATE TABLE fundamentals.fact (
    entity_id    bigint   NOT NULL,
    concept_id   integer  NOT NULL REFERENCES fundamentals.concept,
    unit_id      integer  NOT NULL REFERENCES fundamentals.unit,
    period_start date,
    period_end   date     NOT NULL,
    filing_id    bigint   NOT NULL REFERENCES fundamentals.filing,
    value        numeric  NOT NULL,
    CHECK (period_start <= period_end),
    UNIQUE NULLS NOT DISTINCT (entity_id, concept_id, unit_id, period_end, period_start, filing_id, value)
);

-- The figures served. additive: a quarter can be had by subtracting year-to-date values.
CREATE TABLE fundamentals.metric (
    metric      text PRIMARY KEY CHECK (metric ~ '^[a-z][a-z0-9_]*$'),
    statement   text NOT NULL CHECK (statement IN ('income', 'balance', 'cash_flow', 'per_share', 'shares')),
    period      text NOT NULL CHECK (period IN ('duration', 'instant')),
    additive    boolean NOT NULL,
    ordinal     smallint NOT NULL UNIQUE,
    description text NOT NULL,
    CHECK (NOT additive OR period = 'duration')
);

-- Which reported tags state a metric. Tags of one tier mean the same: the first (or last) filing
-- that states the period under any of them decides, and priority chooses within that filing. A
-- later tier means something close, and is used only for a period no earlier tier states.
CREATE TABLE fundamentals.metric_tag (
    metric   text     NOT NULL REFERENCES fundamentals.metric,
    taxonomy text     NOT NULL,
    tag      text     NOT NULL,
    tier     smallint NOT NULL CHECK (tier >= 1),
    priority smallint NOT NULL,
    PRIMARY KEY (metric, taxonomy, tag),
    UNIQUE (metric, tier, priority)
);

-- One metric of one company for one fiscal period. fiscal_quarter 0 is the whole year.
-- basis: `first` as first filed, `latest` as last restated. known_at is when the last filing the
-- value rests on was accepted, so a reader can ask what was known at a moment.
CREATE TABLE fundamentals.period_value (
    entity_id      bigint   NOT NULL REFERENCES ref.legal_entity,
    basis          text     NOT NULL CHECK (basis IN ('first', 'latest')),
    fiscal_year    smallint NOT NULL,
    fiscal_quarter smallint NOT NULL CHECK (fiscal_quarter BETWEEN 0 AND 4),
    metric         text     NOT NULL REFERENCES fundamentals.metric,
    period_start   date,
    period_end     date     NOT NULL,
    unit_id        integer  NOT NULL REFERENCES fundamentals.unit,
    value          numeric  NOT NULL,
    derivation     text     NOT NULL CHECK (derivation IN ('reported', 'subtracted')),
    concept_id     integer  NOT NULL REFERENCES fundamentals.concept,
    filing_id      bigint   NOT NULL REFERENCES fundamentals.filing,
    prior_filing_id bigint  REFERENCES fundamentals.filing,
    known_at       timestamptz NOT NULL,
    PRIMARY KEY (entity_id, basis, fiscal_year, fiscal_quarter, metric),
    CHECK ((derivation = 'subtracted') = (prior_filing_id IS NOT NULL))
);
