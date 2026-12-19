-- Reference data: legal entities, instruments, venues, listings and the series a feed delivers,
-- with the resolution record of every link. The design, the data dictionary and the rules are in
-- docs/REFERENCE_DATA.md; read it before changing this file.
--
-- PostgreSQL 17 or later, with the btree_gist extension (a contrib module shipped with
-- PostgreSQL) for the constraints that forbid overlapping periods. Everything lives in the
-- schema `ref`; nothing outside it is touched. Every statement can run again without harm.
--
-- Two clocks on every fact (see "Effective and observed dates" in the design):
--   valid  daterange  when the fact was true in the world, [first day, day after the last);
--   known  tstzrange  when this database believed it, [the decision's decided_at, superseded).
--
-- History is append-only, and triggers enforce it (section "Guards" at the end). Every check,
-- the foreign keys and the overlap (exclusion) constraints included, runs at commit, so the rows
-- it relates may be written in any order within a transaction. Write in READ COMMITTED (the
-- default); REPEATABLE READ and SERIALIZABLE are refused, because a check that waited for a
-- concurrent writer would still read its snapshot from before the wait:
--   decisions, their evidence and alternatives, source records, backfills and anchors are never
--   updated or deleted; a correction is a new decision. A fact row is never deleted, and its
--   only update closes its `known` range. Every decision has evidence by the end of its
--   transaction. A decision is dated when it is recorded, and its facts are written and closed
--   in its transaction, so a belief starts and ends at its recording, unless that transaction
--   declares a backfill (ref.backfill).
-- Loaders and services write as members of the role ref_writer, which owns nothing here and so
-- cannot switch the guards off (end of this file).
--
-- Errors raised by the guards, by SQLSTATE:
--   RD001  an update or delete of append-only history
--   RD002  a time that contradicts its decision (known, evidence retrieval, supersedes)
--   RD003  a decision without evidence at commit
--   RD004  evidence or alternatives added after their decision's transaction
--   RD005  a model deciding what only a rule or a person may (a merge, a contradiction, or
--          replacing an instrument relationship a rule or a person decided), or a link whose
--          feed convention is missing at a moment of belief
--   RD006  a series link that contradicts the feed's key or reaches outside its listing
--   RD007  a ticker or trading-line id outside its operating MIC for part of its range
--   RD008  a decision whose basis omits a decision its facts rely on
--   RD009  a write to `ref` outside READ COMMITTED
--   RD010  terms on an instrument whose class those terms do not apply to (ref.terms_class)
--   RD011  a belief dated before the transaction that records it, outside a declared backfill

CREATE EXTENSION IF NOT EXISTS btree_gist;
CREATE SCHEMA IF NOT EXISTS ref;

-- ---------------------------------------------------------------------------------------------
-- Identifier check digits. Format and check digit are checked here so that a mistyped
-- identifier can never match another record's.
-- ---------------------------------------------------------------------------------------------

-- Letters become two digits (A = 10 … Z = 35), digits stay; ISO 6166 and ISO 17442 both start so.
CREATE OR REPLACE FUNCTION ref.alnum_to_digits(v text) RETURNS text
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT string_agg(CASE WHEN c ~ '[0-9]' THEN c ELSE (ascii(c) - 55)::text END, '' ORDER BY i)
    FROM unnest(string_to_array(v, NULL)) WITH ORDINALITY AS t(c, i)
$$;

-- ISIN (ISO 6166): two letters, nine letters or digits, and a "double-add-double" (Luhn) check
-- digit over the letters-as-digits form.
CREATE OR REPLACE FUNCTION ref.isin_is_valid(v text) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT CASE WHEN v !~ '^[A-Z]{2}[A-Z0-9]{9}[0-9]$' THEN false ELSE (
        SELECT sum(CASE WHEN pos % 2 = 0 THEN (2 * d) / 10 + (2 * d) % 10 ELSE d END) % 10 = 0
        FROM unnest(string_to_array(reverse(ref.alnum_to_digits(v)), NULL)::int[])
             WITH ORDINALITY AS t(d, pos)
    ) END
$$;

-- LEI (ISO 17442): eighteen letters or digits and two check digits, ISO 7064 MOD 97-10.
CREATE OR REPLACE FUNCTION ref.lei_is_valid(v text) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$
    SELECT CASE WHEN v !~ '^[A-Z0-9]{18}[0-9]{2}$' THEN false
                ELSE ref.alnum_to_digits(v)::numeric % 97 = 1 END
$$;

-- ---------------------------------------------------------------------------------------------
-- Evidence: where a fact came from.
-- ---------------------------------------------------------------------------------------------

-- kind: `registry` (GLEIF, EDGAR, the MIC list, a numbering agency), `venue` (a venue's
-- reference data and notices), `specification` (a feed's published documentation), `vendor`,
-- `issuer`, `feed` (rows of a feed). A feed convention needs `venue` or `specification` evidence.
CREATE TABLE IF NOT EXISTS ref.source (
    source text PRIMARY KEY CHECK (source ~ '^[a-z0-9][a-z0-9_.-]*$'),
    kind   text NOT NULL CHECK (kind IN ('registry', 'venue', 'specification', 'vendor', 'issuer', 'feed')),
    name   text NOT NULL,
    url    text
);

-- One record as retrieved from a source: a Golden Copy record, an EDGAR submissions document, a
-- MIC list row, a feed row. Retrieving the same record again later is a new row.
CREATE TABLE IF NOT EXISTS ref.source_record (
    source_record_id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    source           text        NOT NULL REFERENCES ref.source,
    record_key       text        NOT NULL CHECK (record_key <> ''),
    retrieved_at     timestamptz NOT NULL,
    content_sha256   text        CHECK (content_sha256 ~ '^[0-9a-f]{64}$'),
    content          jsonb,
    UNIQUE (source, record_key, retrieved_at)
);

-- ---------------------------------------------------------------------------------------------
-- The resolution record: how each link was decided. Append-only; a later decision names the
-- one it supersedes.
-- ---------------------------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS ref.resolution (
    resolution_id   bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    subject_kind    text        NOT NULL,          -- what was decided (constraint below)
    subject         jsonb       NOT NULL,          -- the question, as keys: what was being linked
    method          text        NOT NULL CHECK (method IN ('rule', 'model', 'manual')),
    rule_name       text,
    rule_version    text,
    model_id        text,
    program_version text,                          -- the prompt or program version around the model
    input_sha256    text        CHECK (input_sha256 ~ '^[0-9a-f]{64}$'),
    raw_output      text,
    decided_by      text,                          -- who, for a manual decision
    outcome         text        NOT NULL CHECK (outcome IN ('linked', 'held', 'rejected')),
    -- Why a decision was held. `contradiction`: a source, an identifier or a field of the feed
    -- speaks against every candidate; only a rule (or, for identifiers, a person) settles it.
    held_because    text        CHECK (held_because IN ('no_candidate', 'ambiguous', 'contradiction')),
    confidence      numeric(4, 3) CHECK (confidence BETWEEN 0 AND 1),
    reason          text,
    supersedes      bigint      REFERENCES ref.resolution,
    decided_at      timestamptz NOT NULL,
    -- Set by the database when the row is written (guard ref.resolution_stamp): when, and by
    -- which transaction (its id and its start). xact_started_at is NULL on decisions recorded
    -- before it was added; they count as no current transaction's.
    recorded_at     timestamptz NOT NULL,
    recorded_xact   xid8        NOT NULL,
    xact_started_at timestamptz,
    UNIQUE (resolution_id, outcome),
    CHECK (method <> 'rule' OR (rule_name IS NOT NULL AND rule_version IS NOT NULL)),
    CHECK (method <> 'model' OR (model_id IS NOT NULL AND program_version IS NOT NULL
                                 AND input_sha256 IS NOT NULL AND raw_output IS NOT NULL)),
    CHECK (method <> 'manual' OR decided_by IS NOT NULL),
    -- A model's decision is never presented as a rule's, nor a rule's as a model's.
    CHECK (method = 'rule' OR (rule_name IS NULL AND rule_version IS NULL)),
    CHECK (method = 'model' OR (model_id IS NULL AND raw_output IS NULL)),
    CHECK ((outcome = 'held') = (held_because IS NOT NULL)),
    CHECK (supersedes IS DISTINCT FROM resolution_id),
    CHECK (decided_at <= recorded_at)
);
CREATE INDEX IF NOT EXISTS resolution_supersedes ON ref.resolution (supersedes);
ALTER TABLE ref.resolution ADD COLUMN IF NOT EXISTS xact_started_at timestamptz;
-- Kept apart from the table so that running this file again on an older schema widens the list.
ALTER TABLE ref.resolution DROP CONSTRAINT IF EXISTS resolution_subject_kind_check;
ALTER TABLE ref.resolution ADD CONSTRAINT resolution_subject_kind_check CHECK (subject_kind IN (
    'identifier', 'entity', 'instrument', 'party', 'venue', 'listing', 'series', 'same_entity',
    'same_instrument', 'relationship', 'succession', 'underlying'));

CREATE TABLE IF NOT EXISTS ref.resolution_evidence (
    resolution_id    bigint NOT NULL REFERENCES ref.resolution,
    source_record_id bigint NOT NULL REFERENCES ref.source_record,
    role             text   NOT NULL DEFAULT 'input' CHECK (role IN ('input', 'support', 'conflict')),
    PRIMARY KEY (resolution_id, source_record_id)
);
CREATE INDEX IF NOT EXISTS resolution_evidence_record ON ref.resolution_evidence (source_record_id);

-- The candidates a decision considered and did not choose, and why.
CREATE TABLE IF NOT EXISTS ref.resolution_alternative (
    resolution_id    bigint   NOT NULL REFERENCES ref.resolution,
    ordinal          smallint NOT NULL CHECK (ordinal > 0),
    candidate_kind   text     NOT NULL CHECK (candidate_kind IN (
                         'legal_entity', 'instrument', 'venue', 'listing', 'series')),
    candidate_id     bigint   NOT NULL,
    score            numeric(4, 3) CHECK (score BETWEEN 0 AND 1),
    rejected_because text     NOT NULL CHECK (rejected_because <> ''),
    PRIMARY KEY (resolution_id, ordinal)
);

-- The decisions whose facts a decision relied on: what it is derived from. A decision derived,
-- directly or not, from a model's is published as a model's (ref.published_method).
CREATE TABLE IF NOT EXISTS ref.resolution_basis (
    resolution_id bigint NOT NULL REFERENCES ref.resolution,
    basis_id      bigint NOT NULL REFERENCES ref.resolution,
    PRIMARY KEY (resolution_id, basis_id),
    CHECK (basis_id <> resolution_id)
);
CREATE INDEX IF NOT EXISTS resolution_basis_basis ON ref.resolution_basis (basis_id);

-- A declared backfill. A decision is normally dated when it is recorded, and its facts written
-- and closed in its transaction, so what an as-of query answered about a past moment never
-- changes later (RD011). A transaction that rebuilds what was believed in the past (a first load
-- of history, the worked examples) declares a backfill: one row, recorded in that transaction.
-- Its decisions may then be dated earlier; the facts they write and close are known from those
-- dates.
-- ref.why names the backfill of each decision it covers. Append-only, one per transaction.
CREATE TABLE IF NOT EXISTS ref.backfill (
    backfill_id   bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    reason        text        NOT NULL CHECK (reason <> ''),
    declared_by   text        NOT NULL CHECK (declared_by <> ''),
    -- Set by the database when the row is written (guard ref.resolution_stamp): when, and by
    -- which transaction (its id and its start, so that a backfill restored from another server,
    -- whose ids this one may allocate again, never covers a transaction of this one).
    recorded_at     timestamptz NOT NULL,
    recorded_xact   xid8        NOT NULL,
    xact_started_at timestamptz NOT NULL,
    UNIQUE (recorded_xact, xact_started_at)
);

-- ---------------------------------------------------------------------------------------------
-- Legal entities.
-- ---------------------------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS ref.legal_entity (
    entity_id  bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    created_at timestamptz NOT NULL DEFAULT now()
);

-- Every fact table below ends with the same five columns: valid, known, resolution_id, outcome
-- and the foreign key on (resolution_id, outcome), which admits only a decision that linked.
-- `known` left out is set to [decided_at, ); given, it must start at decided_at.
CREATE TABLE IF NOT EXISTS ref.entity_detail (
    entity_id     bigint    NOT NULL REFERENCES ref.legal_entity,
    legal_name    text      NOT NULL CHECK (legal_name <> ''),
    jurisdiction  text      CHECK (jurisdiction ~ '^[A-Z]{2}(-[A-Z0-9]{1,3})?$'),
    entity_status text      CHECK (entity_status IN ('active', 'inactive')),
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (entity_id WITH =, valid WITH &&, known WITH &&)
);

-- Entity to entity: GLEIF Level 2 relationships, fund management, and succession.
-- Read as: entity_id <kind> related_entity_id.
CREATE TABLE IF NOT EXISTS ref.entity_relationship (
    entity_id         bigint    NOT NULL REFERENCES ref.legal_entity,
    kind              text      NOT NULL CHECK (kind IN (
                          'directly_consolidated_by', 'ultimately_consolidated_by',
                          'fund_managed_by', 'subfund_of', 'succeeded_by')),
    related_entity_id bigint    NOT NULL REFERENCES ref.legal_entity,
    valid             daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known             tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id     bigint    NOT NULL,
    outcome           text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    CHECK (entity_id <> related_entity_id),
    EXCLUDE USING gist (entity_id WITH =, kind WITH =, related_entity_id WITH =,
                        valid WITH &&, known WITH &&)
);
CREATE INDEX IF NOT EXISTS entity_relationship_related ON ref.entity_relationship (related_entity_id);

-- ---------------------------------------------------------------------------------------------
-- Instruments, and the roles entities play in them.
-- ---------------------------------------------------------------------------------------------

-- Open list: a new family of instruments is a new row here, never a change to existing rows.
CREATE TABLE IF NOT EXISTS ref.instrument_class (
    class       text PRIMARY KEY CHECK (class ~ '^[a-z][a-z0-9_]*$'),
    description text NOT NULL
);
INSERT INTO ref.instrument_class (class, description) VALUES
    ('share_class', 'An equity share class: one fungible class of shares of one issuer.'),
    ('debt',        'A debt issue or tranche: one fungible bond, note or bill.'),
    ('fund_unit',   'A unit or share class of a collective investment scheme, such as an ETF share class.'),
    ('option_series', 'One listed option series on one market: underlying, put or call, strike, expiry, exercise style.'),
    ('futures_product', 'A futures product: the terms its dated contracts share. Not traded itself.'),
    ('futures_contract', 'One dated futures contract (a delivery month) of a futures product, on one market.'),
    ('index',       'A referential instrument such as an index: an underlying that is not traded itself.'),
    ('other',       'Anything else with its own identity, until it gets a class of its own.')
ON CONFLICT (class) DO NOTHING;

-- Which price notations (MiFID II RTS 1/2 codes) fit which instrument class. A feed row whose
-- notation does not fit its instrument is a contradiction that only a rule settles.
CREATE TABLE IF NOT EXISTS ref.notation_class (
    notation text NOT NULL CHECK (notation ~ '^[A-Z]{4}$'),
    class    text NOT NULL REFERENCES ref.instrument_class,
    PRIMARY KEY (notation, class)
);
INSERT INTO ref.notation_class (notation, class) VALUES
    ('MONE', 'share_class'), ('MONE', 'fund_unit'), ('MONE', 'debt'),
    ('PERC', 'debt'), ('YIEL', 'debt'), ('BAPO', 'debt'),
    ('MONE', 'option_series'), ('MONE', 'futures_contract')
ON CONFLICT DO NOTHING;

CREATE TABLE IF NOT EXISTS ref.instrument (
    instrument_id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    class         text        NOT NULL REFERENCES ref.instrument_class,
    created_at    timestamptz NOT NULL DEFAULT now()
);

-- valid is the instrument's life: issue to maturity, redemption or cancellation.
CREATE TABLE IF NOT EXISTS ref.instrument_detail (
    instrument_id bigint    NOT NULL REFERENCES ref.instrument,
    name          text      NOT NULL CHECK (name <> ''),
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (instrument_id WITH =, valid WITH &&, known WITH &&)
);

-- Open list of the roles an entity can hold towards an instrument.
CREATE TABLE IF NOT EXISTS ref.party_role (
    role        text PRIMARY KEY CHECK (role ~ '^[a-z][a-z0-9_]*$'),
    description text NOT NULL
);
INSERT INTO ref.party_role (role, description) VALUES
    ('issuer', 'Issued the instrument. Several issuers at the same time are co-issuers.'),
    ('guarantor', 'Guarantees the issuer''s obligations under the instrument, as a guarantee names it.'),
    ('exchange', 'Lists a derivative contract and sets its terms in its rules.'),
    ('clearing_house', 'Clears a derivative contract: the central counterparty to each trade.')
ON CONFLICT (role) DO NOTHING;

-- Issuance as a dated role.
CREATE TABLE IF NOT EXISTS ref.instrument_party (
    instrument_id bigint    NOT NULL REFERENCES ref.instrument,
    role          text      NOT NULL REFERENCES ref.party_role,
    entity_id     bigint    NOT NULL REFERENCES ref.legal_entity,
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (instrument_id WITH =, role WITH =, entity_id WITH =,
                        valid WITH &&, known WITH &&)
);
CREATE INDEX IF NOT EXISTS instrument_party_entity ON ref.instrument_party (entity_id);

-- The instrument that replaced another: a new ISIN after an amalgamation, a reverse split, a
-- conversion; or `duplicate` when two records turn out to be one instrument (the predecessor is
-- the duplicate). Both instruments keep their ids. A `duplicate` is a merge: never a model's.
CREATE TABLE IF NOT EXISTS ref.instrument_succession (
    predecessor_id bigint    NOT NULL REFERENCES ref.instrument,
    successor_id   bigint    NOT NULL REFERENCES ref.instrument,
    kind           text      NOT NULL CHECK (kind IN (
                       'merger_by_amalgamation', 'reverse_split', 'conversion', 'exchange',
                       'change_of_domicile', 'duplicate', 'other')),
    effective_on   date      NOT NULL,
    known          tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id  bigint    NOT NULL,
    outcome        text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    CHECK (predecessor_id <> successor_id),
    EXCLUDE USING gist (predecessor_id WITH =, successor_id WITH =, known WITH &&)
);
CREATE INDEX IF NOT EXISTS instrument_succession_successor ON ref.instrument_succession (successor_id);

-- One instrument's dated relation to another, read as: instrument_id <kind> related_id.
--   has_underlying  the related instrument is its underlying: the share class an option is on,
--                   the index a futures product is on. Which instrument a source's underlying
--                   names is a decision (subject_kind `underlying`), like any other link.
--   contract_of     it is a dated contract of the related futures product.
-- One of each kind at a time: a basket underlying does not fit yet (docs, open questions).
CREATE TABLE IF NOT EXISTS ref.instrument_relationship (
    instrument_id bigint    NOT NULL REFERENCES ref.instrument,
    kind          text      NOT NULL CHECK (kind IN ('has_underlying', 'contract_of')),
    related_id    bigint    NOT NULL REFERENCES ref.instrument,
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    CHECK (instrument_id <> related_id),
    EXCLUDE USING gist (instrument_id WITH =, kind WITH =, valid WITH &&, known WITH &&)
);
CREATE INDEX IF NOT EXISTS instrument_relationship_related ON ref.instrument_relationship (related_id);

-- ---------------------------------------------------------------------------------------------
-- Terms: what a family's instruments are, on the instrument or contract that owns them. Dated
-- facts like the others: an adjusted option contract, a bond whose coupon was amended, is a new
-- period of terms on the same instrument. One period at a time per instrument.
-- ---------------------------------------------------------------------------------------------

-- Which terms table applies to which instrument class. A new family that shares another's terms
-- (a warrant has an option's) is a row here, not a new table. Checked at commit (RD010).
-- Append-only: a mapping is never withdrawn, so terms accepted under it stay valid.
CREATE TABLE IF NOT EXISTS ref.terms_class (
    terms text NOT NULL CHECK (terms ~ '^[a-z][a-z0-9_]*_terms$'),
    class text NOT NULL REFERENCES ref.instrument_class,
    PRIMARY KEY (terms, class)
);
INSERT INTO ref.terms_class (terms, class) VALUES
    ('debt_terms', 'debt'), ('option_terms', 'option_series'),
    ('futures_product_terms', 'futures_product'), ('futures_contract_terms', 'futures_contract')
ON CONFLICT DO NOTHING;

-- A debt issue or tranche. Amounts are in `currency`; rates in percent a year.
CREATE TABLE IF NOT EXISTS ref.debt_terms (
    instrument_id    bigint    NOT NULL REFERENCES ref.instrument,
    currency         text      NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    denomination     numeric   NOT NULL CHECK (denomination > 0),      -- the smallest amount held
    coupon_type      text      NOT NULL CHECK (coupon_type IN ('fixed', 'floating', 'zero')),
    coupon_rate      numeric   CHECK (coupon_rate >= 0),               -- fixed
    coupon_reference text      CHECK (coupon_reference <> ''),         -- floating: the rate, as the terms name it
    coupon_spread    numeric,                                          -- floating: over the reference
    coupon_frequency smallint  CHECK (coupon_frequency IN (1, 2, 4, 12)), -- payments a year
    day_count        text      CHECK (day_count <> ''),                -- as the terms name it: ACT/ACT (ICMA), 30/360
    maturity         date,                                             -- NULL: perpetual
    valid            daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known            tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id    bigint    NOT NULL,
    outcome          text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    CHECK (CASE coupon_type
               WHEN 'fixed'    THEN coupon_rate IS NOT NULL AND coupon_reference IS NULL
                                    AND coupon_spread IS NULL AND coupon_frequency IS NOT NULL
               WHEN 'floating' THEN coupon_rate IS NULL AND coupon_reference IS NOT NULL
                                    AND coupon_spread IS NOT NULL AND coupon_frequency IS NOT NULL
               ELSE coupon_rate IS NULL AND coupon_reference IS NULL AND coupon_spread IS NULL
                    AND coupon_frequency IS NULL END),
    EXCLUDE USING gist (instrument_id WITH =, valid WITH &&, known WITH &&)
);

-- An option series, or anything with an option's terms (terms_class). The underlying is an
-- instrument_relationship. Exercising one contract pays strike × multiplier in strike_currency
-- for deliverable_units of the underlying, plus deliverable_cash when an adjustment added cash;
-- a cash-settled contract pays the value of that deliverable instead.
CREATE TABLE IF NOT EXISTS ref.option_terms (
    instrument_id     bigint    NOT NULL REFERENCES ref.instrument,
    put_call          text      NOT NULL CHECK (put_call IN ('put', 'call')),
    exercise_style    text      NOT NULL CHECK (exercise_style IN ('american', 'european', 'bermudan')),
    strike            numeric   NOT NULL CHECK (strike >= 0),
    strike_currency   text      NOT NULL CHECK (strike_currency ~ '^[A-Z]{3}$'),
    expiry            date      NOT NULL,
    multiplier        numeric   NOT NULL CHECK (multiplier > 0),
    deliverable_units numeric   NOT NULL CHECK (deliverable_units >= 0),
    deliverable_cash  numeric   CHECK (deliverable_cash > 0),
    settlement        text      NOT NULL CHECK (settlement IN ('physical', 'cash')),
    valid             daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known             tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id     bigint    NOT NULL,
    outcome           text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (instrument_id WITH =, valid WITH &&, known WITH &&)
);

-- A futures product: what its contracts share. One unit of price (`unit`, such as an index
-- point or a barrel) is worth `multiplier` in price_currency. The underlying is an
-- instrument_relationship of the product.
CREATE TABLE IF NOT EXISTS ref.futures_product_terms (
    instrument_id  bigint    NOT NULL REFERENCES ref.instrument,
    multiplier     numeric   NOT NULL CHECK (multiplier > 0),
    unit           text      NOT NULL CHECK (unit ~ '^[a-z][a-z0-9_]*$'),
    price_currency text      NOT NULL CHECK (price_currency ~ '^[A-Z]{3}$'),
    settlement     text      NOT NULL CHECK (settlement IN ('physical', 'cash')),
    valid          daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known          tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id  bigint    NOT NULL,
    outcome        text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (instrument_id WITH =, valid WITH &&, known WITH &&)
);

-- One dated futures contract: its delivery month (the first of the month) and its expiry (the
-- last trading day). Its product is an instrument_relationship (contract_of).
CREATE TABLE IF NOT EXISTS ref.futures_contract_terms (
    instrument_id  bigint    NOT NULL REFERENCES ref.instrument,
    contract_month date      NOT NULL CHECK (extract(day FROM contract_month) = 1),
    expiry         date      NOT NULL,
    valid          daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known          tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id  bigint    NOT NULL,
    outcome        text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (instrument_id WITH =, valid WITH &&, known WITH &&)
);

-- ---------------------------------------------------------------------------------------------
-- Venues: one row per MIC, operating (OPRT) or segment (SGMT), as ISO 10383 lists them.
-- ---------------------------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS ref.venue (
    venue_id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    mic      text NOT NULL UNIQUE CHECK (mic ~ '^[A-Z0-9]{4}$'),
    mic_type text NOT NULL CHECK (mic_type IN ('OPRT', 'SGMT')),
    UNIQUE (venue_id, mic_type)
);

-- A segment names its operating MIC; an operating MIC names none. valid ends at ISO 10383's
-- expiry date: a venue with no detail valid on a day was not active that day.
CREATE TABLE IF NOT EXISTS ref.venue_detail (
    venue_id           bigint    NOT NULL,
    mic_type           text      NOT NULL,
    operating_venue_id bigint,
    operating_type     text      NOT NULL DEFAULT 'OPRT' CHECK (operating_type = 'OPRT'),
    name               text      NOT NULL CHECK (name <> ''),
    country            text      CHECK (country ~ '^[A-Z]{2}$'),
    market_category    text      CHECK (market_category ~ '^[A-Z]{4}$'),
    operator_entity_id bigint    REFERENCES ref.legal_entity,
    valid              daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known              tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id      bigint    NOT NULL,
    outcome            text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    FOREIGN KEY (venue_id, mic_type) REFERENCES ref.venue (venue_id, mic_type),
    FOREIGN KEY (operating_venue_id, operating_type) REFERENCES ref.venue (venue_id, mic_type),
    CHECK ((mic_type = 'SGMT') = (operating_venue_id IS NOT NULL)),
    EXCLUDE USING gist (venue_id WITH =, valid WITH &&, known WITH &&)
);

-- ---------------------------------------------------------------------------------------------
-- Listings: one instrument on one venue in one quote currency. An instrument has zero or more.
-- ---------------------------------------------------------------------------------------------

-- The anchor never changes. Its existence over time is in listing_period; a listing with no
-- period known at a time did not exist as far as the database knew then.
CREATE TABLE IF NOT EXISTS ref.listing (
    listing_id     bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    instrument_id  bigint      NOT NULL REFERENCES ref.instrument,
    venue_id       bigint      NOT NULL REFERENCES ref.venue,
    quote_currency text        NOT NULL CHECK (quote_currency ~ '^[A-Z]{3}$'),
    created_at     timestamptz NOT NULL DEFAULT now(),
    resolution_id  bigint      NOT NULL,
    outcome        text        NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    UNIQUE (listing_id, instrument_id)
);
CREATE INDEX IF NOT EXISTS listing_instrument ON ref.listing (instrument_id);
CREATE INDEX IF NOT EXISTS listing_venue ON ref.listing (venue_id, quote_currency);

-- When the trading line was admitted, [first trading day, day after the last), and why it ended.
CREATE TABLE IF NOT EXISTS ref.listing_period (
    listing_id    bigint    NOT NULL REFERENCES ref.listing,
    valid         daterange NOT NULL CHECK (NOT isempty(valid)),
    end_reason    text      CHECK (end_reason IN ('delisted', 'moved', 'merged', 'matured', 'other')),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    CHECK (end_reason IS NULL OR NOT upper_inf(valid)),
    EXCLUDE USING gist (listing_id WITH =, valid WITH &&, known WITH &&)
);

-- ---------------------------------------------------------------------------------------------
-- Identifiers, each attached at its own level: an entity, an instrument or a listing.
-- ---------------------------------------------------------------------------------------------

CREATE TABLE IF NOT EXISTS ref.identifier_scheme (
    scheme      text PRIMARY KEY CHECK (scheme ~ '^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)?$'),
    object_kind text NOT NULL CHECK (object_kind IN ('legal_entity', 'instrument', 'listing')),
    authority   text NOT NULL,
    description text NOT NULL,
    UNIQUE (scheme, object_kind)
);
-- A vendor's scheme is named <provider>.<type>, so the same code from two providers never meets.
INSERT INTO ref.identifier_scheme (scheme, object_kind, authority, description) VALUES
    ('lei',        'legal_entity', 'ISO 17442, GLEIF',  'Legal Entity Identifier, 20 characters with check digits.'),
    ('cik',        'legal_entity', 'SEC EDGAR',         'Central Index Key of an SEC filer, 10 digits with leading zeros.'),
    ('isin',       'instrument',   'ISO 6166, ANNA',    'International Securities Identification Number, 12 characters with a check digit.'),
    ('ticker',     'listing',      'the venue',         'Local ticker; scope is the operating MIC; one per listing at a time; reusable after the line ends.'),
    ('venue_line', 'listing',      'the venue',         'The venue''s own trading-line id; scope is the operating MIC; one per listing at a time.'),
    ('openfigi.figi', 'listing',   'OpenFIGI',          'Exchange-level FIGI as returned by the OpenFIGI mapping API.'),
    ('openfigi.ticker', 'listing', 'OpenFIGI',          'OpenFIGI''s ticker; scope is OpenFIGI''s exchange code, which is not a MIC.'),
    ('openfigi.share_class_figi', 'instrument', 'OpenFIGI', 'Share-class-level FIGI as returned by the OpenFIGI mapping API.'),
    ('venue_product', 'instrument', 'the venue',        'The venue''s code for a derivatives product; scope is the operating MIC.')
ON CONFLICT (scheme) DO NOTHING;

CREATE TABLE IF NOT EXISTS ref.identifier (
    identifier_id bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    scheme        text      NOT NULL,
    scope         text      NOT NULL DEFAULT '',
    value         text      NOT NULL,
    entity_id     bigint    REFERENCES ref.legal_entity,
    instrument_id bigint    REFERENCES ref.instrument,
    listing_id    bigint    REFERENCES ref.listing,
    object_kind   text      NOT NULL GENERATED ALWAYS AS (
                      CASE WHEN entity_id IS NOT NULL THEN 'legal_entity'
                           WHEN instrument_id IS NOT NULL THEN 'instrument'
                           ELSE 'listing' END) STORED,
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    -- The scheme belongs to the object's level: no ISIN on an entity, no LEI on a listing.
    FOREIGN KEY (scheme, object_kind) REFERENCES ref.identifier_scheme (scheme, object_kind),
    CHECK (num_nonnulls(entity_id, instrument_id, listing_id) = 1),
    -- Stored as text, exactly as allocated: leading zeros kept, no padding, never blank.
    -- Printable ASCII only, so no white space of any script can pose as a value.
    CHECK (value ~ '^[!-~]([ -~]*[!-~])?$'),
    CHECK (CASE scheme
               WHEN 'lei'    THEN scope = '' AND ref.lei_is_valid(value)
               WHEN 'isin'   THEN scope = '' AND ref.isin_is_valid(value)
               WHEN 'cik'    THEN scope = '' AND value ~ '^[0-9]{10}$'
               WHEN 'ticker' THEN scope ~ '^[A-Z0-9]{4}$'
               WHEN 'venue_line' THEN scope ~ '^[A-Z0-9]{4}$'
               ELSE true END),
    -- One value names one object at a time, in both clocks.
    EXCLUDE USING gist (scheme WITH =, scope WITH =, value WITH =, valid WITH &&, known WITH &&),
    -- An object holds at most one LEI, CIK, ISIN, ticker and trading-line id at a time.
    EXCLUDE USING gist (scheme WITH =, (coalesce(entity_id, instrument_id, listing_id)) WITH =,
                        valid WITH &&, known WITH &&)
        WHERE (scheme IN ('lei', 'cik', 'isin', 'ticker', 'venue_line'))
);
CREATE INDEX IF NOT EXISTS identifier_value ON ref.identifier (scheme, scope, value);
CREATE INDEX IF NOT EXISTS identifier_entity ON ref.identifier (entity_id) WHERE entity_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS identifier_instrument ON ref.identifier (instrument_id) WHERE instrument_id IS NOT NULL;
CREATE INDEX IF NOT EXISTS identifier_listing ON ref.identifier (listing_id) WHERE listing_id IS NOT NULL;
-- A product code is scoped by a MIC, as a ticker is. Apart from the table, so that a later run
-- adds it to an older schema.
ALTER TABLE ref.identifier DROP CONSTRAINT IF EXISTS identifier_venue_product_scope;
ALTER TABLE ref.identifier ADD CONSTRAINT identifier_venue_product_scope
    CHECK (scheme <> 'venue_product' OR scope ~ '^[A-Z0-9]{4}$');

-- ---------------------------------------------------------------------------------------------
-- Series: the stream a feed delivers, keyed exactly as the feed identifies it. A series exists
-- from the first row seen, before anything is resolved: that is its provisional identity.
-- ---------------------------------------------------------------------------------------------

-- A field the feed does not carry (pre-trade files without a currency, say) is NULL, and NULLs
-- compare equal here: they mean "the feed has no such field", not "unknown". A row without an
-- ISIN, or with a blank one, gets no series at all; it waits as an unresolved row.
CREATE TABLE IF NOT EXISTS ref.series (
    series_id     bigint GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
    -- Letters and digits only (ASCII): a blank, a space of any script or a stray character in
    -- the key is refused rather than taken as a value two unrelated rows could share.
    feed          text        NOT NULL CHECK (feed ~ '^[a-z0-9][a-z0-9_.-]*$'),
    isin          text        NOT NULL CHECK (isin ~ '^[A-Za-z0-9]+$'),
    mic           text        CHECK (mic ~ '^[A-Z0-9]{4}$'),
    currency      text        CHECK (currency ~ '^[A-Z]{3}$'),
    notation      text        CHECK (notation ~ '^[A-Z]{4}$'),
    first_seen_at timestamptz NOT NULL DEFAULT now(),
    UNIQUE NULLS NOT DISTINCT (feed, isin, mic, currency, notation)
);

-- What a series is: always an instrument, and a listing when it trades on a listed line. A
-- series of off-venue reports (MIC XOFF) or of an unlisted instrument (XXXX) has no listing.
-- The guard ref.check_link holds every link to the feed's key.
CREATE TABLE IF NOT EXISTS ref.series_link (
    series_id     bigint    NOT NULL REFERENCES ref.series,
    instrument_id bigint    NOT NULL REFERENCES ref.instrument,
    listing_id    bigint,
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    -- The listing, when there is one, is a listing of that same instrument.
    FOREIGN KEY (listing_id, instrument_id) REFERENCES ref.listing (listing_id, instrument_id),
    EXCLUDE USING gist (series_id WITH =, valid WITH &&, known WITH &&)
);
CREATE INDEX IF NOT EXISTS series_link_listing ON ref.series_link (listing_id);
CREATE INDEX IF NOT EXISTS series_link_resolution ON ref.series_link (resolution_id);

-- ---------------------------------------------------------------------------------------------
-- Feed conventions: what a feed's field means when it differs from the reference data. A fact
-- like any other, with its decision and evidence (a venue's notice, a feed's specification).
-- ---------------------------------------------------------------------------------------------

-- field = 'currency': the feed reports `reported` for lines quoted in `means` (GBP for GBX).
-- field = 'notation': the feed reports notation `reported` for instruments of class `means`.
CREATE TABLE IF NOT EXISTS ref.feed_convention (
    feed          text      NOT NULL CHECK (feed ~ '^[a-z0-9][a-z0-9_.-]*$'),
    field         text      NOT NULL CHECK (field IN ('currency', 'notation')),
    reported      text      NOT NULL CHECK (reported ~ '^[A-Z0-9]{3,4}$'),
    means         text      NOT NULL CHECK (means ~ '^[A-Za-z0-9_]+$'),
    valid         daterange NOT NULL DEFAULT '(,)' CHECK (NOT isempty(valid)),
    known         tstzrange NOT NULL CHECK (NOT isempty(known)),
    resolution_id bigint    NOT NULL,
    outcome       text      NOT NULL DEFAULT 'linked' CHECK (outcome = 'linked'),
    FOREIGN KEY (resolution_id, outcome) REFERENCES ref.resolution (resolution_id, outcome),
    EXCLUDE USING gist (feed WITH =, field WITH =, reported WITH =, valid WITH &&, known WITH &&)
);

-- ---------------------------------------------------------------------------------------------
-- Guards: append-only history, decision times, evidence, and the rules a model cannot break.
--
-- Two BEFORE triggers only set values: a decision's or a backfill's recording stamp, and a
-- fact's `known` when left out. Everything else is one check, ref.run_checks, run at commit (or
-- at the end of each statement under SET CONSTRAINTS ALL IMMEDIATE). As a transaction writes,
-- each row adds to the transaction's queue (ref.pending_check) what it may have changed: a
-- decision, a fact as written, an ISIN, a listing, a venue, a feed's convention, a series link.
-- The check takes the queue, locks everything it will read in one order, and validates each
-- entry against the rows as they then stand, so rows may arrive in any order, in multi-row
-- inserts or in data-modifying CTEs, and a forward reference or a cycle is judged on the final
-- state. Foreign keys and overlap constraints are deferred to commit too.
-- The guards hold for every writer that cannot disable triggers: ref_writer and its members
-- (end of this file), never a table's owner or a superuser.
-- ---------------------------------------------------------------------------------------------

-- What the transaction `xact` wrote that the commit check must validate: `kind` names the check
-- and `key`, with `valid` and `known` (typed, so that no date is read back from text; 'empty'
-- where unused), what it validates (ref.row_entries); `row_seq` numbers the rows that queued
-- entries, in the order they were written. Filled by ref.queue_check and emptied by
-- ref.run_checks, both as this schema's owner: ref_writer cannot read or change it. Nothing in
-- it outlives its transaction, so it is unlogged.
CREATE SEQUENCE IF NOT EXISTS ref.pending_check_row;
CREATE UNLOGGED TABLE IF NOT EXISTS ref.pending_check (
    seq     bigint    GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    xact    xid8      NOT NULL,
    row_seq bigint    NOT NULL,
    kind    text      NOT NULL,
    key     jsonb     NOT NULL,
    valid   daterange NOT NULL DEFAULT 'empty',
    known   tstzrange NOT NULL DEFAULT 'empty',
    locked  boolean   NOT NULL DEFAULT false,   -- what it is validated under is locked
    waiting jsonb,                              -- rows a lock phase could not see, passing it over
    UNIQUE (xact, kind, key, valid, known)
);
CREATE INDEX IF NOT EXISTS pending_check_unlocked ON ref.pending_check (xact, row_seq) WHERE NOT locked;

-- How a decision is published: `model` when it, or any decision it derives from through its
-- basis, was a model's; otherwise its own method. Never `rule` for anything a model fed.
CREATE OR REPLACE FUNCTION ref.published_method(p_resolution_id bigint) RETURNS text
LANGUAGE sql STABLE AS $$
    WITH RECURSIVE derived AS (                  -- UNION: ends even on a cycle
        SELECT p_resolution_id AS id
        UNION
        SELECT b.basis_id FROM ref.resolution_basis b JOIN derived d ON b.resolution_id = d.id)
    SELECT CASE WHEN EXISTS (SELECT 1 FROM derived d JOIN ref.resolution r ON r.resolution_id = d.id
                              WHERE r.method = 'model')
                THEN 'model'
                ELSE (SELECT method FROM ref.resolution WHERE resolution_id = p_resolution_id) END
$$;

-- The model decisions a decision derives from, itself included.
CREATE OR REPLACE FUNCTION ref.model_basis(p_resolution_id bigint) RETURNS bigint[]
LANGUAGE sql STABLE AS $$
    WITH RECURSIVE derived AS (
        SELECT p_resolution_id AS id
        UNION
        SELECT b.basis_id FROM ref.resolution_basis b JOIN derived d ON b.resolution_id = d.id)
    SELECT array_agg(d.id ORDER BY d.id) FROM derived d JOIN ref.resolution r ON r.resolution_id = d.id
     WHERE r.method = 'model'
$$;

-- Writes to `ref` run in READ COMMITTED. The commit check takes its locks first and then reads
-- with a new snapshot, which only READ COMMITTED takes. REPEATABLE READ and SERIALIZABLE keep the
-- snapshot from before the wait, and SERIALIZABLE's own conflict detection protects only against
-- writers that are SERIALIZABLE too, so one such writer beside a READ COMMITTED one could pass
-- against stale rows. Refused.
CREATE OR REPLACE FUNCTION ref.require_read_committed() RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION USING ERRCODE = 'RD009',
            MESSAGE = format('writes to ref need READ COMMITTED, not %s', upper(current_setting('transaction_isolation')));
    END IF;
END
$$;

-- Serialises a writer's own work on one key across transactions: the lock is held to the end of
-- the transaction, so a concurrent writer that takes it waits, and then, in READ COMMITTED, reads
-- what this one committed. The resolver (market-store) decides one reference series at a time
-- with it. The guards take their locks in ref.run_checks.
CREATE OR REPLACE FUNCTION ref.lock_for_check(p_key text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    PERFORM ref.require_read_committed();
    PERFORM pg_advisory_xact_lock(hashtextextended(p_key, 0));
END
$$;

CREATE OR REPLACE FUNCTION ref.forbid_change() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION USING ERRCODE = 'RD001',
        MESSAGE = format('ref.%s is append-only: %s refused; record a new decision instead',
                         TG_TABLE_NAME, TG_OP);
END
$$;

-- A fact's only update closes its open `known` range, keeping its start; nothing else changes.
-- When it closes is checked at commit (ref.check_fact).
CREATE OR REPLACE FUNCTION ref.fact_before_update() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    -- object_kind is a generated column, not yet computed in a BEFORE trigger.
    IF to_jsonb(NEW) - 'known' - 'object_kind' IS DISTINCT FROM to_jsonb(OLD) - 'known' - 'object_kind'
       OR NOT upper_inf(OLD.known) OR upper_inf(NEW.known) OR upper_inc(NEW.known)
       OR lower(NEW.known) IS DISTINCT FROM lower(OLD.known) OR NOT lower_inc(NEW.known) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD001',
            MESSAGE = format('ref.%s: a fact''s only update closes its open known range', TG_TABLE_NAME);
    END IF;
    RETURN NEW;
END
$$;

-- A fact left without `known` is known from its decision's decided_at. The decision must then
-- be visible already; a fact that names one written later in the same statement gives `known`.
CREATE OR REPLACE FUNCTION ref.fact_known() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE decided timestamptz;
BEGIN
    IF NEW.known IS NULL THEN
        SELECT decided_at INTO decided FROM ref.resolution WHERE resolution_id = NEW.resolution_id;
        IF decided IS NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'RD002',
                MESSAGE = format('ref.%s: decision %s is not written yet: write the decision first, or (in a backfill) give known explicitly',
                                 TG_TABLE_NAME, NEW.resolution_id);
        END IF;
        NEW.known := tstzrange(decided, NULL);
    END IF;
    RETURN NEW;
END
$$;

-- A decision or a backfill is stamped with the moment and the transaction that wrote it: the
-- transaction's id and its start, since an id alone may come back on another server that a copy
-- of this database is restored to. A decision left without decided_at is decided when recorded,
-- which is the only date it may have outside a declared backfill (ref.check_decision).
CREATE OR REPLACE FUNCTION ref.resolution_stamp() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
    NEW.recorded_at := clock_timestamp();
    NEW.recorded_xact := pg_current_xact_id();
    NEW.xact_started_at := now();
    IF TG_TABLE_NAME = 'resolution' THEN
        NEW.decided_at := coalesce(NEW.decided_at, NEW.recorded_at);
    END IF;
    RETURN NEW;
END
$$;

-- Whether a row stamped with (p_xact, p_started) was written by this transaction.
CREATE OR REPLACE FUNCTION ref.recorded_here(p_xact xid8, p_started timestamptz) RETURNS boolean
LANGUAGE sql AS $$
    SELECT coalesce(p_xact = pg_current_xact_id() AND p_started = now(), false)
$$;

-- Whether this transaction declared a backfill.
CREATE OR REPLACE FUNCTION ref.backfill_declared_here() RETURNS boolean
LANGUAGE sql AS $$
    SELECT EXISTS (SELECT 1 FROM ref.backfill b WHERE ref.recorded_here(b.recorded_xact, b.xact_started_at))
$$;

-- Whether this transaction recorded decision p_resolution_id.
CREATE OR REPLACE FUNCTION ref.decision_recorded_here(p_resolution_id bigint) RETURNS boolean
LANGUAGE sql AS $$
    SELECT EXISTS (SELECT 1 FROM ref.resolution r
                    WHERE r.resolution_id = p_resolution_id AND ref.recorded_here(r.recorded_xact, r.xact_started_at))
$$;

-- Raised by a check that reads a row the transaction has not written yet. Checks run at commit,
-- when every row is there; a writer that runs one check early (SET CONSTRAINTS <name> IMMEDIATE)
-- before the rows it reads exist gets this, rather than a check that passed on nothing.
CREATE OR REPLACE FUNCTION ref.missing(p_what text) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION USING ERRCODE = 'foreign_key_violation',
        MESSAGE = format('checked before %s was written; run the checks together, at commit', p_what);
END
$$;

-- A decision has evidence; it is later than what it supersedes (so a chain cannot loop); it is
-- dated when it was recorded, unless its transaction declared a backfill; and a model does not
-- link what a decision held as a contradiction stands against.
CREATE OR REPLACE FUNCTION ref.check_decision(p_resolution_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE r ref.resolution; prior timestamptz; gap bigint;
BEGIN
    SELECT * INTO r FROM ref.resolution WHERE resolution_id = p_resolution_id;
    IF NOT EXISTS (SELECT 1 FROM ref.resolution_evidence WHERE resolution_id = r.resolution_id) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD003',
            MESSAGE = format('decision %s cites no evidence', r.resolution_id);
    END IF;
    -- No backdating: a decision dated before it was recorded would make the facts it writes, or
    -- closes, known from a moment an as-of query may already have answered for.
    IF r.decided_at <> r.recorded_at AND NOT ref.backfill_declared_here() THEN
        RAISE EXCEPTION USING ERRCODE = 'RD011',
            MESSAGE = format('decision %s is dated %s but recorded at %s, outside a declared backfill; leave decided_at to the database',
                             r.resolution_id, r.decided_at, r.recorded_at);
    END IF;
    IF r.supersedes IS NOT NULL THEN
        SELECT decided_at INTO prior FROM ref.resolution WHERE resolution_id = r.supersedes;
        IF NOT FOUND THEN PERFORM ref.missing(format('decision %s, which decision %s supersedes', r.supersedes, r.resolution_id)); END IF;
        IF prior >= r.decided_at THEN
            RAISE EXCEPTION USING ERRCODE = 'RD002',
                MESSAGE = format('decision %s supersedes %s, which was not decided before it',
                                 r.resolution_id, r.supersedes);
        END IF;
    END IF;
    IF r.method = 'model' AND r.outcome = 'linked' THEN
        WITH RECURSIVE chain AS (            -- UNION, not UNION ALL: ends even on a cycle
            SELECT r.supersedes AS id
            UNION
            SELECT p.supersedes FROM ref.resolution p JOIN chain c ON p.resolution_id = c.id WHERE p.supersedes IS NOT NULL)
        SELECT c.id INTO gap FROM chain c
         WHERE c.id IS NOT NULL AND NOT EXISTS (SELECT 1 FROM ref.resolution p WHERE p.resolution_id = c.id) LIMIT 1;
        IF gap IS NOT NULL THEN PERFORM ref.missing(format('decision %s, in the chain decision %s supersedes', gap, r.resolution_id)); END IF;
        IF EXISTS (
            WITH RECURSIVE chain AS (
                SELECT resolution_id, supersedes, held_because FROM ref.resolution
                 WHERE resolution_id = r.supersedes
                UNION
                SELECT p.resolution_id, p.supersedes, p.held_because
                  FROM ref.resolution p JOIN chain c ON p.resolution_id = c.supersedes)
            SELECT 1 FROM chain WHERE held_because = 'contradiction') THEN
            RAISE EXCEPTION USING ERRCODE = 'RD005',
                MESSAGE = format('decision %s: a model may not link what a decision held as a contradiction',
                                 r.resolution_id);
        END IF;
    END IF;
END
$$;

-- A decision's evidence, alternatives and basis belong to its transaction; its evidence was
-- retrieved, and its basis decided, no later than it. A basis that makes the decision derive
-- from a model re-checks what may not: the facts already written on it.
CREATE OR REPLACE FUNCTION ref.check_decision_parts(p_resolution_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE r ref.resolution; part record;
BEGIN
    SELECT * INTO r FROM ref.resolution WHERE resolution_id = p_resolution_id;
    IF NOT FOUND OR NOT ref.recorded_here(r.recorded_xact, r.xact_started_at) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD004',
            MESSAGE = format('decision %s is recorded, or not written yet; its evidence, alternatives and basis cannot change', p_resolution_id);
    END IF;
    FOR part IN SELECT e.source_record_id, sr.retrieved_at FROM ref.resolution_evidence e
                  LEFT JOIN ref.source_record sr USING (source_record_id)
                 WHERE e.resolution_id = p_resolution_id ORDER BY e.source_record_id LOOP
        IF part.retrieved_at IS NULL THEN PERFORM ref.missing(format('source record %s', part.source_record_id)); END IF;
        IF part.retrieved_at > r.decided_at THEN
            RAISE EXCEPTION USING ERRCODE = 'RD002',
                MESSAGE = format('source record %s was retrieved after decision %s', part.source_record_id, p_resolution_id);
        END IF;
    END LOOP;
    FOR part IN SELECT b.basis_id, p.decided_at FROM ref.resolution_basis b
                  LEFT JOIN ref.resolution p ON p.resolution_id = b.basis_id
                 WHERE b.resolution_id = p_resolution_id ORDER BY b.basis_id LOOP
        IF part.decided_at IS NULL THEN
            PERFORM ref.missing(format('decision %s, a basis of decision %s', part.basis_id, p_resolution_id));
        END IF;
        IF part.decided_at > r.decided_at THEN
            RAISE EXCEPTION USING ERRCODE = 'RD002',
                MESSAGE = format('decision %s relies on %s, decided after it', p_resolution_id, part.basis_id);
        END IF;
    END LOOP;
    IF FOUND THEN PERFORM ref.check_model_derived_facts(p_resolution_id); END IF;
END
$$;

-- A fact row of table p_table, as an insert (p_op) or a closing left it, with `known` p_known:
-- it is known from its decision's decided_at, start included; a closed range ends when a
-- decision superseding the fact's own was made, so nothing disappears without one; and the
-- decisions that date its bounds are this transaction's (no backdating).
CREATE OR REPLACE FUNCTION ref.check_fact(p_table text, p_op text, p_resolution_id bigint, p_known tstzrange) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE decided timestamptz;
BEGIN
    SELECT decided_at INTO decided FROM ref.resolution WHERE resolution_id = p_resolution_id;
    IF NOT lower_inc(p_known) OR lower(p_known) IS DISTINCT FROM decided THEN
        RAISE EXCEPTION USING ERRCODE = 'RD002',
            MESSAGE = format('ref.%s: known %s must start at decision %s''s decided_at %s (outside a backfill, write the decision first and leave known out)',
                             p_table, p_known, p_resolution_id, decided);
    END IF;
    IF upper_inc(p_known) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD002',
            MESSAGE = format('ref.%s: known %s must exclude its end', p_table, p_known);
    END IF;
    IF NOT upper_inf(p_known) AND NOT EXISTS (
            SELECT 1 FROM ref.resolution s
             WHERE s.supersedes = p_resolution_id AND s.decided_at = upper(p_known)) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD002',
            MESSAGE = format('ref.%s: known %s ends when no decision superseding %s was made',
                             p_table, p_known, p_resolution_id);
    END IF;
    -- No backdating: a fact is written in the transaction that records its decision, and closed
    -- by a decision that transaction records. A decision is dated when it is recorded (outside a
    -- backfill), so a belief starts and ends at its recording, and what an as-of query answered
    -- about an earlier moment never changes.
    IF p_op = 'INSERT' AND NOT ref.decision_recorded_here(p_resolution_id) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD011',
            MESSAGE = format('ref.%s: decision %s was recorded by another transaction; a fact is written with its decision',
                             p_table, p_resolution_id);
    END IF;
    IF NOT upper_inf(p_known) AND NOT EXISTS (
            SELECT 1 FROM ref.resolution s
             WHERE s.supersedes = p_resolution_id AND s.decided_at = upper(p_known)
               AND ref.decision_recorded_here(s.resolution_id)) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD011',
            MESSAGE = format('ref.%s: known %s is closed by a decision another transaction recorded; a fact is closed with the decision that supersedes it',
                             p_table, p_known);
    END IF;
END
$$;

-- A merge (a duplicate instrument, a successor entity) is decided by a rule or a person.
CREATE OR REPLACE FUNCTION ref.check_merge(p_table text, p_kind text, p_resolution_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE how text;
BEGIN
    IF NOT (p_table = 'instrument_succession' AND p_kind = 'duplicate'
            OR p_table = 'entity_relationship' AND p_kind = 'succeeded_by') THEN
        RETURN;
    END IF;
    SELECT method INTO how FROM ref.resolution WHERE resolution_id = p_resolution_id;
    IF NOT FOUND THEN PERFORM ref.missing(format('decision %s', p_resolution_id)); END IF;
    IF how = 'model' THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('ref.%s %s merges two records: a model may not decide it', p_table, p_kind);
    END IF;
END
$$;

-- Whether a venue sat under operating MIC `op_mic` on every day of `period`, as known at `t_at`:
-- the venue itself is that operating MIC, or its details naming it cover the whole period.
CREATE OR REPLACE FUNCTION ref.under_operating_mic(p_venue_id bigint, op_mic text, period daterange,
                                                   t_at timestamptz) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT EXISTS (SELECT 1 FROM ref.venue WHERE venue_id = p_venue_id AND mic_type = 'OPRT' AND mic = op_mic)
        OR coalesce((SELECT range_agg(d.valid) @> period
                       FROM ref.venue_detail d JOIN ref.venue op ON op.venue_id = d.operating_venue_id
                      WHERE d.venue_id = p_venue_id AND op.mic = op_mic AND d.known @> t_at), false)
$$;

-- The first moment in p_known at which, as the database then believed, the venue did not sit
-- under operating MIC op_mic on every day of `period`: the start of p_known, or a later moment
-- inside it at which the venue's details changed. NULL when it always did. A fact that names an
-- operating MIC (a ticker's scope, a series' MIC) fits at all of these moments, so a correction
-- of a segment's details cannot leave it outside without a new decision.
CREATE OR REPLACE FUNCTION ref.first_moment_off_operating_mic(p_venue_id bigint, op_mic text, period daterange,
                                                              p_known tstzrange) RETURNS timestamptz
LANGUAGE sql STABLE AS $$
    SELECT min(m.t) FROM (
        SELECT lower(p_known) AS t
        UNION SELECT lower(d.known) FROM ref.venue_detail d WHERE d.venue_id = p_venue_id
        UNION SELECT upper(d.known) FROM ref.venue_detail d WHERE d.venue_id = p_venue_id) m
    WHERE p_known @> m.t AND NOT ref.under_operating_mic(p_venue_id, op_mic, period, m.t)
$$;

-- The first moment a series link was believed while its listing's venue did not sit under the
-- series' MIC over the link's range; NULL when it always did, or the series names no MIC or the
-- venue's own.
CREATE OR REPLACE FUNCTION ref.link_off_series_mic(sl ref.series_link) RETURNS timestamptz
LANGUAGE sql STABLE AS $$
    SELECT ref.first_moment_off_operating_mic(l.venue_id, s.mic, sl.valid, sl.known)
      FROM ref.series s, ref.listing l, ref.venue v
     WHERE s.series_id = sl.series_id AND l.listing_id = sl.listing_id AND v.venue_id = l.venue_id
       AND s.mic <> v.mic
$$;

-- The feed conventions a series link needs: the series' currency read as the line's quote
-- currency, where they differ; its notation read as the instrument's class, where the notation
-- does not fit that class (ref.notation_class).
CREATE OR REPLACE FUNCTION ref.link_conventions_needed(sl ref.series_link)
RETURNS TABLE (feed text, field text, reported text, means text)
LANGUAGE sql STABLE AS $$
    SELECT s.feed, 'currency', s.currency, l.quote_currency
      FROM ref.series s JOIN ref.listing l ON l.listing_id = sl.listing_id
     WHERE s.series_id = sl.series_id AND s.currency <> l.quote_currency
    UNION ALL
    SELECT s.feed, 'notation', s.notation, i.class
      FROM ref.series s JOIN ref.instrument i ON i.instrument_id = sl.instrument_id
     WHERE s.series_id = sl.series_id AND s.notation IS NOT NULL
       AND NOT EXISTS (SELECT 1 FROM ref.notation_class nc WHERE nc.notation = s.notation AND nc.class = i.class)
$$;

-- The first moment a series link was believed while the database held no convention it needs
-- over the link's whole range: the start of the link's belief, or a later moment inside it at
-- which those conventions changed. NULL when it always held them.
CREATE OR REPLACE FUNCTION ref.link_without_convention(sl ref.series_link) RETURNS timestamptz
LANGUAGE sql STABLE AS $$
    SELECT min(m.t)
    FROM ref.link_conventions_needed(sl) n
    CROSS JOIN LATERAL (
        SELECT lower(sl.known) AS t
        UNION SELECT lower(c.known) FROM ref.feed_convention c
               WHERE c.feed = n.feed AND c.field = n.field AND c.reported = n.reported
        UNION SELECT upper(c.known) FROM ref.feed_convention c
               WHERE c.feed = n.feed AND c.field = n.field AND c.reported = n.reported) m
    WHERE sl.known @> m.t AND NOT coalesce((
        SELECT range_agg(c.valid) @> sl.valid FROM ref.feed_convention c
         WHERE c.feed = n.feed AND c.field = n.field AND c.reported = n.reported AND c.means = n.means
           AND c.known @> m.t), false)
$$;

-- The version of a series link that the commit check runs on: the row as the transaction left
-- it, not as it was first inserted, so a link written and closed in one transaction is checked
-- closed. A link is told apart by its series, range and start of belief: two rows sharing them
-- would overlap.
CREATE OR REPLACE FUNCTION ref.current_link(p_series_id bigint, p_valid daterange, p_known_from timestamptz)
RETURNS ref.series_link
LANGUAGE sql STABLE AS $$
    SELECT c.* FROM ref.series_link c
     WHERE c.series_id = p_series_id AND c.valid = p_valid AND lower(c.known) = p_known_from
     ORDER BY upper(c.known) NULLS LAST
     LIMIT 1
$$;
-- The decisions a series link relies on, as known when it was decided, that its decision does
-- not name as its basis (RD008): the ISIN's assignments to its instrument, the listing and its
-- periods, the feed conventions it applies. NULL when none is missing.
CREATE OR REPLACE FUNCTION ref.link_basis_missing(sl ref.series_link) RETURNS bigint[]
LANGUAGE sql STABLE AS $$
    WITH relied AS (
        SELECT i.resolution_id FROM ref.series s JOIN ref.identifier i ON i.scheme = 'isin' AND i.value = s.isin
         WHERE s.series_id = sl.series_id AND i.instrument_id = sl.instrument_id
           AND i.valid && sl.valid AND i.known @> lower(sl.known)
        UNION SELECT l.resolution_id FROM ref.listing l WHERE l.listing_id = sl.listing_id
        UNION SELECT p.resolution_id FROM ref.listing_period p
               WHERE p.listing_id = sl.listing_id AND p.valid && sl.valid AND p.known @> lower(sl.known)
        UNION SELECT c.resolution_id FROM ref.link_conventions_needed(sl) n
                JOIN ref.feed_convention c ON c.feed = n.feed AND c.field = n.field AND c.reported = n.reported
                                          AND c.means = n.means
               WHERE c.valid && sl.valid AND c.known @> lower(sl.known))
    SELECT array_agg(r.resolution_id ORDER BY r.resolution_id) FROM relied r
     WHERE r.resolution_id <> sl.resolution_id
       AND NOT EXISTS (SELECT 1 FROM ref.resolution_basis b
                        WHERE b.resolution_id = sl.resolution_id AND b.basis_id = r.resolution_id)
$$;

-- A link that needs a feed convention is decided by a rule, not derived from a model (RD005):
-- the first convention it needs, as text, when its decision is published otherwise; else NULL.
CREATE OR REPLACE FUNCTION ref.link_unruled_convention(sl ref.series_link) RETURNS text
LANGUAGE sql STABLE AS $$
    SELECT format('%s %s read as %s', n.field, n.reported, n.means)
      FROM ref.link_conventions_needed(sl) n
     WHERE ref.published_method(sl.resolution_id) <> 'rule'
     LIMIT 1
$$;

-- The decision of a relationship that x conflicts with (RD005): x is published as a model's and
-- the database held earlier, on a decision that was not a model's, another related instrument
-- for an overlapping range; or x is not a model's and such a model's relationship was believed
-- after it. Either way a model replaced what a rule or a person decided. NULL when none.
CREATE OR REPLACE FUNCTION ref.relationship_override_conflict(x ref.instrument_relationship) RETURNS bigint
LANGUAGE sql STABLE AS $$
    SELECT y.resolution_id FROM ref.instrument_relationship y
     WHERE y.instrument_id = x.instrument_id AND y.kind = x.kind AND y.related_id <> x.related_id
       AND y.valid && x.valid
       AND CASE WHEN ref.published_method(x.resolution_id) = 'model'
                THEN lower(y.known) < lower(x.known) AND ref.published_method(y.resolution_id) <> 'model'
                ELSE lower(y.known) > lower(x.known) AND ref.published_method(y.resolution_id) = 'model' END
     LIMIT 1
$$;

-- A basis may be written after the facts its decision justifies. When one makes a decision
-- derive from a model, what that decision and every decision relying on it wrote must still
-- allow a model: no feed convention, no link that needs a convention, no relationship that
-- replaces one a rule or a person decided.
CREATE OR REPLACE FUNCTION ref.check_model_derived_facts(p_resolution_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE bad record;
BEGIN
    IF ref.published_method(p_resolution_id) IS DISTINCT FROM 'model' THEN RETURN; END IF;
    WITH RECURSIVE derived AS (
        SELECT p_resolution_id AS id
        UNION
        SELECT b.resolution_id FROM ref.resolution_basis b JOIN derived d ON b.basis_id = d.id)
    SELECT x.tbl, x.resolution_id INTO bad FROM (
        SELECT 'feed convention' AS tbl, c.resolution_id FROM ref.feed_convention c JOIN derived d ON c.resolution_id = d.id
        UNION ALL
        SELECT 'series link', sl.resolution_id FROM ref.series_link sl JOIN derived d ON sl.resolution_id = d.id
         WHERE ref.link_unruled_convention(sl) IS NOT NULL
        UNION ALL
        SELECT 'instrument relationship', r.resolution_id FROM ref.instrument_relationship r JOIN derived d ON r.resolution_id = d.id
         WHERE ref.relationship_override_conflict(r) IS NOT NULL) x
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('decision %s derives from a model through its basis, so the %s of decision %s may not stand',
                             p_resolution_id, bad.tbl, bad.resolution_id);
    END IF;
END
$$;

-- A ticker or trading-line id is scoped by the operating MIC of the listing's venue, over the
-- identifier's whole valid range, at every moment it is believed. A later correction of the
-- venue's details is checked from the other side (ref.check_venue).
CREATE OR REPLACE FUNCTION ref.check_identifier_scope(p_identifier_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE i ref.identifier; v bigint; m timestamptz;
BEGIN
    SELECT * INTO i FROM ref.identifier WHERE identifier_id = p_identifier_id;   -- as it now stands
    SELECT venue_id INTO v FROM ref.listing WHERE listing_id = i.listing_id;
    IF NOT FOUND THEN PERFORM ref.missing(format('listing %s', i.listing_id)); END IF;
    m := ref.first_moment_off_operating_mic(v, i.scope, i.valid, i.known);
    IF m IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD007',
            MESSAGE = format('%s %s: as known at %s, listing %s was not under operating MIC %s throughout %s',
                             i.scheme, i.value, m, i.listing_id, i.scope, i.valid);
    END IF;
END
$$;

-- A series link agrees with the feed's key over its whole valid range: the instrument holds the
-- series' ISIN; an off-venue MIC has no listing and any other has one; the listing is on that
-- MIC, or on a segment under it throughout, at every moment the link is believed; a currency or
-- a notation that does not fit is linked only by a rule, under a recorded feed convention held
-- at every moment the link is believed; and the decision names what it relied on as its basis.
-- Each input written later is checked from its side, over every link that relies on it
-- (ref.check_venue, ref.check_conventions, ref.check_listing, ref.check_isin,
-- ref.check_model_derived_facts).
CREATE OR REPLACE FUNCTION ref.check_link(p_series_id bigint, p_valid daterange, p_known_from timestamptz) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE cur ref.series_link := ref.current_link(p_series_id, p_valid, p_known_from);
        s ref.series; l ref.listing; v ref.venue; m timestamptz; what text; missing bigint[];
BEGIN
    IF NOT EXISTS (SELECT 1 FROM ref.resolution WHERE resolution_id = cur.resolution_id) THEN
        PERFORM ref.missing(format('decision %s', cur.resolution_id));
    END IF;
    SELECT * INTO s FROM ref.series WHERE series_id = cur.series_id;
    IF NOT FOUND THEN PERFORM ref.missing(format('series %s', cur.series_id)); END IF;
    IF NOT EXISTS (SELECT 1 FROM ref.instrument WHERE instrument_id = cur.instrument_id) THEN
        PERFORM ref.missing(format('instrument %s', cur.instrument_id));
    END IF;
    IF s.mic IN ('XOFF', 'XXXX') THEN
        IF cur.listing_id IS NOT NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'RD006',
                MESSAGE = format('series %s: MIC %s is off-venue and has no listing', s.series_id, s.mic);
        END IF;
    ELSIF cur.listing_id IS NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD006',
            MESSAGE = format('series %s: a series on a venue (%s) needs its listing', s.series_id, s.mic);
    ELSE
        SELECT * INTO l FROM ref.listing WHERE listing_id = cur.listing_id;
        IF NOT FOUND THEN PERFORM ref.missing(format('listing %s', cur.listing_id)); END IF;
        SELECT * INTO v FROM ref.venue WHERE venue_id = l.venue_id;
        IF NOT FOUND THEN PERFORM ref.missing(format('venue %s', l.venue_id)); END IF;
        m := ref.link_off_series_mic(cur);
        IF m IS NOT NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'RD006',
                MESSAGE = format('series %s: as known at %s, listing %s is not on %s, nor under it throughout %s',
                                 s.series_id, m, l.listing_id, s.mic, cur.valid);
        END IF;
    END IF;
    what := ref.link_unruled_convention(cur);
    IF what IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('series %s: %s needs a rule, not derived from a model, under a recorded feed convention',
                             s.series_id, what);
    END IF;
    m := ref.link_without_convention(cur);
    IF m IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('series %s: as known at %s, no recorded feed convention covers %s for its %s and %s',
                             s.series_id, m, cur.valid, s.currency, s.notation);
    END IF;
    missing := ref.link_basis_missing(cur);
    IF missing IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD008',
            MESSAGE = format('series %s: decision %s must name decisions %s as its basis',
                             s.series_id, cur.resolution_id, missing);
    END IF;
END
$$;

-- A venue's details, as corrected (a segment moved to another operating MIC, a period changed),
-- leave every ticker, trading-line id and series link on its lines under the operating MIC it
-- names, at every moment it is believed: a correction re-decides, in the same transaction, those
-- it moves.
CREATE OR REPLACE FUNCTION ref.check_venue(p_venue_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE bad record;
BEGIN
    SELECT i.scheme, i.value, i.scope, i.listing_id, x.m INTO bad
      FROM ref.identifier i JOIN ref.listing l ON l.listing_id = i.listing_id
     CROSS JOIN LATERAL (SELECT ref.first_moment_off_operating_mic(l.venue_id, i.scope, i.valid, i.known) AS m) x
     WHERE l.venue_id = p_venue_id AND i.scheme IN ('ticker', 'venue_line') AND x.m IS NOT NULL
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION USING ERRCODE = 'RD007',
            MESSAGE = format('venue %s: as known at %s, %s %s of listing %s is no longer under operating MIC %s; re-decide it with the correction',
                             p_venue_id, bad.m, bad.scheme, bad.value, bad.listing_id, bad.scope);
    END IF;
    SELECT sl.series_id, sl.listing_id, x.m INTO bad
      FROM ref.series_link sl JOIN ref.listing l ON l.listing_id = sl.listing_id
     CROSS JOIN LATERAL (SELECT ref.link_off_series_mic(sl) AS m) x
     WHERE l.venue_id = p_venue_id AND x.m IS NOT NULL
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION USING ERRCODE = 'RD006',
            MESSAGE = format('venue %s: as known at %s, listing %s is no longer under the MIC of series %s; re-decide its link with the correction',
                             p_venue_id, bad.m, bad.listing_id, bad.series_id);
    END IF;
END
$$;

-- A feed's conventions for one reported value, as corrected (closed, narrowed), leave every
-- series link that needs them covered at every moment the link is believed: a correction
-- re-decides, in the same transaction, the links it no longer covers. A convention written after
-- a link that relied on it is named in the link's basis.
CREATE OR REPLACE FUNCTION ref.check_conventions(p_feed text, p_field text, p_reported text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE bad record;
BEGIN
    SELECT sl.series_id, ref.link_without_convention(sl) AS m, ref.link_basis_missing(sl) AS missing INTO bad
      FROM ref.series_link sl JOIN ref.series s ON s.series_id = sl.series_id
     WHERE s.feed = p_feed
       AND CASE p_field WHEN 'currency' THEN s.currency ELSE s.notation END = p_reported
       AND (ref.link_without_convention(sl) IS NOT NULL OR ref.link_basis_missing(sl) IS NOT NULL)
     LIMIT 1;
    IF bad.m IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('feed %s: as known at %s, series %s is linked without a convention for its %s %s; re-decide its link with the correction',
                             p_feed, bad.m, bad.series_id, p_field, p_reported);
    ELSIF bad.missing IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD008',
            MESSAGE = format('feed %s: the link of series %s must name decisions %s as its basis',
                             p_feed, bad.series_id, bad.missing);
    END IF;
END
$$;

-- At every moment the database's belief changed, each link it then held to the listing lies
-- within the periods it then held for that listing: a listing corrected without its links (or a
-- link reaching past the listing) is refused. A period written (p_period) after a link that
-- relied on it is named in the link's basis.
CREATE OR REPLACE FUNCTION ref.check_listing(p_listing_id bigint, p_period boolean) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE t timestamptz; bad bigint; missing bigint[];
BEGIN
    FOR t IN SELECT b FROM (
                 SELECT lower(known) AS b FROM ref.series_link WHERE listing_id = p_listing_id
                 UNION SELECT upper(known) FROM ref.series_link WHERE listing_id = p_listing_id
                 UNION SELECT lower(known) FROM ref.listing_period WHERE listing_id = p_listing_id
                 UNION SELECT upper(known) FROM ref.listing_period WHERE listing_id = p_listing_id) x
             WHERE b IS NOT NULL LOOP
        SELECT sl.series_id INTO bad FROM ref.series_link sl
         WHERE sl.listing_id = p_listing_id AND sl.known @> t
           AND NOT coalesce((SELECT range_agg(p.valid) @> sl.valid FROM ref.listing_period p
                              WHERE p.listing_id = p_listing_id AND p.known @> t), false)
         LIMIT 1;
        IF bad IS NOT NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'RD006',
                MESSAGE = format('as known at %s, series %s reaches outside the periods of listing %s',
                                 t, bad, p_listing_id);
        END IF;
    END LOOP;
    IF NOT p_period THEN RETURN; END IF;
    SELECT sl.series_id, ref.link_basis_missing(sl) INTO bad, missing FROM ref.series_link sl
     WHERE sl.listing_id = p_listing_id AND ref.link_basis_missing(sl) IS NOT NULL LIMIT 1;
    IF missing IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD008',
            MESSAGE = format('listing %s: the link of series %s must name decisions %s as its basis',
                             p_listing_id, bad, missing);
    END IF;
END
$$;

-- At every moment the database's belief changed, each link of a series keyed by the ISIN went to
-- an instrument the database then held to have that ISIN over the link's whole range: an ISIN's
-- assignment corrected without re-deciding the links over it is refused. An assignment written
-- after a link that relied on it is named in the link's basis.
CREATE OR REPLACE FUNCTION ref.check_isin(p_isin text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE t timestamptz; bad bigint; missing bigint[];
BEGIN
    FOR t IN SELECT b FROM (
                 SELECT lower(known) AS b FROM ref.identifier WHERE scheme = 'isin' AND value = p_isin
                 UNION SELECT upper(known) FROM ref.identifier WHERE scheme = 'isin' AND value = p_isin
                 UNION SELECT lower(sl.known) FROM ref.series_link sl JOIN ref.series s USING (series_id) WHERE s.isin = p_isin
                 UNION SELECT upper(sl.known) FROM ref.series_link sl JOIN ref.series s USING (series_id) WHERE s.isin = p_isin) x
             WHERE b IS NOT NULL LOOP
        SELECT sl.series_id INTO bad FROM ref.series_link sl JOIN ref.series s USING (series_id)
         WHERE s.isin = p_isin AND sl.known @> t
           AND NOT coalesce((SELECT range_agg(i.valid) @> sl.valid FROM ref.identifier i
                              WHERE i.scheme = 'isin' AND i.value = p_isin AND i.instrument_id = sl.instrument_id
                                AND i.known @> t), false)
         LIMIT 1;
        IF bad IS NOT NULL THEN
            RAISE EXCEPTION USING ERRCODE = 'RD006',
                MESSAGE = format('as known at %s, series %s is linked to an instrument that does not hold ISIN %s over the link',
                                 t, bad, p_isin);
        END IF;
    END LOOP;
    SELECT sl.series_id, ref.link_basis_missing(sl) INTO bad, missing
      FROM ref.series_link sl JOIN ref.series s USING (series_id)
     WHERE s.isin = p_isin AND ref.link_basis_missing(sl) IS NOT NULL LIMIT 1;
    IF missing IS NOT NULL THEN
        RAISE EXCEPTION USING ERRCODE = 'RD008',
            MESSAGE = format('ISIN %s: the link of series %s must name decisions %s as its basis', p_isin, bad, missing);
    END IF;
END
$$;

-- A feed convention comes from a rule or a person, never from a model, directly or through its
-- basis (a basis added later: ref.check_model_derived_facts), and cites a venue's or a
-- specification's record as evidence.
CREATE OR REPLACE FUNCTION ref.check_convention_source(p_resolution_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM ref.resolution WHERE resolution_id = p_resolution_id) THEN
        PERFORM ref.missing(format('decision %s', p_resolution_id));
    END IF;
    IF ref.published_method(p_resolution_id) = 'model' THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('feed convention of decision %s derives from a model', p_resolution_id);
    END IF;
    IF NOT EXISTS (SELECT 1 FROM ref.resolution_evidence e
                     JOIN ref.source_record sr USING (source_record_id) JOIN ref.source so USING (source)
                    WHERE e.resolution_id = p_resolution_id AND so.kind IN ('venue', 'specification')) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('feed convention of decision %s cites no venue or specification record', p_resolution_id);
    END IF;
END
$$;

-- Terms sit only on an instrument of a class they apply to (ref.terms_class).
CREATE OR REPLACE FUNCTION ref.check_terms(p_table text, p_instrument_id bigint) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE cls text;
BEGIN
    SELECT class INTO cls FROM ref.instrument WHERE instrument_id = p_instrument_id;
    IF NOT FOUND THEN PERFORM ref.missing(format('instrument %s', p_instrument_id)); END IF;
    IF NOT EXISTS (SELECT 1 FROM ref.terms_class WHERE terms = p_table AND class = cls) THEN
        RAISE EXCEPTION USING ERRCODE = 'RD010',
            MESSAGE = format('ref.%s does not apply to instrument %s of class %s', p_table, p_instrument_id, cls);
    END IF;
END
$$;

-- A model never replaces an instrument relationship that a rule or a person decided
-- (ref.relationship_override_conflict), whichever of the two was written first; a rule or a
-- person may correct it. Checked over all of one instrument's relationships of one kind.
CREATE OR REPLACE FUNCTION ref.check_relationships(p_instrument_id bigint, p_kind text) RETURNS void
LANGUAGE plpgsql AS $$
DECLARE bad record;
BEGIN
    SELECT x.resolution_id INTO bad FROM ref.instrument_relationship x
     WHERE x.instrument_id = p_instrument_id AND x.kind = p_kind
       AND NOT EXISTS (SELECT 1 FROM ref.resolution r WHERE r.resolution_id = x.resolution_id)
     LIMIT 1;
    IF FOUND THEN PERFORM ref.missing(format('decision %s', bad.resolution_id)); END IF;
    SELECT x.resolution_id AS mine, ref.relationship_override_conflict(x) AS other INTO bad
      FROM ref.instrument_relationship x
     WHERE x.instrument_id = p_instrument_id AND x.kind = p_kind AND ref.relationship_override_conflict(x) IS NOT NULL
     LIMIT 1;
    IF FOUND THEN
        RAISE EXCEPTION USING ERRCODE = 'RD005',
            MESSAGE = format('instrument %s %s: decisions %s and %s: one derives from a model and would replace what the other, a rule''s or a person''s, decided',
                             p_instrument_id, p_kind, bad.mine, bad.other);
    END IF;
END
$$;

-- The entries of the given kinds that one row stands for in the queue: the row as written (r),
-- by an INSERT or an UPDATE (p_op) on table p_table, with its `valid` and `known` where an entry
-- needs them. The kinds, and what each validates:
--   decision           a decision (ref.check_decision)
--   parts              a decision's evidence, alternatives and basis (ref.check_decision_parts)
--   fact               the row's times, as written (ref.check_fact)
--   merge              a merge's decision (ref.check_merge)
--   terms              terms against their instrument's class (ref.check_terms)
--   relationships      an instrument's relationships of one kind (ref.check_relationships)
--   isin, link_isin    the links over an ISIN; link_isin names it by a series (ref.check_isin)
--   scope              a ticker's or trading-line id's operating MIC (ref.check_identifier_scope)
--   link               a new series link (ref.check_link)
--   listing            the links over a listing (ref.check_listing)
--   venue              the tickers and links on a venue's lines (ref.check_venue)
--   convention_source  a feed convention's decision (ref.check_convention_source)
--   conventions        the links that need one feed's conventions (ref.check_conventions)
CREATE OR REPLACE FUNCTION ref.row_entries(p_kinds text[], p_table text, p_op text, r jsonb,
                                           p_valid daterange, p_known tstzrange)
RETURNS TABLE (kind text, key jsonb, valid daterange, known tstzrange)
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE a text; ins boolean := p_op = 'INSERT';
BEGIN
    FOREACH a IN ARRAY p_kinds LOOP
        kind := a; key := NULL; valid := 'empty'; known := 'empty';
        CASE a
        WHEN 'decision', 'parts' THEN key := jsonb_build_object('resolution_id', r->'resolution_id');
        WHEN 'fact' THEN
            key := jsonb_build_object('table', p_table, 'op', p_op, 'resolution_id', r->'resolution_id');
            known := p_known;
        WHEN 'merge' THEN
            IF ins THEN key := jsonb_build_object('table', p_table, 'kind', r->'kind', 'resolution_id', r->'resolution_id'); END IF;
        WHEN 'terms' THEN
            IF ins THEN key := jsonb_build_object('table', p_table, 'instrument_id', r->'instrument_id'); END IF;
        WHEN 'relationships' THEN
            IF ins THEN key := jsonb_build_object('instrument_id', r->'instrument_id', 'kind', r->'kind'); END IF;
        WHEN 'isin' THEN
            IF r->>'scheme' = 'isin' THEN key := jsonb_build_object('isin', r->'value'); END IF;
        WHEN 'scope' THEN
            IF ins AND r->>'scheme' IN ('ticker', 'venue_line') THEN
                key := jsonb_build_object('identifier_id', r->'identifier_id');
            END IF;
        WHEN 'link' THEN    -- told apart by its series, range and start of belief (ref.current_link)
            IF ins THEN key := jsonb_build_object('series_id', r->'series_id'); valid := p_valid; known := p_known; END IF;
        WHEN 'link_isin' THEN key := jsonb_build_object('series_id', r->'series_id');
        WHEN 'listing' THEN    -- a new period also asks for the basis of the links over it
            IF r->>'listing_id' IS NOT NULL THEN
                key := jsonb_build_object('listing_id', r->'listing_id',
                                          'period', p_table = 'listing_period' AND ins);
            END IF;
        WHEN 'venue' THEN key := jsonb_build_object('venue_id', r->'venue_id');
        WHEN 'convention_source' THEN
            IF ins THEN key := jsonb_build_object('resolution_id', r->'resolution_id'); END IF;
        WHEN 'conventions' THEN
            key := jsonb_build_object('feed', r->'feed', 'field', r->'field', 'reported', r->'reported');
        END CASE;
        IF key IS NOT NULL THEN RETURN NEXT; END IF;
    END LOOP;
END
$$;

-- Adds a row's entries to the queue, at the end of each statement. Its arguments, set in the
-- wiring below, are the kinds the table's rows stand for. Runs as this schema's owner, the only
-- role that may write the queue.
CREATE OR REPLACE FUNCTION ref.queue_check() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE v daterange; k tstzrange; row_no bigint;
BEGIN
    IF TG_TABLE_SCHEMA <> 'ref' THEN    -- it acts as the owner: only on ref's own tables
        RAISE EXCEPTION USING ERRCODE = 'insufficient_privilege',
            MESSAGE = format('the commit check runs only on the tables of schema ref, not on %I.%I', TG_TABLE_SCHEMA, TG_TABLE_NAME);
    END IF;
    row_no := nextval('ref.pending_check_row');
    -- Read as typed values, never through text; only a table that has the column is asked.
    IF 'link' = ANY (TG_ARGV) THEN v := NEW.valid; END IF;
    IF 'fact' = ANY (TG_ARGV) THEN k := NEW.known; END IF;
    INSERT INTO ref.pending_check (xact, row_seq, kind, key, valid, known)
    SELECT pg_current_xact_id(), row_no, e.kind, e.key, e.valid, e.known
      FROM ref.row_entries(TG_ARGV, TG_TABLE_NAME, TG_OP, to_jsonb(NEW), v, k) e
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END
$$;

-- The locks an entry of the queue is validated under: whatever a concurrent writer could be
-- changing that its own check reads, so that a check run early by name is covered too. A
-- concurrent writer's check over the same ISIN, listing, venue, feed convention or instrument
-- relationship takes the same lock, so one waits for the other and then, in READ COMMITTED,
-- reads what it committed. Reads only rows that never change (series,
-- listings, venues, instruments, notation_class), so the locks are known before any is taken.
CREATE OR REPLACE FUNCTION ref.check_lock_keys(e ref.pending_check) RETURNS SETOF text
LANGUAGE plpgsql STABLE AS $$
DECLARE cur ref.series_link; s ref.series; l ref.listing; v ref.venue; n record;
BEGIN
    CASE e.kind
    WHEN 'isin' THEN RETURN NEXT 'ref.isin:' || (e.key->>'isin');
    WHEN 'link_isin' THEN
        SELECT * INTO s FROM ref.series WHERE series_id = (e.key->>'series_id')::bigint;
        IF NOT FOUND THEN PERFORM ref.missing(format('series %s', e.key->>'series_id')); END IF;
        RETURN NEXT 'ref.isin:' || s.isin;
    WHEN 'listing' THEN RETURN NEXT 'ref.listing:' || (e.key->>'listing_id');
    WHEN 'venue' THEN RETURN NEXT 'ref.venue:' || (e.key->>'venue_id');
    WHEN 'conventions' THEN
        RETURN NEXT format('ref.feed_convention:%s:%s:%s', e.key->>'feed', e.key->>'field', e.key->>'reported');
    WHEN 'relationships' THEN
        RETURN NEXT format('ref.instrument_relationship:%s:%s', e.key->>'instrument_id', e.key->>'kind');
    WHEN 'scope' THEN
        SELECT l2.* INTO l FROM ref.identifier i JOIN ref.listing l2 ON l2.listing_id = i.listing_id
         WHERE i.identifier_id = (e.key->>'identifier_id')::bigint;
        IF NOT FOUND THEN
            PERFORM ref.missing(format('listing %s', (SELECT listing_id FROM ref.identifier
                                                       WHERE identifier_id = (e.key->>'identifier_id')::bigint)));
        END IF;
        RETURN NEXT 'ref.venue:' || l.venue_id;
    WHEN 'link' THEN
        -- Its ISIN's assignments and its listing's periods, which its basis relies on; the venue's
        -- details, when the series names another MIC than the line's; the conventions it needs.
        cur := ref.current_link((e.key->>'series_id')::bigint, e.valid, lower(e.known));
        SELECT * INTO s FROM ref.series WHERE series_id = cur.series_id;
        IF NOT FOUND THEN PERFORM ref.missing(format('series %s', cur.series_id)); END IF;
        -- The conventions it needs follow from its instrument's class.
        IF NOT EXISTS (SELECT 1 FROM ref.instrument WHERE instrument_id = cur.instrument_id) THEN
            PERFORM ref.missing(format('instrument %s', cur.instrument_id));
        END IF;
        RETURN NEXT 'ref.isin:' || s.isin;
        IF cur.listing_id IS NOT NULL THEN
            RETURN NEXT 'ref.listing:' || cur.listing_id;
            SELECT * INTO l FROM ref.listing WHERE listing_id = cur.listing_id;
            IF NOT FOUND THEN PERFORM ref.missing(format('listing %s', cur.listing_id)); END IF;
            SELECT * INTO v FROM ref.venue WHERE venue_id = l.venue_id;
            IF NOT FOUND THEN PERFORM ref.missing(format('venue %s', l.venue_id)); END IF;
            IF s.mic IS NOT NULL AND s.mic <> v.mic THEN RETURN NEXT 'ref.venue:' || l.venue_id; END IF;
        END IF;
        FOR n IN SELECT * FROM ref.link_conventions_needed(cur) LOOP
            RETURN NEXT format('ref.feed_convention:%s:%s:%s', n.feed, n.field, n.reported);
        END LOOP;
    ELSE NULL;
    END CASE;
END
$$;

-- The rows an entry's locks are worked out from that this transaction cannot see, as
-- [{"table": …, "id": …}]: a series, an instrument, a listing or its venue, not written yet, or
-- written by a transaction not committed. ref.check_lock_keys would raise for them. An entry with
-- such rows stays unlocked until it has none, or until its own check runs and fails for them.
CREATE OR REPLACE FUNCTION ref.check_lock_missing(e ref.pending_check) RETURNS jsonb
LANGUAGE plpgsql STABLE AS $$
DECLARE cur ref.series_link; l ref.listing; out jsonb := '[]';
BEGIN
    CASE e.kind
    WHEN 'link_isin' THEN
        IF NOT EXISTS (SELECT 1 FROM ref.series WHERE series_id = (e.key->>'series_id')::bigint) THEN
            out := out || jsonb_build_object('table', 'series', 'id', e.key->'series_id');
        END IF;
    WHEN 'scope' THEN
        SELECT l2.* INTO l FROM ref.identifier i JOIN ref.listing l2 ON l2.listing_id = i.listing_id
         WHERE i.identifier_id = (e.key->>'identifier_id')::bigint;
        IF NOT FOUND THEN
            out := out || jsonb_build_object('table', 'listing', 'id', (SELECT listing_id FROM ref.identifier
                                              WHERE identifier_id = (e.key->>'identifier_id')::bigint));
        END IF;
    WHEN 'link' THEN
        cur := ref.current_link((e.key->>'series_id')::bigint, e.valid, lower(e.known));
        IF NOT EXISTS (SELECT 1 FROM ref.series WHERE series_id = cur.series_id) THEN
            out := out || jsonb_build_object('table', 'series', 'id', cur.series_id);
        END IF;
        IF NOT EXISTS (SELECT 1 FROM ref.instrument WHERE instrument_id = cur.instrument_id) THEN
            out := out || jsonb_build_object('table', 'instrument', 'id', cur.instrument_id);
        END IF;
        IF cur.listing_id IS NOT NULL THEN
            SELECT * INTO l FROM ref.listing WHERE listing_id = cur.listing_id;
            IF NOT FOUND THEN
                out := out || jsonb_build_object('table', 'listing', 'id', cur.listing_id);
            ELSIF NOT EXISTS (SELECT 1 FROM ref.venue WHERE venue_id = l.venue_id) THEN
                out := out || jsonb_build_object('table', 'venue', 'id', l.venue_id);
            END IF;
        END IF;
    ELSE NULL;
    END CASE;
    RETURN out;
END
$$;

-- Whether this transaction wrote every row of p_rows (as ref.check_lock_missing lists them) at
-- its top level, rather than another transaction that committed since.
CREATE OR REPLACE FUNCTION ref.written_here(p_rows jsonb) RETURNS boolean
LANGUAGE sql STABLE AS $$
    SELECT coalesce(bool_and(CASE x->>'table'
        WHEN 'series' THEN (SELECT t.xmin = xid(pg_current_xact_id()) FROM ref.series t WHERE t.series_id = (x->>'id')::bigint)
        WHEN 'instrument' THEN (SELECT t.xmin = xid(pg_current_xact_id()) FROM ref.instrument t WHERE t.instrument_id = (x->>'id')::bigint)
        WHEN 'listing' THEN (SELECT t.xmin = xid(pg_current_xact_id()) FROM ref.listing t WHERE t.listing_id = (x->>'id')::bigint)
        WHEN 'venue' THEN (SELECT t.xmin = xid(pg_current_xact_id()) FROM ref.venue t WHERE t.venue_id = (x->>'id')::bigint)
    END), true)
    FROM jsonb_array_elements(p_rows) x
$$;

-- The commit check. One function, wired as the deferred constraint triggers g90_<check> (below),
-- each of which validates the kinds of entries its arguments name. It fires once for each row
-- written, at commit, and
--   1. finds the entries of those kinds that its row stands for (ref.row_entries) still in the
--      queue; none, when another row's firing has validated them already;
--   2. when one of them is not locked yet, locks what the entries not locked yet of its row, and
--      of every row written after it, are validated under (ref.check_lock_keys), each key once,
--      in ascending order of its 64-bit lock id. Its own entries fail for a row they need that is
--      not written yet; another row's entry in that state stays unlocked (ref.check_lock_missing)
--      until a later run, so a check run early is not refused for what it does not check. At
--      commit, every row being written, the first firing finds every entry and takes every lock,
--      so two writers checking at commit take their locks in the same order and never deadlock
--      on them;
--   3. takes its entries from the queue (a failure puts them back: the error undoes the statement,
--      or the transaction) and validates each, in the order written, on the rows as they now
--      stand.
-- Run early (SET CONSTRAINTS ALL IMMEDIATE, or one check by name), it locks and validates what is
-- queued so far, and a row written later queues again what it touches. Runs as this schema's
-- owner, the only role that may write the queue, with a fixed search_path.
CREATE OR REPLACE FUNCTION ref.run_checks() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE me xid8 := pg_current_xact_id(); v daterange; k tstzrange; x record;
        e ref.pending_check; taken ref.pending_check[] := '{}'; low bigint; lock_id bigint; is_late boolean;
        v_isin text;
BEGIN
    IF TG_TABLE_SCHEMA <> 'ref' THEN    -- it acts as the owner: only on ref's own tables
        RAISE EXCEPTION USING ERRCODE = 'insufficient_privilege',
            MESSAGE = format('the commit check runs only on the tables of schema ref, not on %I.%I', TG_TABLE_SCHEMA, TG_TABLE_NAME);
    END IF;
    IF 'link' = ANY (TG_ARGV) THEN v := NEW.valid; END IF;
    IF 'fact' = ANY (TG_ARGV) OR 'link' = ANY (TG_ARGV) THEN k := NEW.known; END IF;
    -- One delete by the whole key per entry: the queue's index holds every entry the transaction
    -- wrote, validated ones included until it ends, so nothing here may scan it.
    FOR x IN SELECT * FROM ref.row_entries(TG_ARGV, TG_TABLE_NAME, TG_OP, to_jsonb(NEW), v, k) LOOP
        DELETE FROM ref.pending_check q
         WHERE q.xact = me AND q.kind = x.kind AND q.key = x.key AND q.valid = x.valid AND q.known = x.known
        RETURNING q.* INTO e;
        IF FOUND THEN
            taken := taken || e;
            IF NOT e.locked THEN low := least(low, e.row_seq); END IF;
        END IF;
    END LOOP;
    IF taken = '{}' THEN RETURN NULL; END IF;
    PERFORM ref.require_read_committed();
    -- A lock phase locks the entries of every row from the lowest of its own on, and rows fire in
    -- the order they were written, so when an entry of this row is not locked, none of a row
    -- written before is either, unless only some checks were run early by name. The scan starts
    -- there: below lie the entries earlier phases locked, which the index keeps until the
    -- transaction ends.
    IF low IS NOT NULL THEN
        -- Entries with rows this run cannot see wait for a later run, noting which rows.
        UPDATE ref.pending_check p SET waiting = ref.check_lock_missing(p)
         WHERE p.xact = me AND NOT p.locked AND p.waiting IS NULL AND p.row_seq >= low
           AND ref.check_lock_missing(p) <> '[]';
        FOR lock_id, is_late IN
            WITH fresh AS (UPDATE ref.pending_check p SET locked = true
                            WHERE p.xact = me AND NOT p.locked AND p.row_seq >= low
                              AND ref.check_lock_missing(p) = '[]'
                            RETURNING p.*),
                 todo AS (SELECT ROW(f.seq, f.xact, f.row_seq, f.kind, f.key, f.valid, f.known, f.locked, f.waiting)::ref.pending_check AS t
                            FROM fresh f
                          UNION ALL
                          SELECT t FROM unnest(taken) t WHERE NOT t.locked),
                 marked AS (SELECT t, (t).waiting IS NOT NULL AND NOT ref.written_here((t).waiting) AS late FROM todo)
            SELECT hashtextextended(lk, 0), bool_and(marked.late)
              FROM marked, LATERAL ref.check_lock_keys(marked.t) lk
             GROUP BY 1 ORDER BY bool_and(marked.late), 1 LOOP
            IF NOT is_late THEN
                PERFORM pg_advisory_xact_lock(lock_id);
            -- A lock found only because another transaction committed a row after this one began
            -- locking: waiting for it could close a cycle with a writer that took it in order, so
            -- it is taken now or never.
            ELSIF NOT pg_try_advisory_xact_lock(lock_id) THEN
                RAISE EXCEPTION USING ERRCODE = 'serialization_failure',
                    MESSAGE = 'a row this transaction relies on was committed by another while its checks were locking, and a lock it then needs is held; retry the transaction';
            END IF;
        END LOOP;
    END IF;
    FOR e IN SELECT * FROM unnest(taken) ORDER BY seq LOOP
        CASE e.kind
        WHEN 'decision' THEN PERFORM ref.check_decision((e.key->>'resolution_id')::bigint);
        WHEN 'parts' THEN PERFORM ref.check_decision_parts((e.key->>'resolution_id')::bigint);
        WHEN 'fact' THEN PERFORM ref.check_fact(e.key->>'table', e.key->>'op', (e.key->>'resolution_id')::bigint, e.known);
        WHEN 'merge' THEN PERFORM ref.check_merge(e.key->>'table', e.key->>'kind', (e.key->>'resolution_id')::bigint);
        WHEN 'terms' THEN PERFORM ref.check_terms(e.key->>'table', (e.key->>'instrument_id')::bigint);
        WHEN 'convention_source' THEN PERFORM ref.check_convention_source((e.key->>'resolution_id')::bigint);
        WHEN 'relationships' THEN PERFORM ref.check_relationships((e.key->>'instrument_id')::bigint, e.key->>'kind');
        WHEN 'isin' THEN PERFORM ref.check_isin(e.key->>'isin');
        WHEN 'link_isin' THEN
            SELECT s.isin INTO v_isin FROM ref.series s WHERE s.series_id = (e.key->>'series_id')::bigint;
            IF NOT FOUND THEN PERFORM ref.missing(format('series %s', e.key->>'series_id')); END IF;
            PERFORM ref.check_isin(v_isin);
        WHEN 'listing' THEN PERFORM ref.check_listing((e.key->>'listing_id')::bigint, (e.key->>'period')::boolean);
        WHEN 'link' THEN PERFORM ref.check_link((e.key->>'series_id')::bigint, e.valid, lower(e.known));
        WHEN 'scope' THEN PERFORM ref.check_identifier_scope((e.key->>'identifier_id')::bigint);
        WHEN 'venue' THEN PERFORM ref.check_venue((e.key->>'venue_id')::bigint);
        WHEN 'conventions' THEN PERFORM ref.check_conventions(e.key->>'feed', e.key->>'field', e.key->>'reported');
        END CASE;
    END LOOP;
    RETURN NULL;
END
$$;
-- Both run as the owner, so nobody else may put them on a table: by default every role could,
-- on a table of its own (a temporary one, say), and run its own code through them as the owner.
REVOKE EXECUTE ON FUNCTION ref.queue_check(), ref.run_checks() FROM PUBLIC;

-- Foreign keys and the "one at a time" (exclusion) constraints are deferred to commit like the
-- guards, so a fact may come before its anchor, a corrected row before the closing of the row it
-- replaces, a decision before its evidence and basis. (A fact comes after its decision outside a
-- backfill: the database dates the decision when it is recorded, so its `known` is not known
-- before; inside one, the decision's date is given and the fact may state it.) Kept apart from the tables, so that running this file again makes an older
-- schema's constraints deferrable too. (Primary keys and unique keys stay immediate: foreign keys
-- reference them, which PostgreSQL allows only for immediate ones.)
DO $$
DECLARE c record;
BEGIN
    FOR c IN SELECT con.conrelid::regclass AS tbl, con.conname, con.contype, pg_get_constraintdef(con.oid) AS def
               FROM pg_constraint con
              WHERE con.connamespace = 'ref'::regnamespace AND con.contype IN ('f', 'x') AND NOT con.condeferrable LOOP
        IF c.contype = 'f' THEN
            EXECUTE format('ALTER TABLE %s ALTER CONSTRAINT %I DEFERRABLE INITIALLY DEFERRED', c.tbl, c.conname);
        ELSE
            EXECUTE format('ALTER TABLE %s DROP CONSTRAINT %I, ADD CONSTRAINT %I %s DEFERRABLE INITIALLY DEFERRED',
                           c.tbl, c.conname, c.conname, c.def);
        END IF;
    END LOOP;
END
$$;

-- The writer role. The guards are triggers, which the owner of a table or a function, or a
-- superuser, can switch off (ALTER TABLE ... DISABLE TRIGGER, a replaced trigger function,
-- session_replication_role). Loaders and services log in as a role that is none of these and is
-- a member of ref_writer (GRANT ref_writer TO <login role>). ref_writer reads everything in
-- `ref`; inserts sources, source records, decisions and their parts, backfills, anchors, series
-- and facts; and closes a fact (UPDATE of `known` only). It cannot update or delete anything
-- else, truncate, change the vocabularies (classes, notations, terms, roles, identifier
-- schemes), create anything in `ref`, or alter what is there. Applying this file creates the
-- role when it is missing (which needs CREATEROLE), takes all its privileges away, and grants
-- them back, after the wiring, only to a role that cannot switch the guards off
-- (ref.writer_role_unsafe): a refused role is left with none, whether or not the file stops at
-- the first error.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'ref_writer') THEN
        CREATE ROLE ref_writer NOLOGIN;
    END IF;
END
$$;
REVOKE ALL ON ALL TABLES IN SCHEMA ref FROM ref_writer;
REVOKE ALL ON SCHEMA ref FROM ref_writer;

-- Wiring. BEFORE triggers fire in name order. On each table whose rows the commit check
-- validates, g80_queue adds them to the queue at the end of each statement, and each g90_<check>
-- is a deferred constraint trigger running ref.run_checks for the kinds of entries it names.
DO $$
DECLARE t text; w text[]; tg record;
BEGIN
    -- Every g90 trigger is created again below; this also replaces the per-row checks of earlier
    -- versions of this file when it upgrades a schema.
    FOR tg IN SELECT c.relname, g.tgname FROM pg_trigger g JOIN pg_class c ON c.oid = g.tgrelid
               WHERE c.relnamespace = 'ref'::regnamespace AND g.tgname LIKE 'g90\_%' LOOP
        EXECUTE format('DROP TRIGGER %I ON ref.%I', tg.tgname, tg.relname);
    END LOOP;
    -- Append-only history and anchors.
    FOREACH t IN ARRAY ARRAY['source_record', 'resolution', 'resolution_evidence', 'resolution_alternative',
                             'resolution_basis', 'backfill', 'legal_entity', 'instrument', 'venue', 'listing',
                             'series', 'terms_class', 'notation_class'] LOOP
        EXECUTE format('CREATE OR REPLACE TRIGGER g00_append_only BEFORE UPDATE OR DELETE ON ref.%I
                        FOR EACH ROW EXECUTE FUNCTION ref.forbid_change()', t);
        EXECUTE format('CREATE OR REPLACE TRIGGER g00_no_truncate BEFORE TRUNCATE ON ref.%I
                        FOR EACH STATEMENT EXECUTE FUNCTION ref.forbid_change()', t);
    END LOOP;
    -- Facts: known from the decision; never deleted; only closed, when a decision supersedes them.
    FOREACH t IN ARRAY ARRAY['entity_detail', 'entity_relationship', 'instrument_detail', 'instrument_party',
                             'instrument_succession', 'instrument_relationship', 'debt_terms', 'option_terms',
                             'futures_product_terms', 'futures_contract_terms', 'venue_detail', 'listing_period',
                             'identifier', 'series_link', 'feed_convention'] LOOP
        EXECUTE format('CREATE OR REPLACE TRIGGER g10_known BEFORE INSERT ON ref.%I
                        FOR EACH ROW EXECUTE FUNCTION ref.fact_known()', t);
        EXECUTE format('CREATE OR REPLACE TRIGGER g00_close_only BEFORE UPDATE ON ref.%I
                        FOR EACH ROW EXECUTE FUNCTION ref.fact_before_update()', t);
        EXECUTE format('CREATE OR REPLACE TRIGGER g00_no_delete BEFORE DELETE ON ref.%I
                        FOR EACH ROW EXECUTE FUNCTION ref.forbid_change()', t);
        EXECUTE format('CREATE OR REPLACE TRIGGER g00_no_truncate BEFORE TRUNCATE ON ref.%I
                        FOR EACH STATEMENT EXECUTE FUNCTION ref.forbid_change()', t);
    END LOOP;
    -- The kinds of entries each table's rows stand for in the queue (ref.row_entries).
    FOREACH w SLICE 1 IN ARRAY ARRAY[
            ['resolution', 'decision'], ['resolution_evidence', 'parts'], ['resolution_alternative', 'parts'],
            ['resolution_basis', 'parts'],
            ['entity_detail', 'fact'], ['entity_relationship', 'fact merge'], ['instrument_detail', 'fact'],
            ['instrument_party', 'fact'], ['instrument_succession', 'fact merge'],
            ['instrument_relationship', 'fact relationships'],
            ['debt_terms', 'fact terms'], ['option_terms', 'fact terms'], ['futures_product_terms', 'fact terms'],
            ['futures_contract_terms', 'fact terms'],
            ['venue_detail', 'fact venue'], ['listing_period', 'fact listing'], ['identifier', 'fact isin scope'],
            ['series_link', 'fact link link_isin listing'], ['feed_convention', 'fact convention_source conventions']] LOOP
        EXECUTE format('CREATE OR REPLACE TRIGGER g80_queue AFTER INSERT OR UPDATE ON ref.%I
                        FOR EACH ROW EXECUTE FUNCTION ref.queue_check(%s)', w[1],
                       (SELECT string_agg(quote_literal(a), ', ') FROM unnest(string_to_array(w[2], ' ')) a));
    END LOOP;
    -- The checks: table, check, the writes it follows, the kinds of entries it validates. A
    -- table's entries of a kind are validated by a check of that kind on the same table, so each
    -- has an event left to fire it.
    FOREACH w SLICE 1 IN ARRAY ARRAY[
            ['resolution', 'check_resolution', 'INSERT', 'decision'],
            ['resolution_evidence', 'check_decision_part', 'INSERT', 'parts'],
            ['resolution_alternative', 'check_decision_part', 'INSERT', 'parts'],
            ['resolution_basis', 'check_decision_part', 'INSERT', 'parts'],
            ['entity_detail', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['entity_relationship', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['instrument_detail', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['instrument_party', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['instrument_succession', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['instrument_relationship', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['debt_terms', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['option_terms', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['futures_product_terms', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['futures_contract_terms', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['venue_detail', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['listing_period', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['identifier', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['series_link', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['feed_convention', 'fact_time', 'INSERT OR UPDATE', 'fact'],
            ['instrument_succession', 'check_merge', 'INSERT', 'merge'],
            ['entity_relationship', 'check_merge', 'INSERT', 'merge'],
            ['identifier', 'check_identifier_scope', 'INSERT', 'scope'],
            ['identifier', 'check_isin_fit', 'INSERT OR UPDATE', 'isin'],
            ['series_link', 'check_isin_fit', 'INSERT OR UPDATE', 'link_isin'],
            ['series_link', 'check_series_link', 'INSERT', 'link'],
            ['series_link', 'check_listing_fit', 'INSERT OR UPDATE', 'listing'],
            ['listing_period', 'check_listing_fit', 'INSERT OR UPDATE', 'listing'],
            ['feed_convention', 'check_convention', 'INSERT', 'convention_source'],
            ['feed_convention', 'check_convention_fit', 'INSERT OR UPDATE', 'conventions'],
            ['venue_detail', 'check_venue_fit', 'INSERT OR UPDATE', 'venue'],
            ['debt_terms', 'check_terms_class', 'INSERT', 'terms'],
            ['option_terms', 'check_terms_class', 'INSERT', 'terms'],
            ['futures_product_terms', 'check_terms_class', 'INSERT', 'terms'],
            ['futures_contract_terms', 'check_terms_class', 'INSERT', 'terms'],
            ['instrument_relationship', 'check_relationship_override', 'INSERT', 'relationships']] LOOP
        EXECUTE format('CREATE CONSTRAINT TRIGGER %I AFTER %s ON ref.%I DEFERRABLE INITIALLY DEFERRED
                        FOR EACH ROW EXECUTE FUNCTION ref.run_checks(%L)', 'g90_' || w[2], w[3], w[1], w[4]);
    END LOOP;
END
$$;
-- The functions of the per-row checks of earlier versions, now unused.
DROP FUNCTION IF EXISTS ref.check_resolution(), ref.check_decision_part(), ref.check_fact_time(), ref.check_merge(),
    ref.check_identifier_scope(), ref.check_series_link(), ref.check_venue_fit(), ref.check_convention_fit(),
    ref.check_listing_fit(), ref.check_isin_fit(), ref.check_convention(), ref.check_terms_class(),
    ref.check_relationship_override(), ref.venue_lock_key(bigint),
    ref.convention_lock_key(text, text, text), ref.current_link(ref.series_link);

CREATE OR REPLACE TRIGGER g10_stamp BEFORE INSERT ON ref.resolution
    FOR EACH ROW EXECUTE FUNCTION ref.resolution_stamp();
CREATE OR REPLACE TRIGGER g10_stamp BEFORE INSERT ON ref.backfill
    FOR EACH ROW EXECUTE FUNCTION ref.resolution_stamp();

-- Why the role ref_writer could switch the guards off, or NULL when it cannot. It is no
-- superuser and may not set session_replication_role; it belongs to no other role, so it can
-- neither inherit another role's privileges nor SET ROLE to one (which would also bring back
-- its own afterwards); and it owns neither the schema `ref` nor a table or a function in it.
-- Read from the role itself, so nothing granted to another role can widen what is accepted.
CREATE OR REPLACE FUNCTION ref.writer_role_unsafe() RETURNS text
LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN r.oid IS NULL THEN 'does not exist'
        WHEN r.rolsuper THEN 'is a superuser'
        WHEN EXISTS (SELECT 1 FROM pg_auth_members m WHERE m.member = r.oid)
            THEN format('belongs to role %s', (SELECT string_agg(m.roleid::regrole::text, ', ' ORDER BY m.roleid::regrole::text)
                                                 FROM pg_auth_members m WHERE m.member = r.oid))
        WHEN has_parameter_privilege(r.oid, 'session_replication_role', 'SET') THEN 'may set session_replication_role'
        WHEN (SELECT nspowner FROM pg_namespace WHERE nspname = 'ref') = r.oid THEN 'owns the schema ref'
        WHEN EXISTS (SELECT 1 FROM pg_class c WHERE c.relnamespace = 'ref'::regnamespace AND c.relowner = r.oid)
            THEN 'owns a table in ref'
        WHEN EXISTS (SELECT 1 FROM pg_proc f WHERE f.pronamespace = 'ref'::regnamespace AND f.proowner = r.oid)
            THEN 'owns a function in ref'
    END
    FROM (SELECT NULL) one LEFT JOIN pg_roles r ON r.rolname = 'ref_writer'
$$;
-- The writer's privileges, granted in the same statement as the check that refuses an unsafe
-- role, so they are never granted to one. Facts are the tables wired as facts above (those that
-- may only be closed); the writer inserts them and may update `known` alone.
DO $$
DECLARE t regclass;
BEGIN
    IF ref.writer_role_unsafe() IS NOT NULL THEN
        RAISE EXCEPTION 'role ref_writer %, so it could switch the guards off; it keeps no privileges in ref',
            ref.writer_role_unsafe();
    END IF;
    GRANT USAGE ON SCHEMA ref TO ref_writer;
    GRANT SELECT ON ALL TABLES IN SCHEMA ref TO ref_writer;
    REVOKE SELECT ON ref.pending_check FROM ref_writer;   -- the commit check's own
    GRANT INSERT ON ref.source, ref.source_record, ref.resolution, ref.resolution_evidence, ref.resolution_alternative,
                    ref.resolution_basis, ref.backfill, ref.legal_entity, ref.instrument, ref.venue, ref.listing,
                    ref.series TO ref_writer;
    FOR t IN SELECT tg.tgrelid::regclass FROM pg_trigger tg JOIN pg_class c ON c.oid = tg.tgrelid
              WHERE tg.tgname = 'g00_close_only' AND c.relnamespace = 'ref'::regnamespace LOOP
        EXECUTE format('GRANT INSERT, UPDATE (known) ON %s TO ref_writer', t);
    END LOOP;
END
$$;

-- ---------------------------------------------------------------------------------------------
-- As-of reads. Each takes the day in the world (on_date) and the moment of belief (known_at).
-- ---------------------------------------------------------------------------------------------

-- Who holds an identifier.
CREATE OR REPLACE FUNCTION ref.identifier_holder(
    p_scheme text, p_value text, on_date date, known_at timestamptz, p_scope text DEFAULT '')
RETURNS TABLE (object_kind text, object_id bigint, resolution_id bigint)
LANGUAGE sql STABLE AS $$
    SELECT i.object_kind, coalesce(i.entity_id, i.instrument_id, i.listing_id), i.resolution_id
    FROM ref.identifier i
    WHERE i.scheme = p_scheme AND i.scope = p_scope AND i.value = p_value
      AND i.valid @> on_date AND i.known @> known_at
$$;

-- The name of each instrument holding an ISIN on on_date, both as believed at known_at: what a
-- reader shows beside an ISIN. The rule openfigi-isin-name writes such names (docs/REFERENCE_DATA.md,
-- section 9). A name never joins records; this only shows one.
CREATE OR REPLACE FUNCTION ref.isin_names_as_of(on_date date, known_at timestamptz)
RETURNS TABLE (isin text, instrument_id bigint, name text, resolution_id bigint)
LANGUAGE sql STABLE AS $$
    SELECT i.value, i.instrument_id, d.name, d.resolution_id
    FROM ref.identifier i JOIN ref.instrument_detail d ON d.instrument_id = i.instrument_id
    WHERE i.scheme = 'isin' AND i.valid @> on_date AND i.known @> known_at
      AND d.valid @> on_date AND d.known @> known_at
$$;

-- Every listing admitted on on_date, with its instrument, venue and ticker.
CREATE OR REPLACE FUNCTION ref.listings_as_of(on_date date, known_at timestamptz)
RETURNS TABLE (listing_id bigint, instrument_id bigint, instrument_name text, isin text,
               mic text, operating_mic text, quote_currency text, ticker text, listed daterange)
LANGUAGE sql STABLE AS $$
    -- An operating venue is its own operating MIC; a segment's comes only from its details, and is
    -- NULL when none are known for that day.
    SELECT l.listing_id, l.instrument_id, d.name, isin.value, v.mic,
           CASE WHEN v.mic_type = 'OPRT' THEN v.mic ELSE op.mic END,
           l.quote_currency, tk.value, p.valid
    FROM ref.listing l
    JOIN ref.listing_period p ON p.listing_id = l.listing_id
                             AND p.valid @> on_date AND p.known @> known_at
    JOIN ref.venue v ON v.venue_id = l.venue_id
    LEFT JOIN ref.venue_detail vd ON vd.venue_id = v.venue_id
                                 AND vd.valid @> on_date AND vd.known @> known_at
    LEFT JOIN ref.venue op ON op.venue_id = vd.operating_venue_id
    LEFT JOIN ref.instrument_detail d ON d.instrument_id = l.instrument_id
                                     AND d.valid @> on_date AND d.known @> known_at
    LEFT JOIN ref.identifier isin ON isin.instrument_id = l.instrument_id AND isin.scheme = 'isin'
                                 AND isin.valid @> on_date AND isin.known @> known_at
    LEFT JOIN ref.identifier tk ON tk.listing_id = l.listing_id AND tk.scheme = 'ticker'
                               AND tk.valid @> on_date AND tk.known @> known_at
$$;

-- The terms of one option_terms row that identify it: every column but the instrument and the
-- fact's own bookkeeping, NULLs left out. A column added to option_terms joins the identity.
CREATE OR REPLACE FUNCTION ref.option_terms_key(t ref.option_terms) RETURNS jsonb
LANGUAGE sql STABLE AS $$
    SELECT jsonb_strip_nulls(to_jsonb(t) - 'instrument_id' - 'valid' - 'known' - 'resolution_id' - 'outcome')
$$;

-- The option series on market p_mic (the line's MIC or its operating MIC) whose underlying is
-- p_underlying_id and whose terms, every column of ref.option_terms, equal p_terms on on_date:
-- the identity rule of an option series (docs, section 11). A term missing from p_terms matches
-- only a term that is NULL, so a record that lacks a term matches nothing it would need.
CREATE OR REPLACE FUNCTION ref.option_series_with_terms(p_mic text, p_underlying_id bigint, p_terms jsonb,
                                                        on_date date, known_at timestamptz)
RETURNS TABLE (instrument_id bigint)
LANGUAGE sql STABLE AS $$
    SELECT t.instrument_id
    FROM ref.option_terms t
    JOIN ref.instrument i ON i.instrument_id = t.instrument_id AND i.class = 'option_series'
    WHERE t.valid @> on_date AND t.known @> known_at
      AND ref.option_terms_key(t) = jsonb_strip_nulls(p_terms)
      AND EXISTS (SELECT 1 FROM ref.instrument_relationship r
                   WHERE r.instrument_id = t.instrument_id AND r.kind = 'has_underlying'
                     AND r.related_id = p_underlying_id AND r.valid @> on_date AND r.known @> known_at)
      AND EXISTS (SELECT 1 FROM ref.listings_as_of(on_date, known_at) l
                   WHERE l.instrument_id = t.instrument_id AND p_mic IN (l.mic, l.operating_mic))
$$;

-- What each series was, and by which decision; `method` is the published one.
CREATE OR REPLACE FUNCTION ref.series_as_of(on_date date, known_at timestamptz)
RETURNS TABLE (series_id bigint, feed text, isin text, mic text, currency text, notation text,
               instrument_id bigint, listing_id bigint, resolution_id bigint, method text,
               confidence numeric, decided_at timestamptz)
LANGUAGE sql STABLE AS $$
    SELECT s.series_id, s.feed, s.isin, s.mic, s.currency, s.notation,
           sl.instrument_id, sl.listing_id, r.resolution_id, ref.published_method(r.resolution_id),
           r.confidence, r.decided_at
    FROM ref.series s
    JOIN ref.series_link sl ON sl.series_id = s.series_id
                           AND sl.valid @> on_date AND sl.known @> known_at
    JOIN ref.resolution r ON r.resolution_id = sl.resolution_id
$$;

-- Why: one decision with its evidence and the alternatives it rejected, as one JSON document.
CREATE OR REPLACE FUNCTION ref.why(p_resolution_id bigint) RETURNS jsonb
LANGUAGE sql STABLE AS $$
    -- `method` is the published method; `recorded_method` what the decision itself was, and
    -- `derived_from_models` the model decisions it derives from, when they differ. `backfill`, when
    -- present, is the declared backfill that recorded the decision, so it may be dated earlier.
    SELECT jsonb_strip_nulls(to_jsonb(r) - 'recorded_xact' - 'xact_started_at')
        || jsonb_strip_nulls(jsonb_build_object('backfill', (
               SELECT to_jsonb(b) - 'recorded_xact' - 'xact_started_at' FROM ref.backfill b
                WHERE b.recorded_xact = r.recorded_xact AND b.xact_started_at = r.xact_started_at)))
        || jsonb_build_object(
        'method', ref.published_method(r.resolution_id),
        'recorded_method', r.method,
        'derived_from_models', coalesce(to_jsonb(ref.model_basis(r.resolution_id)), '[]'::jsonb),
        'basis', coalesce((SELECT jsonb_agg(b.basis_id ORDER BY b.basis_id) FROM ref.resolution_basis b
                            WHERE b.resolution_id = r.resolution_id), '[]'::jsonb),
        'evidence', coalesce((
            SELECT jsonb_agg(jsonb_build_object('source', sr.source, 'record', sr.record_key,
                                                'retrieved_at', sr.retrieved_at, 'role', e.role)
                             ORDER BY sr.source_record_id)
            FROM ref.resolution_evidence e
            JOIN ref.source_record sr ON sr.source_record_id = e.source_record_id
            WHERE e.resolution_id = r.resolution_id), '[]'::jsonb),
        'alternatives', coalesce((
            SELECT jsonb_agg(jsonb_strip_nulls(jsonb_build_object(
                       'kind', a.candidate_kind, 'id', a.candidate_id, 'score', a.score,
                       'rejected_because', a.rejected_because)) ORDER BY a.ordinal)
            FROM ref.resolution_alternative a
            WHERE a.resolution_id = r.resolution_id), '[]'::jsonb))
    FROM ref.resolution r
    WHERE r.resolution_id = p_resolution_id
$$;
