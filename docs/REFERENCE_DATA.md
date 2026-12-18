# Reference data

This is the design of the reference data in markets-core. It answers: **which legal entity issued
this instrument, and where did this trading line trade on a given date?** The answer has to work
for a bond that is listed nowhere, for a ticker that changed hands, and for every past date as
the database understood it then.

It replaces the short sketch in [DESIGN.md, section 3](DESIGN.md#3-identity-clocks-and-numbers).
The tables are in [`sql/reference_data.sql`](../sql/reference_data.sql) (PostgreSQL 17 or later,
schema `ref`). The worked rows are in
[`sql/reference_data_examples.sql`](../sql/reference_data_examples.sql). The as-of queries are
tests in [`sql/tests/reference_data_test.sql`](../sql/tests/reference_data_test.sql).

## Contents

1. [Principles](#1-principles)
2. [Entity–relationship diagram](#2-entityrelationship-diagram)
3. [Data dictionary](#3-data-dictionary)
4. [Identifiers at their own level](#4-identifiers-at-their-own-level)
5. [Effective and observed dates](#5-effective-and-observed-dates)
6. [Tickers, names, delistings and successors](#6-tickers-names-delistings-and-successors)
7. [The resolution record](#7-the-resolution-record)
8. [From a feed row to a listing and a series](#8-from-a-feed-row-to-a-listing-and-a-series)
9. [What the prototype's naming becomes](#9-what-the-prototypes-naming-becomes)
10. [Worked examples](#10-worked-examples)
11. [Room for other instrument families](#11-room-for-other-instrument-families)
12. [Open questions](#12-open-questions)
13. [Sources](#13-sources)

## 1. Principles

- **Our own ids are the identity.** Every entity, instrument, venue, listing and series has a
  numeric id that this database assigns and never reuses. An LEI, a CIK, an ISIN or a ticker is
  an *identifier attached to* a record, with dates. It is never the record's key, because it can
  be missing, change, or be reused by someone else.
- **Each identifier attaches at its own level.** An LEI or a CIK attaches to a legal entity. An
  ISIN attaches to an instrument. A ticker or a venue's trading-line id attaches to a listing.
  The MIC is the venue's own key. The database refuses an identifier at the wrong level.
- **A missing identifier matches nothing.** Identifiers live in rows, not in nullable columns.
  An entity without an LEI has no LEI row, so nothing can join on it. Two records are never
  merged because they lack the same thing, or because their names look alike.
- **Every link is a decision, and the decision is recorded.** That includes an identifier to its
  holder, a listing to its instrument, a feed row to a listing, and an entity to its parent. Each
  link row cites a *resolution*: rule, model or manual, with its evidence. A model's decision is
  marked as one.
- **Two clocks.** `valid` is when a fact was true in the world. `known` is when this database
  believed it, starting at the decision's `decided_at`. A correction never edits a fact. It
  closes the old row's `known` range and adds the corrected row, so an as-of query can rebuild
  any past belief.
- **History is append-only, and the database enforces it.** Decisions, their evidence, their
  alternatives and the source records are never updated or deleted; a correction is a new
  decision. A fact row is never deleted, and its only update closes its `known` range. Every
  decision has evidence. Triggers refuse anything else ([section 7](#7-the-resolution-record)).

## 2. Entity–relationship diagram

The core model. Every table whose name ends in `_detail`, `_party`, `_period`, `_link`,
`_relationship` or `_succession`, plus `identifier` and `listing`, holds dated facts. Each of
their rows cites one resolution (second diagram).

```mermaid
erDiagram
    LEGAL_ENTITY ||--o{ ENTITY_DETAIL : "name, jurisdiction (dated)"
    LEGAL_ENTITY ||--o{ ENTITY_RELATIONSHIP : "parent, fund manager, successor"
    LEGAL_ENTITY ||--o{ INSTRUMENT_PARTY : "holds a role"
    INSTRUMENT ||--o{ INSTRUMENT_PARTY : "issuer, co-issuers (dated)"
    PARTY_ROLE ||--o{ INSTRUMENT_PARTY : "names the role"
    INSTRUMENT_CLASS ||--o{ INSTRUMENT : "classifies"
    INSTRUMENT_CLASS ||--o{ NOTATION_CLASS : "fits price notations"
    INSTRUMENT ||--o{ INSTRUMENT_DETAIL : "name, life (dated)"
    INSTRUMENT ||--o{ INSTRUMENT_SUCCESSION : "predecessor or successor"
    INSTRUMENT ||--o{ LISTING : "zero or more"
    VENUE ||--o{ LISTING : "trades on"
    LISTING ||--o{ LISTING_PERIOD : "admitted (dated)"
    VENUE ||--o{ VENUE_DETAIL : "name, operator (dated)"
    VENUE |o--o{ VENUE_DETAIL : "operating MIC of a segment"
    LEGAL_ENTITY |o--o{ VENUE_DETAIL : "operates"
    LEGAL_ENTITY ||--o{ IDENTIFIER : "LEI, CIK"
    INSTRUMENT ||--o{ IDENTIFIER : "ISIN, vendor ids"
    LISTING ||--o{ IDENTIFIER : "ticker, trading line, vendor ids"
    IDENTIFIER_SCHEME ||--o{ IDENTIFIER : "defines, at one level"
    SERIES ||--o{ SERIES_LINK : "resolved to (dated)"
    INSTRUMENT ||--o{ SERIES_LINK : "always"
    LISTING |o--o{ SERIES_LINK : "when on a listed line"
```

Provenance: where each fact came from, and how it was decided.

```mermaid
erDiagram
    SOURCE ||--o{ SOURCE_RECORD : "retrieved"
    RESOLUTION ||--|{ RESOLUTION_EVIDENCE : "cites"
    SOURCE_RECORD ||--o{ RESOLUTION_EVIDENCE : "is cited by"
    RESOLUTION ||--o{ RESOLUTION_ALTERNATIVE : "considered and rejected"
    RESOLUTION |o--o{ RESOLUTION : "supersedes"
    RESOLUTION ||--o{ FACT_ROW : "justifies (any dated fact above)"
```

## 3. Data dictionary

Conventions used by every table:

- `valid daterange`: when the fact held in the world, `[first day, day after the last)`. An
  open lower bound means "since before we know"; an open upper bound means "still". Default
  `(,)`, always.
- `known tstzrange`: when this database held the belief, `[decided_at, superseded)`, where
  `decided_at` is the cited decision's, start included. Left out on insert, it is set to
  `[decided_at, )` (the decision must be visible to the insert); given, it must start there. An
  unbounded or excluded start is refused, and so is an included end. A closed range ends at the
  `decided_at` of a decision that supersedes the row's own: nothing stops being believed without
  a decision that says so.
- The guards below are checked when the transaction commits, on the rows as they then stand,
  whether they were written in several statements, in one multi-row insert or in a
  data-modifying CTE ([section 7](#7-the-resolution-record)). Foreign keys and the "one at a
  time" constraints are still checked per statement: a row comes after the rows it references
  (a decision before its facts), and a closing before the row that replaces it.
- Writers use READ COMMITTED (the default) or SERIALIZABLE. REPEATABLE READ is refused (RD009):
  a check that waited for a concurrent writer would still read its old snapshot
  ([section 7](#7-the-resolution-record), "Concurrent writers").
- `resolution_id` and `outcome`: the decision that justifies the row. `outcome` is always
  `linked`. The foreign key on `(resolution_id, outcome)` means a row can cite only a decision
  that linked, never one that was held or rejected.
- "One at a time" below means that no two rows with the same key overlap in both `valid` and
  `known`. It is an exclusion constraint (`btree_gist`), so the database enforces it.

### Provenance

**`source`**: a provider of records. Key `source` (a short code such as `gleif`).

| Column | Type | Null | Meaning |
|---|---|---|---|
| `source` | text | no | key; lower case, `[a-z0-9_.-]` |
| `kind` | text | no | `registry` (GLEIF, EDGAR, the MIC list, a numbering agency), `venue` (its reference data and notices), `specification` (a feed's published documentation), `vendor`, `issuer`, or `feed` (a feed's rows) |
| `name` | text | no | what it is |
| `url` | text | yes | where it is documented |

**`source_record`**: one record as retrieved: a Golden Copy record, an EDGAR submissions
document, a MIC list row, a feed row. Key `source_record_id`. Unique `(source, record_key,
retrieved_at)`: retrieving the same record later is a new row.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `record_key` | text | no | the record's key within its source: an LEI, `CIK0000000000`, a MIC, `file#line` |
| `retrieved_at` | timestamptz | no | when it was fetched: the *observation date* of what it says |
| `content_sha256` | text | yes | digest of the bytes, when kept elsewhere |
| `content` | jsonb | yes | the fields used, where the source's terms allow keeping them |

**`resolution`**, **`resolution_evidence`**, **`resolution_alternative`**: see
[section 7](#7-the-resolution-record).

### Legal entities

**`legal_entity`**: the anchor of an entity. Key `entity_id`. Nothing else on it changes.

**`entity_detail`**: name and status over time. One at a time per `entity_id`.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `entity_id` | bigint | no | the entity |
| `legal_name` | text | no | legal name, as the source gives it |
| `jurisdiction` | text | yes | ISO 3166-1 alpha-2, optionally with a subdivision (`US-DE`) |
| `entity_status` | text | yes | `active` or `inactive` (GLEIF's EntityStatus) |

**`entity_relationship`**: one entity's relation to another, read as *entity `kind` related
entity*. Kinds: `directly_consolidated_by`, `ultimately_consolidated_by` (GLEIF Level 2),
`fund_managed_by`, `subfund_of`, `succeeded_by` (GLEIF's successor entity). One at a time per
`(entity_id, kind, related_entity_id)`. An entity cannot relate to itself. Cardinality: many to
many.

### Instruments

**`instrument_class`**: an open list: `share_class`, `debt`, `fund_unit`, `other`. A new family
is a new row.

**`instrument`**: the anchor of one economically distinct instrument: one share class, one bond
issue or tranche. Key `instrument_id`. `class` is fixed for life.

**`instrument_detail`**: name over time. One at a time per `instrument_id`. `valid` is the
instrument's life: issue to maturity, redemption or cancellation.

**`party_role`**: an open list of roles an entity holds towards an instrument. Today `issuer`.

**`instrument_party`**: issuance as a dated role. Several `issuer` rows at the same time are
co-issuers. One at a time per `(instrument_id, role, entity_id)`. Cardinality: an instrument has
zero or more parties, so an issuer can be unknown; an entity is a party to zero or more
instruments.

**`instrument_succession`**: the instrument that replaced another, on `effective_on`. Kinds
follow ANNA's corporate-action vocabulary: `merger_by_amalgamation`, `reverse_split`,
`conversion`, `exchange`, `change_of_domicile`, plus `duplicate` (two records turned out to be
one instrument; the predecessor is the duplicate) and `other`. Both instruments keep their ids.
One at a time per `(predecessor_id, successor_id)`.

### Venues

**`venue`**: one row per MIC. Key `venue_id`; `mic` unique, four characters `[A-Z0-9]`.
`mic_type` is `OPRT` (operating) or `SGMT` (segment), as in ISO 10383, and is fixed.

**`venue_detail`**: the MIC's record over time. One at a time per `venue_id`.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `operating_venue_id` | bigint | segment: no; operating: must be null | the segment's operating MIC, itself of type `OPRT` |
| `name` | text | no | market name |
| `country` | text | yes | ISO 3166-1 alpha-2 (`ZZ` for XOFF and similar) |
| `market_category` | text | yes | ISO 10383 category: `RMKT`, `MLTF`, `APPA`, `SINT`, `NSPD`, … |
| `operator_entity_id` | bigint | yes | the legal entity that operates it (the MIC record's LEI) |

`valid` starts at the MIC's creation date and ends at its expiry date. A venue with no detail
valid on a day was not active that day. Cardinality: a segment has exactly one operating venue
at a time; an operating venue has zero or more segments.

### Listings

**`listing`**: one instrument on one venue in one quote currency: a trading line. Key
`listing_id`. `instrument_id`, `venue_id` and `quote_currency` are fixed for life; the row cites
the decision that tied the line to the instrument. `quote_currency` is the three-letter code the
venue uses, including minor units such as `GBX`.

Cardinality: an instrument has zero or more listings. A listing has exactly one instrument and
one venue. A venue can list one instrument several times, once per currency line, so there is no
unique key on `(instrument_id, venue_id, quote_currency)`. A second line in the same currency is
possible too ([open question](#12-open-questions)). `venue_id` may be a segment or an operating
MIC, whichever the venue lists the line on.

**`listing_period`**: when the line was admitted to trading, and why it ended (`delisted`,
`moved`, `merged`, `matured`, `other`; only when `valid` has an end). One at a time per
`listing_id`. A gap between two periods is a suspension or a relisting of the same line. A
listing with no period known at a time did not exist, as far as the database knew then.

### Identifiers

**`identifier_scheme`**: which schemes exist and at which level each attaches. Key `scheme`.

**`identifier`**: one identifier value held by one object over time. Key `identifier_id`.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `scheme` | text | no | `lei`, `cik`, `isin`, `ticker`, `venue_line`, or `<provider>.<type>` |
| `scope` | text | no | where the value is unique: `''` for global schemes; the operating MIC for a ticker; the MIC that assigned a trading-line id; a vendor's own scope if it has one |
| `value` | text | no | exactly as allocated |
| `entity_id`, `instrument_id`, `listing_id` | bigint | exactly one is set | the holder |
| `object_kind` | text | generated | the holder's level; must match the scheme's |

Uniqueness, enforced by the database:

- one value names one object at a time: `(scheme, scope, value)` one at a time;
- an object holds at most one LEI, one CIK, one ISIN, one ticker and one trading-line id at a
  time (no concurrent ticker aliases on one line);
- `value` is printable ASCII, never blank, never starting or ending with a space, so no white
  space of any script can stand in for a value; LEI and ISIN check digits must be right; a CIK
  is exactly ten digits;
- a ticker's or trading-line id's scope is the operating MIC of the listing's venue over the
  identifier's whole `valid` range: the MIC itself for a listing on an operating MIC, else the
  segment's operating MIC, whose periods (as known when the identifier is decided) must cover
  the range, not merely overlap it.

### Series

**`series`**: the stream a feed delivers, keyed as the feed identifies it: `(feed, isin, mic,
currency, notation)`, unique with `NULLS NOT DISTINCT`. A null there means "this feed has no
such field", such as a pre-trade file without a currency. It never means "unknown". `isin` is
the feed's text as delivered, required, and ASCII letters and digits only: a row without an
ISIN, or with a blank one (spaces of any script included), gets no series. The other key fields,
when present, have their own strict forms: a MIC is four letters or digits, a currency three
letters, a notation four.
The series exists from the first row seen, before anything is resolved. That is the
*provisional identity* of [DESIGN.md](DESIGN.md#3-identity-clocks-and-numbers): every event
can reference it at once.

**`series_link`**: what the series is: always an instrument, and a listing when the stream is
one listed line. A foreign key makes the listing a listing of that same instrument. One at a
time per `series_id`. A series with no link is unresolved. Every link must agree with the
series' key, as known when the link is decided, over its whole `valid` range:

- the instrument holds the series' ISIN over the link's whole range, at every moment of belief:
  correcting an ISIN's assignment (moving it to another instrument, narrowing it) must re-decide
  the links over it in the same transaction;
- an off-venue MIC (`XOFF`, `XXXX`) has no listing; any other MIC has one;
- the listing is on the series' MIC, or on a segment that sat under that operating MIC on
  every day of the link's range;
- at every moment the database's belief changed, the links it then held to a listing lie within
  the periods it then held for that listing. So a link is bounded by the listing's period, and a
  correction of the period must re-decide the links over it in the same transaction;
- a currency that differs from the line's, or a notation that does not fit the instrument's
  class (`notation_class`), is accepted only from a rule, and only under a recorded
  `feed_convention` that says what the feed's value means ([section 8](#8-from-a-feed-row-to-a-listing-and-a-series));
- the link's decision names, as its basis, the decisions of every fact the link relies on: the
  ISIN's assignments, the listing, its periods, and the convention it applies (RD008). That is
  what makes a link derived from a model's decision visible as one.

**`notation_class`**: which price notations fit which instrument class: `MONE` for share
classes, fund units and debt; `PERC`, `YIEL` and `BAPO` for debt.

**`feed_convention`**: what a feed's field means where it differs from the reference data, as
a dated fact with its own decision and evidence (a venue's notice, a feed's specification).
`field = 'currency'`: the feed reports `reported` for lines quoted in `means` (`GBP` for `GBX`).
`field = 'notation'`: the feed reports notation `reported` for instruments of class `means`.
One at a time per `(feed, field, reported)`. A convention is never decided by a model, nor by a
decision derived from one, and its decision cites a `venue` or `specification` record (RD005): a
feed's own rows, or a guess from its prices, do not establish what its fields mean.

### As-of functions

| Function | Returns |
|---|---|
| `ref.identifier_holder(scheme, value, on_date, known_at [, scope])` | who held the identifier |
| `ref.listings_as_of(on_date, known_at)` | each admitted listing with instrument, ISIN, name, MIC, operating MIC (an operating venue's own; a segment's from its details, NULL when none is known that day), currency, ticker |
| `ref.series_as_of(on_date, known_at)` | each linked series with its instrument, listing and the deciding method as published |
| `ref.why(resolution_id)` | one decision with its evidence, basis and rejected alternatives, as JSON; `method` is the published method |
| `ref.published_method(resolution_id)` | `model` when the decision, or any decision in its basis (transitively), was a model's; otherwise its own method |

## 4. Identifiers at their own level

| Scheme | Level | Allocated by | Notes |
|---|---|---|---|
| `lei` | legal entity | GLEIF-accredited issuers, ISO 17442 | 20 characters; the last two are check digits (ISO 7064 MOD 97-10), checked by `ref.lei_is_valid` |
| `cik` | legal entity | SEC EDGAR | assigned when a filer signs up to file, including foreign companies, funds and individuals; stored as 10 digits with leading zeros, the form EDGAR's submissions API uses |
| `isin` | instrument | national numbering agencies, ISO 6166 | 12 characters, check digit checked by `ref.isin_is_valid`; identifies the instrument, not the venue it trades on |
| MIC | venue | ISO 10383 registration authority | the venue's own key (`venue.mic`), not an `identifier` row |
| `ticker` | listing | the venue | scope: the operating MIC, enforced; one per listing at a time; reusable after the line ends |
| `venue_line` | listing | the venue | the venue's id for the trading line; scope: the operating MIC, enforced; one per listing at a time |
| `<provider>.<type>` | the level the provider means | a vendor | e.g. `openfigi.figi` (listing), `openfigi.share_class_figi` (instrument) |

Rules:

- **Text, as allocated.** Identifiers are text, never numbers. A CIK keeps its leading zeros; a
  ticker keeps its case. Nothing is padded or trimmed on the way in. A value that is not exactly
  as allocated is refused. A loader that receives a CIK without zeros pads it before the insert
  and records that rule.
- **An identifier can be absent.** A private company has no LEI; most entities have no CIK; a
  loan note may have no ISIN. Absence is no row, and no row joins nothing.
- **A European entity can have a CIK.** A company files with the SEC whatever its domicile, so a
  Dutch N.V. can hold both an LEI and a CIK. EDGAR records do not carry the LEI, so tying the
  two is a decision ([section 7](#7-the-resolution-record)), sometimes a model's.
- **ISIN and venue.** ANNA allocates the ISIN to the instrument, not to the market it trades
  on. The exception is listed options, futures and commodities, whose ISINs are per market.
  So one share class on two exchanges has one ISIN, one instrument and two listings.
- **Vendor identifiers are scoped twice.** The provider is the scheme's prefix, so the same code
  from two providers never meets. The level is the column the value sits in, and the scheme
  says which level it belongs to.
- **Uniqueness is per moment.** A value names one object at a time, in both clocks. A ticker
  can pass to another listing after the first line ends. An ISIN should never pass at all: ANNA's
  guidelines say ISINs are never re-used.

## 5. Effective and observed dates

Four times, kept apart:

| Time | Where | Meaning |
|---|---|---|
| effective | `valid` on every fact | when it was true in the world: a listing's first and last trading day, a name's effective date |
| observed | `source_record.retrieved_at` | when a source told us |
| decided | `resolution.decided_at` | when the link was decided |
| recorded | `known` on every fact | when this database started, and stopped, believing it; its start is the decision's `decided_at` |

Identifier assignments and relationships carry their source record and retrieval date through
their decision: fact → `resolution_id` → `resolution_evidence` → `source_record`.

**An as-of query** fixes both clocks:

```sql
-- What did we believe on 2024-01-01 about the listings on 2024-06-01?
SELECT * FROM ref.listings_as_of(date '2024-06-01', timestamptz '2024-01-01');
-- The same with plain predicates, for any fact table:
SELECT * FROM ref.listing_period
WHERE valid @> date '2024-06-01' AND known @> timestamptz '2024-01-01';
```

`known_at = now()` gives the current belief. A strategy replaying a past day uses the
`available_at` of that moment ([DESIGN.md, section 10](DESIGN.md#10-research-from-python-and-rust)).

**A correction** is one transaction:

1. insert the new resolution, naming the one it `supersedes`, with its evidence;
2. close each replaced row: `UPDATE … SET known = tstzrange(lower(known), t)`, where `t` is the
   new decision's `decided_at` and the new decision supersedes the row's own. This is the only
   update a fact row accepts: anything else, reopening a closed range, changing its start, or
   closing it at any other moment, is refused;
3. insert the corrected rows citing the new resolution; their `known` starts at `t`.

The old rows, and the decision that wrote them, stay. When a listing's period is corrected,
the series links over it are re-decided in the same transaction, at the same moment, so that no
link reaches past the period at any time of belief ([example](#10-worked-examples): series 505,
re-decided by decision 78 when decision 54 ended its line).

## 6. Tickers, names, delistings and successors

- **Ticker reuse.** A ticker is an identifier on a *listing*, scoped by the operating MIC, with
  `valid` dates. When a line ends, its ticker row's `valid` ends with it, and another listing can
  take the same ticker later. Asking who held `ZZCV` on a date returns the listing of that date,
  or nothing ([test 3](../sql/tests/reference_data_test.sql)).
- **Name changes.** A new `entity_detail` or `instrument_detail` period from the effective date.
  The identifiers stay: ANNA allocates no new ISIN for a change of name unless the shares are
  exchanged for new ones, and the LEI belongs to the entity. When a rename is learned after it
  took effect, the old open-ended belief is closed in `known` and replaced by two periods
  ([test 5](../sql/tests/reference_data_test.sql)).
- **Delistings.** The `listing_period` gets an upper bound and an `end_reason`. The listing and
  its ids stay. Before the delisting was learned, an as-of query still shows the line as
  listed, which is what was believed.
- **Successor instruments.** When a corporate action brings a new ISIN, for example a merger by
  amalgamation or a reverse split, the new ISIN is a new instrument. `instrument_succession`
  links the two with the kind and the effective date. The old instrument's life ends that day;
  its ISIN stays attached to it, since ISINs are never reused.
- **Successor entities.** `entity_relationship` with `succeeded_by`, from GLEIF's successor
  entity or from a person's decision.
- **Duplicates.** When two records turn out to be one, neither is deleted or renumbered. The
  duplicate is succeeded by the survivor (`duplicate`). Readers follow the successor. This is
  GLEIF's practice with DUPLICATE registrations. A merge (`duplicate`, or an entity
  `succeeded_by` another) is decided by a rule or a person; the database refuses one that cites
  a model's decision ([section 7](#7-the-resolution-record)).

## 7. The resolution record

Linking two records is a decision. That covers an identifier to an entity, a listing to an
instrument, a feed row to a listing, two source records to the same instrument, and a fund to
its manager. Every decision is one row in `resolution`, and every fact row cites the decision
that justifies it. Several rows can cite one decision: a GLEIF record yields a detail row and an
LEI row.

| Column | Null | Meaning |
|---|---|---|
| `subject_kind` | no | what was decided: `identifier`, `entity`, `instrument`, `party`, `venue`, `listing`, `series`, `same_entity`, `same_instrument`, `relationship`, `succession` |
| `subject` | no | the question, as keys (JSON): `{"feed": …, "isin": …, "mic": …, "currency": …, "notation": …}` |
| `method` | no | `rule`, `model` or `manual` |
| `rule_name`, `rule_version` | rule: required; otherwise null | the deterministic rule |
| `model_id`, `program_version`, `input_sha256`, `raw_output` | model: required; `model_id` and `raw_output` null otherwise | the model, the prompt or program around it, a hash of exactly what it was given, and what it said |
| `decided_by` | manual: required | who decided |
| `outcome` | no | `linked` (fact rows written), `held` (unresolved, waiting for a rule or a person), `rejected` (decided not to link) |
| `held_because` | held: required; otherwise null | `no_candidate`, `ambiguous` (several candidates, nothing against any), or `contradiction` (a source, an identifier or a field of the feed speaks against the link) |
| `confidence` | yes | 0 to 1, where the method gives one |
| `reason` | yes | why, in words |
| `supersedes` | yes | the earlier decision whose facts this one replaces or settles |
| `decided_at` | no | when; never after it was recorded, and later than what it supersedes |
| `recorded_at`, `recorded_xact` | no | set by the database: when, and in which transaction, the decision was written |

**Evidence** (`resolution_evidence`): the source records used, each with its source and
retrieval date, and a role: `input` (what was resolved), `support` (what backed it), `conflict`
(what spoke against it). Every decision has at least one, checked when its transaction commits;
none was retrieved after the decision was made.

**Alternatives** (`resolution_alternative`): the candidates considered and not chosen, with a
score where there was one, and `rejected_because`. Required in practice whenever there was more
than one candidate.

**Basis** (`resolution_basis`): the decisions whose facts this decision relied on, written in the
same transaction and decided no later. A decision derived, directly or through other decisions,
from a model's is **published as a model's**: `ref.published_method` gives `model`, and
`ref.series_as_of` and `ref.why` report that, with the recorded method and the model decisions
it derives from beside it in `why`. A rule fed by a model is never reported as a rule.

The rules every resolver follows. The database enforces each one marked *(enforced)*; the
error codes are listed at the top of `sql/reference_data.sql`. Two triggers run before an
insert, and only set values: a decision's `recorded_at` (the clock time it was written, so a
decision made during a long transaction is not later than its recording) and `recorded_xact`,
and a fact's `known` when it is left out. Every check is a constraint trigger, `DEFERRABLE
INITIALLY DEFERRED`: it runs at commit, or at the end of each statement under `SET CONSTRAINTS
ALL IMMEDIATE`, on the rows as they then stand. A forward reference, a cycle in `supersedes`, or
a decision written in the same statement as the rows that cite it is judged on the final state,
not on what a row could see when it was inserted.

1. **History is append-only** *(enforced)*. A decision, its evidence, its alternatives, its raw
   model output and the source records it cites are never updated or deleted, and nothing is
   truncated. Evidence and alternatives are written in the same transaction as their decision;
   a recorded decision gets no more. A correction is a new decision that `supersedes` the old.
2. **Every decision has evidence** *(enforced)*, at least one source record, retrieved no later
   than the decision. A decision is later than the one it supersedes, so a chain of
   `supersedes` runs forward in time and cannot loop.
3. **Rules first.** A deterministic rule decides whenever it can: an exact identifier match at
   the right level and date. A rule that finds no candidate, or several, or finds something
   against the link, writes `held` with the reason and the candidates as alternatives. It never
   guesses.
4. **A model's decision is marked as one** *(enforced)*. It carries the model, the program
   version, the input hash and the raw output, and the database refuses a model decision without
   them. A rule's fields cannot be filled on a model's row, or the reverse. Anyone can re-run the
   model on the same input, or override it.
5. **A model never resolves what a rule or an identifier contradicts** *(enforced)*:
   - it cannot link anything that supersedes, directly or through a chain, a decision held as a
     `contradiction`; a model asked anyway writes its proposal as a `held` decision;
   - it cannot merge records: a `duplicate` succession or a `succeeded_by` relationship citing a
     model's decision is refused;
   - it cannot give an object a second LEI, CIK or ISIN, or an identifier a second holder: the
     exclusion constraints refuse that whatever the method;
   - a feed's currency that differs from the line's, or a notation that does not fit the
     instrument, stays held until a rule settles it under a recorded `feed_convention`; neither
     a model nor a person can link it, nor a rule without the convention, nor a rule whose
     published method is `model`. A convention itself never comes from a model.
   A model may choose where nothing contradicts any candidate (`ambiguous`), such as a line for
   a feed that carries no currency.
6. **A row cannot cite a held or rejected decision** *(enforced)*.
7. **Names never join records on their own.** A name match is at most a model's evidence.
8. **Changing a rule or a model creates new decisions.** Re-running under a new version writes
   new resolutions that supersede the old ones and closes the old facts' `known` ranges. The old
   decisions stay. An as-of query at an earlier time shows what was believed and why
   ([test 6](../sql/tests/reference_data_test.sql)).
9. **A manual override** is a `manual` decision that supersedes the one it overrides, with its
   own evidence.

The guards hold for every writer that cannot disable triggers. Run loaders and services as a
role that owns nothing in `ref`; the owner or a superuser can still bypass them.

**Concurrent writers.** The checks over one listing's links and periods, and over one ISIN's
assignments and links, take a transaction-scoped advisory lock on that listing or ISIN before
they read. A second writer's check waits until the first transaction ends, then reads what it
committed (READ COMMITTED takes a new snapshot per statement), so a listing correction and a new
link to it cannot both pass against each other's old state. Under SERIALIZABLE, PostgreSQL's
own conflict detection applies as well. REPEATABLE READ is refused, because after the wait it
would still read the snapshot from before it. The Python suite tests this with two connections.

To see why two records are joined: take the fact row's `resolution_id` and call
`ref.why(resolution_id)`. Follow `supersedes` back for the history.

## 8. From a feed row to a listing and a series

The feeds deliver, per row, an ISIN, a MIC, a currency and a price notation
([DESIGN.md, section 2](DESIGN.md#2-what-a-feed-delivers)). Resolution, for a row of feed *f*
with trade date *d*:

1. **Series.** Find or create the series `(f, isin, mic, currency, notation)`. This needs no
   decision: it is the feed's own key, and the provisional identity every event references. A
   row without an ISIN gets no series and waits as an unresolved row.
2. **Instrument.** `identifier_holder('isin', isin, d, now())`. If no instrument holds the ISIN,
   the series stays unlinked and a work item asks for the ISIN to be loaded from an
   authoritative source, such as a numbering agency, the venue or a vendor. It is never guessed
   from a name.
3. **Venue.** `venue.mic = mic`. A MIC that is not in the list holds the series.
4. **Off-venue.** For `XOFF` (off-exchange trades in listed instruments) or `XXXX` (no market,
   e.g. unlisted), the rule `series-off-venue` links the series to the instrument with no
   listing.
5. **Listing.** Candidates are the instrument's listings on that venue, valid on *d*. When the
   MIC is an operating MIC, its segments count too. The rule `series-by-isin-mic-currency` keeps
   the candidates whose `quote_currency` equals the row's currency:
   - exactly one: `linked`, by the rule, with `valid` bounded by the listing's period;
   - none, because every line is in another currency: `held` as a `contradiction`. It stays held
     until a rule settles it from a feed's or venue's published reporting convention (a venue
     that reports its GBX lines as GBP in pounds, say), recorded first as a `feed_convention`
     with that document as evidence. A model's guess from price levels is not enough: the
     database refuses the link from a model, a person, or a rule with no such convention;
   - several in that currency: `held` as `ambiguous`. A model may propose one, a person may
     decide;
   - the feed carries no currency: all lines are candidates; one is linked by the rule, several
     are `ambiguous`.
6. **Notation** (`MONE`, `PERC`, `YIEL`, `BAPO`) stays on the series. It belongs to the price,
   not to the line. A notation that does not fit the instrument class (`notation_class`), such
   as `PERC` on a share class, is a `contradiction`, settled only by a rule under a recorded
   `feed_convention` for notations.
7. **Record.** Write the `resolution` with the feed row and the reference records as evidence,
   and the `series_link` citing it. The database checks the link against the series' key
   ([section 3](#series)).

Every event row then carries a `series_id`, and the instrument and listing come from
`series_link` as of any time. A correction in the reference data re-points the series from the
decision's time on; the events are never rewritten.

## 9. What the prototype's naming becomes

The prototype names each ISIN seen in a feed from the OpenFIGI mapping API. It keeps one row per
ISIN in `instruments (isin, status, name, ticker, exch_code, security_type, market_sector, figi,
resolved_at)` in `sql/schema.sql` (#10). In this model:

| Today | Here |
|---|---|
| one OpenFIGI answer | a `source_record` from `openfigi`, keyed `ID_ISIN:<isin>`, with the fields used as `content` |
| `isin` | an `isin` identifier on the instrument; if no instrument holds it, the rule `openfigi-isin-name` creates one |
| `name` | an `instrument_detail` row citing that decision |
| `status = 'unknown'` | no decision; the source record is kept, the series stays unresolved, and the collector asks again later as it does today |
| `figi` (exchange level) | `openfigi.figi` on the *listing*, once the listing is known; OpenFIGI's `exchCode` is not a MIC, so mapping it to a venue is a decision of its own |
| `shareClassFIGI` (not kept today) | `openfigi.share_class_figi` on the instrument |
| `ticker`, `exch_code` | `openfigi.ticker` on the listing, scoped by the exchange code, under the same condition |
| `security_type`, `market_sector` | evidence for the instrument class, kept in the source record |
| `resolved_at` | the source record's `retrieved_at` and the decision's `decided_at` |
| "prefer the home market's listing" | gone: the name belongs to the instrument, so it does not matter which listing OpenFIGI answered with |

The prototype's table can later become a view over `ref`. That change is not part of this
design.

## 10. Worked examples

[`sql/reference_data_examples.sql`](../sql/reference_data_examples.sql) loads one story. Every
company, LEI, ISIN, CIK, FIGI, ticker and trading-line id in it is invented, and so is every
venue except `XOFF`, which is real. What was checked, on 2026-12-18:

- ISINs start with `QZ`, an ISO 3166 user-assigned code that is never a country, so no
  numbering agency allocates it. Their check digits are correct. OpenFIGI's mapping API knows
  none of them.
- LEIs start with `ZZZZ`, and their check digits are correct. GLEIF's API has no record for any
  of them, nor any LEI starting with `ZZZZ`. That is the state on that day, not a reservation.
- CIKs are `00999900nn`, above the numbers EDGAR has allocated. EDGAR's submissions API has none
  of them. The range is not reserved either.
- MICs `ZXAA`, `ZXAB`, `ZXBA` and `ZXBB` are not in the ISO 10383 list. `XOFF` is real: ISO
  10383's own code, copied from the published list.
- FIGIs start with `ZZG`; OpenFIGI knows neither.
- Tickers (`ZZAM`, `ZZAL`, `ZZCV`, `ZZCG`, `ZZCU`) and trading-line ids were not checked against
  every venue in the world and may exist somewhere. A ticker means something only under its
  operating MIC, and these are scoped to the invented MICs above.

| Case | Rows | What the tests show |
|---|---|---|
| One share class on two venues | instrument 201 (ISIN `QZ4417020139`, issuer 101); listings 401 on segment `ZXAB` of `ZXAA` in EUR, and 402 on segment `ZXBB` of `ZXBA` in GBX | one instrument, two listings, each with its operating MIC (test 1) |
| An unlisted bond | instrument 205 (`QZ27K0319550`), co-issued by 107 and 108 from 2024-09-16; no listing | found by ISIN; exactly those two issuers; zero listings; unknown before it was loaded (test 2) |
| A reused ticker | `ZZCV` on `ZXBA`: listing 403 (Corvid Mining, 202) until 2024-03-28, nothing, then listing 405 (Carver Digital, 204) from 2025-06-02 | the right holder on each boundary day (test 3) |
| Delisting and successor | 403 ends 2024-03-28 (`merged`); 202 is succeeded by 203 (`merger_by_amalgamation`, new ISIN); series 505 on 403 is re-decided to end with the line | (tests 4 and finding 3) |
| Name change | 101: Aldermoor Industries N.V., renamed Aldermoor Holdings N.V. from 2023-05-01, learned 2023-05-02 | the name on each side of the date, and the belief before the change was learned (test 5) |
| Two currency lines on one venue | 204 on `ZXBB` in GBX (405) and USD (406) | |
| A European entity with a CIK | 101 holds an LEI and CIK `0099990001` | |
| Missing identifiers | 109 and 110, both "Harbour Lane Trading Ltd", no LEI, different CIKs; instruments 206 and 207 with the same name and no ISIN, each with its own issuer | they stay apart; any attempt to join them through an identifier is refused (test 8) |
| Off-venue trades | series 503 (`XOFF`) | an instrument, no listing (test 7) |

The decisions in the examples:

| Decision | Method | Outcome |
|---|---|---|
| all the others: venues 1–5, entities 11–21 and 23–24, instruments and succession 31–39 (36 supersedes 32: it ends 202's life), listings 51–57, series 71–73 and 77–78 (78, at the moment of 54, bounds 505's link by 403's new period) | rule | linked |
| 22: CIK `0099990001` to Aldermoor (101), with Aldermoor Capital Ltd (111) rejected at 0.41 | model, 0.93 | linked |
| 27: CIK `0099990004` (ALDERMOOR CAPITAL LLC) to Aldermoor Capital Ltd (111) | model, 0.81 | linked |
| 28: overrides 27: the filer is a Delaware LLC; a new entity 112 holds the CIK | manual | linked |
| 25: "109 and 110 are one entity" | model, 0.88 | held (contradiction): different CIKs |
| 26: settles 25 | manual | rejected |
| 74: series 504 (`GBP` on `ZXBB`) | rule | held (contradiction): the lines are GBX and USD |
| 75: series 504 to the USD line 406, from price levels | model, 0.62 | held (contradiction): a model cannot settle a currency mismatch |
| 79: venue B's notice: its GBX lines are reported as GBP (a `feed_convention`) | rule `venue-notice-load` | linked |
| 76: series 504 to the GBX line 405, under that convention | rule `feed-currency-convention` | linked, supersedes 75 |

The as-of query for series 504 and the CIK override:

```sql
SELECT series_id, listing_id, method
FROM ref.series_as_of(date '2025-07-02', timestamptz '2025-07-05') WHERE series_id = 504;
-- no row: held by the rule, then by the model
SELECT series_id, listing_id, method
FROM ref.series_as_of(date '2025-07-02', now()) WHERE series_id = 504;
--  504 | 405 | rule
SELECT ref.why(76);   -- the rule, its evidence (the venue's notice) and the rejected USD line
SELECT * FROM ref.identifier_holder('cik', '0099990004', '2024-01-12', '2024-01-12');  -- 111 (model)
SELECT * FROM ref.identifier_holder('cik', '0099990004', '2024-01-12', now());         -- 112 (manual)
```

## 11. Room for other instrument families

The next step, equities, bonds, options and futures in one model, extends this one. It needs no
change to existing rows:

- a new family is a row in `instrument_class` (an option series, a futures contract, a
  warrant);
- a new role is a row in `party_role` (guarantor, clearing house);
- type-specific terms (coupon, maturity, strike, expiry, multiplier) go in tables keyed by
  `instrument_id`, dated and citing a resolution like every other fact, on the instrument or
  contract that owns them;
- an underlying is a link from one instrument to another. ANNA allocates ISINs to referential
  instruments such as indices, so an index can be an instrument of its own class;
- listings, identifiers, series and the resolution record stay as they are. Listed options and
  futures, whose ISINs are per market, are one instrument per market with their listings.

## 12. Open questions

- **Open:** a ticker's scope is the operating MIC, one per listing at a time. Venues that use
  one ticker in two segments, or several tickers for one line, do not fit; is that a problem
  for any feed we take?
- **Open:** two lines of one instrument on one venue in the same currency, such as a second line
  for buy-backs. Nothing forbids it, but a feed row with only ISIN, MIC and currency cannot
  choose between them. Does the feed carry a line id?
- **Open:** minor-unit currencies. Which feeds report a GBX line's trades as GBP with prices in
  pounds, as the worked example assumes? The design settles it with a rule; should each feed's
  convention be configuration that the rule reads?
- **Open:** systematic internalisers and other venues that list nothing but report trades under
  their own MIC. Today a series needs a listing unless its MIC is `XOFF` or `XXXX`; should the
  venue's market category decide instead?
- **Open:** a pre-trade feed with no MIC field: the link's venue cannot be checked against the
  series. Should the feed's configured venue fill it?
- **Open:** exactly which fields key a series per feed ([DESIGN.md, section 13](DESIGN.md#13-open-questions)),
  and feeds that identify instruments by something other than an ISIN.
- **Open:** re-confirmation. When a source repeats an unchanged fact, nothing is written today.
  Should the retrieval be recorded as further evidence, and if so where, given that a decision's
  evidence should not change after it was made?
- **Open:** one CIK per entity at a time may be too strict: some filers have held more than one.
- **Open:** GLEIF duplicates. When two LEIs name one entity and one is retired as DUPLICATE, is
  that one entity with two LEI periods or two entities with `succeeded_by`? This design proposes
  the second, mirroring GLEIF.
- **Open:** a ticker's scope and a series' MIC are checked against the venue's details as known
  when the identifier or link is decided, and a link's convention when the link is decided. A
  later correction of a segment's operator, or the closing of a convention, does not re-check
  them, and takes no lock; should it, as listing periods and ISIN assignments do for their links?
- **Open:** foreign keys and the "one at a time" constraints are checked per statement. Making
  them `DEFERRABLE INITIALLY DEFERRED` too would let every row be written in any order.
- **Open:** a decision may be dated before it was recorded (`decided_at` < `recorded_at`), which
  is how the worked rows rebuild a past; it also lets a late writer change what an as-of query
  says was believed earlier. Should `known` start no earlier than `recorded_at` outside a
  declared backfill?
- **Open:** the guards are triggers, which a table owner or superuser can disable. Is a
  dedicated writer role, with privileges, needed as well?
- **Open:** who may make manual decisions, and how `decided_by` names them.
- **Open:** keeping source content. GLEIF data is free to reuse and EDGAR data is public, but a
  vendor's terms may forbid storing its records. Keep only a digest for those?
- **Open:** dates or timestamps for `valid`. A day is enough for listings and names; is it for
  intraday events?

## 13. Sources

- GLEIF, [Golden Copy](https://www.gleif.org/en/lei-data/gleif-golden-copy/download-the-golden-copy/):
  three sets of files a day, with deltas. Level 1 (LEI-CDF, "who is who") gives the legal name,
  jurisdiction, EntityStatus (ACTIVE, INACTIVE), RegistrationStatus (ISSUED, LAPSED, RETIRED,
  DUPLICATE, ANNULLED, …) and the successor entity. Level 2 (RR-CDF, "who owns whom") gives
  direct and ultimate parents, plus reporting exceptions.
  [LEI-CDF 3.1](https://www.gleif.org/en/lei-data/access-and-use-lei-data/level-1-data-lei-cdf-3-1-format).
- SEC, [Accessing EDGAR data](https://www.sec.gov/search-filings/edgar-search-assistance/accessing-edgar-data)
  and the [EDGAR API documentation](https://www.sec.gov/edgar/sec-api-documentation): a CIK is
  assigned when a filer signs up to file, including foreign companies, funds and individuals.
  `data.sec.gov/submissions/CIK##########.json` takes the 10-digit CIK with leading zeros.
  Automated access is limited to 10 requests a second and should declare a User-Agent.
- ANNA, [ISIN Uniform Guidelines](https://anna-web.org/additional-resources/) (version of
  December 2026). Section 1.1: the ISIN identifies the instrument, not the market it trades on,
  except options, futures and commodities; fungible instruments share one ISIN. Section 4.2: the
  effect of corporate actions, e.g. no new ISIN for a change of name unless the shares are
  exchanged, a new one after a merger by amalgamation or a reverse split. Section 6: ISINs are
  never re-used. Section 7: structure and check digit. Section 9: LEI and ISIN linkage.
- ISO 10383 Registration Authority, [Market Identifier Codes](https://www.iso20022.org/market-identifier-codes)
  and its Release 2.0 factsheet. Operating and segment MICs: a segment is a section of a market
  that specialises in some instruments or is regulated differently, and it names its operating
  MIC. Status: active, updated, expired. Creation, last update and expiry dates, the operator's
  LEI, and the market category. The list is published monthly. `XOFF` and `XXXX` are in the list
  itself.
- [OpenFIGI API](https://www.openfigi.com/api): what the prototype uses to name ISINs.
