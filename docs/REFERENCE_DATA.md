# Reference data

This is the design of the reference data in markets-core. It answers: **which legal entity issued
this instrument, and where did this trading line trade on a given date?** The answer has to work
for a bond that is listed nowhere, for a ticker that changed hands, for an option whose contract
was adjusted, and for every past date as the database understood it then. Equities, bonds, funds,
options and futures share one model ([section 11](#11-instrument-families)).

It replaces the short sketch in [DESIGN.md, section 3](DESIGN.md#3-identity-clocks-and-numbers).
The tables are in [`sql/reference_data.sql`](../sql/reference_data.sql) (PostgreSQL 17 or later,
schema `ref`). The worked rows are in
[`sql/reference_data_examples.sql`](../sql/reference_data_examples.sql), and the worked extension
(adding warrants) in [`sql/reference_data_warrant.sql`](../sql/reference_data_warrant.sql). The
as-of queries are tests in [`sql/tests/reference_data_test.sql`](../sql/tests/reference_data_test.sql).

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
11. [Instrument families](#11-instrument-families)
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
`_relationship`, `_succession` or `_terms`, plus `identifier` and `listing`, holds dated facts.
Each of their rows cites one resolution (second diagram).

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
    INSTRUMENT ||--o{ INSTRUMENT_RELATIONSHIP : "has underlying, contract of (dated)"
    INSTRUMENT ||--o{ TERMS : "debt, option, futures product or contract terms (dated)"
    INSTRUMENT_CLASS ||--o{ TERMS_CLASS : "which terms apply"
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
- No backdating (RD011): a decision is dated when it is recorded (leave `decided_at` out and
  the database sets it to `recorded_at`), and a fact is written, and closed, in the transaction
  that records the decision dating it. So a belief starts and ends no earlier than its
  recording, and what an as-of query answered about a past moment does not change later. A
  transaction that rebuilds a past belief declares a backfill ([`backfill`](#provenance)); its
  own decisions may then be dated earlier.
- The guards below, the foreign keys and the "one at a time" constraints are checked when the
  transaction commits, on the rows as they then stand, whether they were written in several
  statements, in one multi-row insert or in a data-modifying CTE
  ([section 7](#7-the-resolution-record)). Rows may come in any order, but for one: a fact
  before its anchor, a corrected row before the closing of the row it replaces, a decision
  before its evidence and basis, a row written and closed. The exception is a fact before its
  decision. Outside a backfill the database dates the decision when it records it, so a fact
  cannot state its `known` in advance: write the decision first and leave `known` out. Inside a
  backfill the decision's date is given, and a fact written first gives the same `known`. Each check
  reads the row as the transaction left it. `SET CONSTRAINTS ALL IMMEDIATE` checks at the end of
  each statement instead. A check run on its own before the rows it reads are written (`SET
  CONSTRAINTS <name> IMMEDIATE`) fails rather than pass on nothing, and a row written after a
  check that it affects re-runs that check. Primary and unique keys stay per statement.
- Writers use READ COMMITTED (the default). REPEATABLE READ and SERIALIZABLE are refused
  (RD009): a check that waited for a concurrent writer would still read its old snapshot, and
  serializable conflict detection does not cover a writer beside one that is not serializable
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

**`backfill`**: a declared backfill, one row in the transaction that rebuilds a past belief (a
first load of history, the worked examples). That transaction's decisions may be dated before
they were recorded, and the facts they write and close are known from those dates. Facts citing
a decision of another transaction never are. `ref.why` names the backfill of each decision it
covers. A transaction is told by its id and its start, so a backfill restored from another
server, whose ids this one may allocate again, covers nothing here. Append-only; one per
transaction.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `reason` | text | no | why the past is rebuilt |
| `declared_by` | text | no | who or what declared it: a loader, a file |
| `recorded_at`, `recorded_xact`, `xact_started_at` | timestamptz, xid8, timestamptz | no | set by the database: when, and in which transaction (its id and its start) |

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

**`instrument_class`**: an open list: `share_class`, `debt`, `fund_unit`, `option_series`,
`futures_product`, `futures_contract`, `index`, `other`. A new family is a new row
([section 11](#11-instrument-families)).

**`instrument`**: the anchor of one economically distinct instrument: one share class, one bond
issue or tranche, one ETF share class, one option series or futures contract on one market. It
is also the anchor of what such instruments point to and is not traded itself: a futures product,
an index. Key `instrument_id`. `class` is fixed for life.

**`instrument_detail`**: name over time. One at a time per `instrument_id`. `valid` is the
instrument's life: issue to maturity, redemption or cancellation; a derivative's first trading
day to its expiry.

**`party_role`**: an open list of roles an entity holds towards an instrument: `issuer`,
`guarantor`, `exchange` (lists a derivative and sets its terms) and `clearing_house` (its central
counterparty).

**`instrument_party`**: issuance, guarantees and contract roles as dated roles. Several `issuer`
rows at the same time are co-issuers. One at a time per `(instrument_id, role, entity_id)`.
Cardinality: an instrument has zero or more parties, so an issuer can be unknown; an entity is a
party to zero or more instruments.

**`instrument_succession`**: the instrument that replaced another, on `effective_on`. Kinds
follow ANNA's corporate-action vocabulary: `merger_by_amalgamation`, `reverse_split`,
`conversion`, `exchange`, `change_of_domicile`, plus `duplicate` (two records turned out to be
one instrument; the predecessor is the duplicate) and `other`. Both instruments keep their ids.
One at a time per `(predecessor_id, successor_id)`.

**`instrument_relationship`**: one instrument's dated relation to another, read as *instrument
`kind` related*. Kinds: `has_underlying` (an option on a share class, a futures product on an
index, a warrant on a share) and `contract_of` (a dated futures contract of its product). One of
each kind at a time per instrument, never to itself. Which instrument a source's underlying names
is a decision of its own, `subject_kind = 'underlying'`. A relationship that a rule or a person
decided is never replaced by a model's (RD005).

### Terms

Type-specific terms sit on the instrument or contract that owns them, in one table per kind of
terms. Each is a dated fact like the others, one period at a time per instrument, so an adjusted
option contract or an amended coupon is a new period on the same instrument.

**`terms_class`**: which terms table applies to which class: `debt_terms` to `debt`,
`option_terms` to `option_series`, `futures_product_terms` to `futures_product`,
`futures_contract_terms` to `futures_contract`. A family that shares another's terms (a warrant
has an option's) is a row here. Terms on an instrument of another class are refused at commit
(RD010). Rows are never updated or deleted (RD001), so terms accepted under a mapping stay valid.

**`debt_terms`**: a bond issue or tranche.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `currency` | text | no | the currency of the denomination and the payments |
| `denomination` | numeric | no | the smallest amount that can be held |
| `coupon_type` | text | no | `fixed`, `floating` or `zero` |
| `coupon_rate` | numeric | fixed: no; otherwise null | percent a year |
| `coupon_reference`, `coupon_spread` | text, numeric | floating: no; otherwise null | the reference rate as the terms name it, and the spread over it in percent a year |
| `coupon_frequency` | smallint | zero: null; otherwise no | payments a year: 1, 2, 4 or 12 |
| `day_count` | text | yes | as the terms name it: `ACT/ACT (ICMA)`, `30/360`, `ACT/360` |
| `maturity` | date | yes | null for a perpetual |

A guarantor is not a term: it is an `instrument_party` row with role `guarantor`, decided from
the guarantee itself, so its evidence is its own.

**`option_terms`**: a listed option series, or a warrant.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `put_call` | text | no | `put` or `call` |
| `exercise_style` | text | no | `american`, `european` or `bermudan` |
| `strike`, `strike_currency` | numeric, text | no | the strike per unit of the underlying |
| `expiry` | date | no | the expiration date |
| `multiplier` | numeric | no | exercising one contract pays `strike × multiplier` |
| `deliverable_units` | numeric | no | units of the underlying delivered per contract (100 for a standard equity option; 150 after a 3-for-2 split) |
| `deliverable_cash` | numeric | yes | cash an adjustment added to the deliverable, per contract, in `strike_currency` |
| `settlement` | text | no | `physical` (the deliverable changes hands) or `cash` (its value is paid) |

The underlying is an `instrument_relationship`, not a column, so that it is resolved and dated
like every other link.

**`futures_product_terms`**: what every contract of a futures product shares: `multiplier` (what
one `unit` of price is worth, in `price_currency`), `unit` (`index_point`, `barrel`,
`troy_ounce`, …) and `settlement` (`physical` or `cash`). The product's underlying and its
`exchange` and `clearing_house` roles sit on the product.

**`futures_contract_terms`**: one dated contract: `contract_month` (the first of the delivery
month) and `expiry` (the last trading day). Its product is an `instrument_relationship`
(`contract_of`).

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
`moved`, `merged`, `matured` (a bond's maturity, a derivative's expiry), `other`; only when
`valid` has an end). One at a time per
`listing_id`. A gap between two periods is a suspension or a relisting of the same line. A
listing with no period known at a time did not exist, as far as the database knew then.

### Identifiers

**`identifier_scheme`**: which schemes exist and at which level each attaches. Key `scheme`.

**`identifier`**: one identifier value held by one object over time. Key `identifier_id`.

| Column | Type | Null | Meaning |
|---|---|---|---|
| `scheme` | text | no | `lei`, `cik`, `isin`, `ticker`, `venue_line`, `venue_product`, or `<provider>.<type>` |
| `scope` | text | no | where the value is unique: `''` for global schemes; the operating MIC for a ticker; the MIC that assigned a trading-line id or a product code; a vendor's own scope if it has one |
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
  segment's operating MIC, whose periods must cover the range, not merely overlap it, at every
  moment the identifier is believed. So a correction of the segment's details (a move to
  another operator) must re-decide the tickers and trading-line ids it moves, in the same
  transaction.

### Series

**`series`**: the stream a feed delivers, keyed as the feed identifies it: `(feed, isin, mic,
currency, notation)`, unique with `NULLS NOT DISTINCT`. A null there means "this feed has no
such field", such as a pre-trade file without a currency. It never means "unknown". `isin` is
the feed's text as delivered, required, and ASCII letters and digits only: a row without an
ISIN, or with a blank one (spaces of any script included), gets no series. The other key fields,
when present, have their own strict forms: a MIC is four letters or digits, a currency three
letters, a notation four.
This is the key of the current schema. The domain types (`market-core`) already declare the key
per feed, without the notation ([DESIGN.md](DESIGN.md#3-identity-clocks-and-numbers)); the
schema follows in a later version.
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
  every day of the link's range, at every moment the link is believed: a correction of the
  segment's details must re-decide the links it moves, in the same transaction;
- at every moment the database's belief changed, the links it then held to a listing lie within
  the periods it then held for that listing. So a link is bounded by the listing's period, and a
  correction of the period must re-decide the links over it in the same transaction;
- a currency that differs from the line's, or a notation that does not fit the instrument's
  class (`notation_class`), is accepted only from a rule, and only under a recorded
  `feed_convention` that says what the feed's value means ([section 8](#8-from-a-feed-row-to-a-listing-and-a-series)),
  held over the link's whole range at every moment the link is believed: withdrawing or
  narrowing the convention must re-decide the links that rely on it, in the same transaction;
- the link's decision names, as its basis, the decisions of every fact the link relies on: the
  ISIN's assignments, the listing, its periods, and the convention it applies (RD008). That is
  what makes a link derived from a model's decision visible as one.

**`notation_class`**: which price notations fit which instrument class: `MONE` for share
classes, fund units, debt, option series and futures contracts; `PERC`, `YIEL` and `BAPO` for
debt. A futures product and an index trade nowhere and have none. Append-only, so a link
accepted under a row never loses it.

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
| `ref.isin_names_as_of(on_date, known_at)` | each instrument holding an ISIN that day, with its name that day and the decision behind the name: what a reader shows beside an ISIN |
| `ref.listings_as_of(on_date, known_at)` | each admitted listing with instrument, ISIN, name, MIC, operating MIC (an operating venue's own; a segment's from its details, NULL when none is known that day), currency, ticker |
| `ref.series_as_of(on_date, known_at)` | each linked series with its instrument, listing and the deciding method as published |
| `ref.why(resolution_id)` | one decision with its evidence, basis and rejected alternatives, as JSON; `method` is the published method |
| `ref.option_series_with_terms(mic, underlying_id, terms, on_date, known_at)` | the option series on that market and underlying whose terms, every column of `option_terms` given as JSON, are exactly `terms` on that day: the identity rule of [section 11](#when-two-source-records-are-the-same-instrument) |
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
| `venue_product` | instrument | the venue | the venue's code for a derivatives product (a futures product); scope: a MIC |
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
| recorded | `known` on every fact | when this database started, and stopped, believing it; its start is the decision's `decided_at`, which is the decision's recording outside a [backfill](#provenance) |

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

The steps may come in any order: everything is checked at commit. `t` is the moment the new
decision was recorded (outside a backfill), so a correction changes the belief from then on and
never what an earlier as-of query answered.

The old rows, and the decision that wrote them, stay. A correction re-decides, in the same
transaction and at the same moment, the rows that relied on what it changes, so that nothing is
believed at any time against what was then believed about it
([example](#10-worked-examples): series 505, re-decided by decision 78 when decision 54 ended
its line):

| Corrected | Re-decided with it |
|---|---|
| a listing's period | the series links to that listing |
| an ISIN's assignment | the series links of that ISIN |
| a segment's details (its operating MIC) | the tickers and trading-line ids on its lines, and the series links to its lines keyed by another MIC |
| a feed convention | the series links that apply it |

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
instrument, a feed row to a listing, two source records to the same instrument, the instrument
an underlying names, and a fund to its manager. Every decision is one row in `resolution`, and every fact row cites the decision
that justifies it. Several rows can cite one decision: a GLEIF record yields a detail row and an
LEI row.

| Column | Null | Meaning |
|---|---|---|
| `subject_kind` | no | what was decided: `identifier`, `entity`, `instrument`, `party`, `venue`, `listing`, `series`, `same_entity`, `same_instrument`, `relationship`, `succession`, `underlying` |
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
| `decided_at` | no | when; later than what it supersedes. Left out, the database sets it to `recorded_at`, the only value it may have outside a declared backfill |
| `recorded_at`, `recorded_xact`, `xact_started_at` | no (`xact_started_at`: null on decisions recorded before it was added) | set by the database: when, and in which transaction (its id and its start), the decision was written |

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
insert, and only set values: a decision's or a backfill's `recorded_at` (the clock time it was
written), `recorded_xact` and `xact_started_at`, a decision's `decided_at` when it is left out,
and a fact's `known` when it is left out. Everything else is one check, run at commit (or at
the end of each statement under `SET CONSTRAINTS ALL IMMEDIATE`) on the rows as they then stand;
foreign keys and "one at a time" constraints are `DEFERRABLE INITIALLY DEFERRED` too. As a
transaction writes, each row adds to the transaction's queue (`ref.pending_check`, which only the
check reads and writes, through two trigger functions that run as the schema's owner, only on
`ref`'s tables, and that no other role may attach to a table) what it may have changed: the decision, the fact as written, the ISIN,
listing, venue or feed convention whose links it bears on, the series link itself
(`ref.row_entries`). The check locks what the queued entries are validated under, in one order
("Concurrent writers", below), then validates each entry once, however many rows queued it. A
forward reference, a cycle in `supersedes`, or a decision written in the same statement as the
rows that cite it, or after them, is therefore judged on the final state, not on what a row could
see when it was inserted. A row written after the check ran queues again what it touches, so
every row that could change a passed check's answer has it checked again: a basis that makes a
decision derive from a model re-checks what that decision wrote, an ISIN assignment, a listing
period or a convention re-checks the links that rely on it, and a relationship re-checks the
others of its instrument. The check is wired as one deferred constraint trigger per kind of entry
(`g90_check_series_link` validates new series links, `g90_check_isin_fit` the links over an ISIN,
`g90_fact_time` the times of facts, and so on), so `SET CONSTRAINTS <name> IMMEDIATE` runs one
kind early; run before a row it reads exists (a series, a listing or its venue, an instrument, a
decision), it fails (SQLSTATE 23503) rather than pass on nothing.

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
   - it cannot replace an instrument relationship (an underlying, a contract's product) that a
     rule or a person decided: a relationship published as a model's is refused where the
     database already held another related instrument, over part of its range, on a decision
     that was not a model's;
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
10. **The past is not rewritten unseen** *(enforced)*. A decision is dated when it is recorded,
    and a fact is written and closed in the transaction that records the decision dating it
    (RD011), so a belief starts and ends at its recording. A reader who asked what was believed
    at a moment gets the same answer later. Rebuilding a past belief (a first load of history)
    needs a declared backfill, a `backfill` row in the same transaction; it covers only the
    decisions that transaction records, and `ref.why` names it. What remains is the time from a
    decision's recording to its commit: a reader asking, meanwhile, about a moment after the
    recording sees the rows only once they are committed.

**The writer role.** The guards are triggers, and the owner of a table or of a function in
`ref`, or a superuser, can switch them off: disable a trigger, replace a trigger function, or
set `session_replication_role`. Loaders and services therefore log in as a role that is none of
these and is a member of `ref_writer`:

```sql
CREATE ROLE loader LOGIN;      -- a name of your choosing; its password as your deployment sets it
GRANT ref_writer TO loader;
```

`ref_writer` reads everything in `ref`; inserts sources, source records, decisions with their
evidence, alternatives and basis, backfills, anchors, series and facts; and closes a fact, by an
update of `known` alone. It cannot update or delete anything else, truncate, add to the
vocabularies (classes, notations, terms, roles, identifier schemes: the schema's owner extends
those, as in [section 11](#adding-a-family)), create anything in `ref`, or alter what is there.
Applying `sql/reference_data.sql` creates the role when it is missing (which needs `CREATEROLE`),
takes all its privileges away, and grants these back only in the statement that first checks
the role, so a role it refuses keeps none, even under psql's statement-by-statement commits. It
refuses a role that is a superuser, may
set `session_replication_role`, belongs to any other role (whose privileges it could inherit, or
switch to with `SET ROLE` and back), or owns the schema, a table or a function in it
(`ref.writer_role_unsafe`). The login roles of loaders should, likewise, belong to nothing else. The owner applies the schema and extends
the vocabularies; nothing else needs it.

**Concurrent writers.** What a concurrent writer may be changing is validated under a
transaction-scoped advisory lock: one listing's links and periods under that listing's, one ISIN's
assignments and links under the ISIN's, one venue's details and the tickers, trading-line ids and
series links on its lines under the venue's, one feed's conventions for one reported value and
the links that apply them under that convention's, one instrument's relationships of one kind
under theirs. A new series link takes its ISIN's and its listing's locks, which its basis relies
on, and its venue's and its conventions' where it depends on them. The terms check (RD010) reads
an instrument's class, which never changes, and a `terms_class` row, which is never withdrawn, so
it needs no lock. A second writer's check waits until the first transaction ends, then reads what
it committed (READ COMMITTED takes a new snapshot per statement), so a listing correction and a
new link to it cannot both pass against each other's old state. REPEATABLE READ and SERIALIZABLE
are refused, because after the wait they would still read the snapshot from before it;
serializable conflict detection would not make up for that, since it covers only writers that are
all serializable.

**One lock order.** The check takes its locks before it reads, and at commit takes them all at
once: the first time it runs, it works out the lock key of every entry the transaction queued
(from rows that never change: series, listings, venues, instruments) and locks each once, in
ascending order of its 64-bit lock id (`hashtextextended` of the key, `ref.check_lock_keys`). Two
writers checking at commit take their locks in the same order, so one waits for the other and
neither deadlocks. When each check locked as it met its row, two transactions that linked series
to two listings in opposite orders could each hold one lock and wait for the other, and one was
refused. A writer that runs the check early (per statement, or one kind by name) locks, at each
run, what has been queued since the last, in the same order; across runs its locks follow its
statements, as row locks do. An entry is locked only once every row its locks follow from is
written (a link's series, instrument and listing): a link written before its instrument cannot
have the lock of the convention its instrument's class needs counted as taken. A row another
transaction commits while this one is locking (a series it links to by id, say) can bring in a
lock below one already taken. Waiting for it could close a cycle with a writer that took it in
order, so such a lock is taken at once or not at all: when another writer holds it, the
transaction is refused as a serialization failure (SQLSTATE 40001) and can be retried. A row
this transaction wrote itself, after running a check early, is waited for as usual. The Python suite tests this with two connections, for a listing
correction, a venue correction and an ISIN assignment, and with three for the lock order. The
queue costs a little on every row: a bulk load checked at commit takes about a fifth longer than
with the per-row checks this design replaced, and one checked per statement about two thirds
longer, so load in large transactions and check at commit.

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
| "prefer the home market's listing" | kept only to choose among listings that give different names (version 2 of the rule, below): the name belongs to the instrument, so where they agree it does not matter which listing OpenFIGI answered with |

The prototype's table can later become a view over `ref`. That change is not part of this
design.

**The rule as `markets-engine` applies it** (`openfigi-isin-name` version 2;
`market_store::names`, `market_ingest::OpenFigi`). Every ISIN the store takes in is queued
(`ingestion.name_queue`) and asked about, many per request. Each ISIN's part of the answer is a
`source_record` from `openfigi`, keyed `ID_ISIN:<isin>`, with that part as `content`, byte for
byte, and its SHA-256, retrieved when the transaction that records it starts. Then, under the
ISIN's lock (`ref.isin:<isin>`, the one the commit check takes):

| OpenFIGI's answer | What is recorded | Asked again |
|---|---|---|
| one name, no instrument holds the ISIN | a decision (`instrument`, `{"isin": …, "source": "openfigi"}`, `linked`) that creates an instrument, the `isin` identifier on it and an `instrument_detail` with the name, all citing it | never |
| one name, one instrument holds the ISIN and has no name | the decision attaches the name to it; its basis is the decision of the ISIN's identifier | never |
| one name, the instrument has a name already | nothing: names are not compared | never |
| one name, several instruments have held the ISIN | a decision held as `ambiguous`, the instruments as alternatives | after a week |
| several names | the name of the listing on the ISIN's home market (OpenFIGI's exchange code for the ISIN's country, the prototype's table), else on London (`LN`), else of the first listing, recorded as one name would be; the decision's reason names the names passed over | never |
| no name (a warning, or no listing) | no decision, as in the table above | after a week |
| a failed job, or a malformed answer | nothing | after an hour |

Version 1 held an answer with several names as `ambiguous`, so such an instrument stayed unnamed
where the prototype named it; version 2 chooses as the prototype does. A name is never used to
join records (rule 7), so choosing one listing's name decides nothing else. A source without such
an order can still answer with several names (`NameAnswer::Conflicting`), held as `ambiguous`.
A later decision of the rule for the same ISIN supersedes its last held one. The class of a new
instrument is what every listing's `marketSector` and `securityType2` agree on: `Corp`, `Govt`,
`Muni`, `Mtge` or `M-Mkt` is `debt`; `Index` is `index`; `Equity` with `Common Stock` or
`Preference` is `share_class`; `Equity` with `Mutual Fund` is `fund_unit`; anything else, or
listings that disagree, is `other` (an option or a future needs terms a name lookup does not
give). Ticker, exchange code and FIGIs stay in the source record; the rule attaches them to
nothing. A reader takes names from `ref.isin_names_as_of`.

## 10. Worked examples

[`sql/reference_data_examples.sql`](../sql/reference_data_examples.sql) loads one story, from
2023 on, in one transaction. Its decisions carry the dates they were made, years before the
load, so the file declares a backfill (and so does the warrant extension). Every
company, LEI, ISIN, CIK, FIGI, ticker and trading-line id in it is invented, and so is every
venue except `XOFF`, which is real. What was checked, on 2026-12-18:

- ISINs start with `QZ`, an ISO 3166 user-assigned code that is never a country, so no
  numbering agency allocates it. Their check digits are correct. OpenFIGI's mapping API knows
  none of them.
- LEIs start with `ZZZZ`, and their check digits are correct. GLEIF's API has no record for any
  of them, nor any LEI starting with `ZZZZ`. That is the state on that day, not a reservation.
- CIKs are `00999900nn`, above the numbers EDGAR has allocated. EDGAR's submissions API has none
  of them. The range is not reserved either.
- MICs `ZXAA`, `ZXAB`, `ZXBA`, `ZXBB` and `ZXFA` are not in the ISO 10383 list. `XOFF` is real: ISO
  10383's own code, copied from the published list.
- FIGIs start with `ZZG`; OpenFIGI knows neither.
- Tickers (`ZZAM`, `ZZAL`, `ZZCV`, `ZZCG`, `ZZCU`, `ZZBWA`, `ZZBWB`, `ZZNEE`, `ZZBWW`), the product
  code `XLC` and the trading-line ids were not checked against every venue in the world and may
  exist somewhere. They mean something only under their operating MIC, and these are scoped to
  the invented MICs above.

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

The instrument families ([section 11](#11-instrument-families)), in the same file:

| Case | Rows | What the tests show |
|---|---|---|
| One listing query for every family | `ref.listings_as_of` on 2026-01-15 over instruments 211–231 | one line each for the share classes, the listed bond, the ETF, the options and the futures contracts; none for the perpetual notes, the index, the futures product, or the warrant before its first day (test 13) |
| An ETF share class | 215 (`QZ90155070E9`, `fund_unit`), issued by sub-fund 127, which is `subfund_of` umbrella 126 and `fund_managed_by` 128; listed on `ZXAB` | (test 13) |
| Two equity classes of one issuer | 211 (class A, `QZ51203311A9`) and 212 (class B, `QZ51203312B5`), both issued by Brightwater (121), each with its own line on `ZXAB` | two instruments, two ISINs, two tickers (test 14) |
| Two bond issues of one issuer | 213 (3.50% fixed, annual, ACT/ACT, EUR 100,000, maturing 2030-06-10, listed until it matures) and 214 (3-month EURIBOR + 2.75%, quarterly, EUR 1,000, perpetual, unlisted), both issued by Halden Energy Finance (123); 213 guaranteed by Halden Energy ASA (122) | terms on each issue; the guarantor from its own decision (137, manual) citing the guarantee (test 14) |
| Two options differing only by strike | 216 and 217: calls on 211, European, EUR, expiring 2026-06-19, multiplier 100, physical, strikes 40 and 45; each its own ISIN and line on `ZXFA`; exchange 124, clearing house 125 | every term equal but the strike; the underlying's issuer (121) is no party of the options (test 15) |
| An adjusted contract | a 3-for-2 split of 211 from 2026-03-02, learned 2026-02-20: 216 and 217 deliver 150 shares from that day | dated terms on the same instrument, and the belief before the notice (test 15) |
| Two records, one instrument | the agency's ISIN record for 216 (decision 169) and the exchange's series record | a `same_instrument` decision by terms, 217 rejected for its strike (test 15) |
| Two delivery months on one index | product 219 (`XLC` on `ZXFA`: EUR 10 per index point, cash) on index 218 (never listed); contracts 220 (March 2026, expiring 2026-03-20) and 221 (June 2026, 2026-06-19), each `contract_of` 219 | the product owns multiplier, unit, settlement, underlying and roles; each contract its month and expiry; series 511 on the March line (test 16) |
| Adding a family | [`sql/reference_data_warrant.sql`](../sql/reference_data_warrant.sql): warrant 231 of Example Bank (129) on 211, listed as 421 | no existing id or answer changes (`test_adding_a_family_keeps_every_existing_id_and_answer`); its underlying chosen by a model and published as one (test 17) |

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
| 101–136, 151–154, 161–166, 181: the families' venue, entities, instruments, terms, lines and series | rule | linked |
| 137: Halden Energy ASA guarantees the 2030 notes, from the guarantee | manual | linked |
| 162, 167, 168: underlyings by ISIN (167 and 168 reject class B) | rule `underlying-by-isin` | linked |
| 169, 170: the agency's ISIN record names option series 216 (or 217) | rule `same-instrument-by-terms` | linked |
| 171, 172: the split adjusts 216 and 217 from 2026-03-02 | rule `venue-adjustment-notice` | linked, supersedes 165 and 166 |
| 194: the warrant's underlying, named only as "Brightwater Holdings N.V. ordinary shares" | rule | held (ambiguous): two share classes |
| 195: class A, from the strike and both classes' closing prices (venue A's record of 2026-03-09) | model, 0.86 | linked, supersedes 194 |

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

## 11. Instrument families

Every family uses the same anchors: an instrument with a class, its details and parties,
identifiers at their own level, zero or more listings on venues, the series feeds deliver, and
the resolution record. A family differs in three places only: its class, the table its terms sit
in, and which roles and instrument relationships it uses. The same listing query
(`ref.listings_as_of`) answers for all of them, and gives nothing for an instrument that has no
line, without a special case ([test 13](../sql/tests/reference_data_test.sql)).

| Family | Class | One instrument is | Terms | Parties | Relationships | Listings |
|---|---|---|---|---|---|---|
| Equity | `share_class` | one share class | none | `issuer` | | zero or more, one ISIN for all of them |
| ETF and other funds | `fund_unit` | one share or unit class of a fund or sub-fund | none | `issuer`: the fund or sub-fund | entities: `subfund_of`, `fund_managed_by` | zero or more |
| Bond | `debt` | one issue or tranche | `debt_terms` | `issuer` (co-issuers), `guarantor` | | zero or more |
| Listed option | `option_series` | one series on one market | `option_terms` | `exchange`, `clearing_house` | `has_underlying` | its market's line |
| Futures product | `futures_product` | one product of one exchange | `futures_product_terms` | `exchange`, `clearing_house` | `has_underlying` | none |
| Futures contract | `futures_contract` | one delivery month on one market | `futures_contract_terms` | its product's | `contract_of` | its market's line |
| Index | `index` | one index, a referential instrument | none | | | none |
| Warrant (the worked extension) | `warrant` | one warrant | `option_terms` | `issuer` | `has_underlying` | zero or more |

### Equities and funds

An equity is modelled at share-class level. Two classes of one issuer, say voting class A and
restricted-voting class B, are two instruments with two ISINs and the same `issuer`; they never
share a line. An ETF share class is a `fund_unit` issued by its sub-fund, which is a legal entity
of its own (sub-funds can hold LEIs of their own). The umbrella and the manager are relations
between entities (`subfund_of`, `fund_managed_by`), not parties to the share class. Each share
class of a fund (another currency, distributing or accumulating) is an instrument of its own.

### Bonds

A bond is modelled at issue or tranche level: what one ISIN names. A tap that is fungible with
the issue shares its ISIN and is the same instrument. A tranche with an ISIN of its own is an
instrument of its own; when it later becomes fungible with the issue, the tranche is succeeded by
the issue (`instrument_succession`, kind `exchange`). The terms are on the issue
(`debt_terms`): currency, denomination, coupon type with its rate or reference and spread,
frequency, day count, and the maturity, which a perpetual does not have. Terms that change (a
step-up, an amendment) are a new dated period.

A guarantor is a party with the role `guarantor`, decided from the guarantee itself. Its decision
is not the issue's: it cites the guarantee as evidence, so "who guarantees this, and how do we
know" has its own answer ([test 14](../sql/tests/reference_data_test.sql)).

### Listed options

ANNA allocates the ISINs of listed derivatives per market, so an option series is one instrument
per market, with that market's line. Its terms (`option_terms`) are the put or call, the exercise
style, the strike and its currency, the expiry, the multiplier, the deliverable and the
settlement. The underlying is an `instrument_relationship` (`has_underlying`), decided like
every other link.

The derivative's roles are its own: the `exchange` that lists it and sets its terms, and the
`clearing_house`. The issuer of the underlying share class stays on the share class; it is never
copied to the option. Where a source names the clearing house as the option's issuer, as the
clearing house of US listed options does, that clearing house also holds `issuer` on the option.

**Adjusted contracts.** A corporate action of the underlying (a split, a special dividend, a
merger) adjusts the contract, not its identity. The exchange's notice is evidence for a decision
that supersedes the one that wrote the terms; it closes the old period in `known` and writes the
terms before and after the effective date. A 3-for-2 split, for example, makes one contract
deliver 150 shares instead of 100, with strike and multiplier unchanged; a cash distribution
adds `deliverable_cash`; a merger moves `has_underlying` to the successor from the effective
date. The instrument and its ISIN stay. If the numbering agency allocates a new ISIN for the
adjusted contract, the adjusted contract is a new instrument, succeeded from the old one
(`instrument_succession`).

### Futures

A futures product and each of its dated contracts are separate instruments. The product
(`futures_product`, found by the exchange's product code, `venue_product`) owns what every
contract shares: the multiplier and unit (EUR 10 per index point), the price currency, the
settlement method, the underlying, and the `exchange` and `clearing_house` roles. It is not
traded and has no line. Each contract (`futures_contract`) owns its delivery month and its expiry,
has its own ISIN and its line on its market, and is `contract_of` its product. The terms of one
contract, as of a date:

```sql
SELECT t.instrument_id, t.contract_month, t.expiry, p.multiplier, p.unit, p.price_currency,
       p.settlement, u.related_id AS underlying_id
FROM ref.futures_contract_terms t
JOIN ref.instrument_relationship k ON k.instrument_id = t.instrument_id AND k.kind = 'contract_of'
JOIN ref.futures_product_terms p  ON p.instrument_id = k.related_id
JOIN ref.instrument_relationship u ON u.instrument_id = k.related_id AND u.kind = 'has_underlying'
WHERE t.instrument_id = 220
  AND date '2026-01-15' <@ t.valid AND date '2026-01-15' <@ k.valid
  AND date '2026-01-15' <@ p.valid AND date '2026-01-15' <@ u.valid
  AND now() <@ t.known AND now() <@ k.known AND now() <@ p.known AND now() <@ u.known;
```

An underlying is always an instrument id. It can be a traded instrument (a share class, a bond
for a bond future, another futures contract for an option on futures), or a reference that is not
traded, such as an index: ANNA allocates ISINs to indices, and an index is an instrument of class
`index` with no line. A commodity grade or an interest rate becomes a referential instrument of a
class added for it.

### When two source records are the same instrument

That question is a decision (`subject_kind = 'same_instrument'`), recorded as every other one:
method, evidence (both records), confidence, and the candidates rejected. What decides it:

1. **An identifier at the instrument's level.** Two records that give the same ISIN at the same
   time name the same instrument; a rule links them. Two different ISINs name two instruments;
   the database refuses one instrument holding both at once, whatever the method.
2. **Without a shared identifier, the family's identity terms, all of them, against exactly one
   candidate.**
   - Listed option: the market, the underlying (resolved), and every column of `option_terms`
     as of the record's date: put or call, exercise style, strike and strike currency, expiry,
     multiplier, deliverable units and cash, settlement. The deliverable matters: after a split,
     an adjusted series delivering 150 shares and a new standard series delivering 100 are two
     instruments with otherwise equal terms. `ref.option_series_with_terms` is this rule.
   - Futures product: the exchange's operating MIC and its product code.
   - Futures contract: its product and its delivery month.
   - Warrant: the issuer, the underlying, and every column of `option_terms`: put or call,
     exercise style, strike and strike currency, expiry, ratio (multiplier and deliverable) and
     settlement. A European warrant and an American one with otherwise equal terms give
     different rights and are two instruments. `ref.warrants_with_terms`, defined with the
     extension, is this rule.
   - Share class, fund unit, bond: no set of terms is enough. A record without an ISIN is a new
     instrument; two such instruments are joined only by a person or a rule with stronger
     evidence, as a `duplicate` succession. Names never join records.

   A rule links when every term agrees with exactly one candidate, and lists the others as
   alternatives with the term that differs. One term that differs means another instrument. A
   term the record lacks, or several candidates, is `held` as ambiguous. A model may choose only
   where nothing contradicts any candidate, and is published as a model's.
3. **What the decision writes.** The second record's identifiers, and any terms not yet known,
   on the existing instrument. Terms that disagree cannot be written: an instrument has one
   period of terms at a time.

### Which instrument an underlying names

Also a decision (`subject_kind = 'underlying'`), and the source decides how it is made. A source
that names the underlying by an identifier is resolved by a rule (`underlying-by-isin`), with the
decision that assigned the identifier as its basis. A source that names it only by text is held
as ambiguous or as having no candidate; a model may then choose among candidates nothing speaks
against, and its link is published as a model's (the warrant's underlying in the worked
extension). An identifier that the source gives and no instrument holds is held, never resolved
by a name. A model never replaces an underlying a rule or a person decided: once a rule has
resolved it by ISIN, only a rule or a person can move it (RD005).

### Adding a family

The procedure, worked in [`sql/reference_data_warrant.sql`](../sql/reference_data_warrant.sql). It
changes the vocabularies, so the schema's owner runs it, not `ref_writer`:

1. **A class:** a row in `instrument_class`.
2. **Its price notations,** if it trades: rows in `notation_class`.
3. **Its terms.** If another family's terms describe it, a row in `terms_class` and no new
   table. Otherwise a new `<family>_terms` table keyed by `instrument_id`, ending with the five
   columns every fact table has (`valid`, `known`, `resolution_id`, `outcome` and the foreign key
   to the decision) and the "one at a time" constraint, listed in the guard wiring of
   `sql/reference_data.sql` (among the facts, with `fact terms` in the queue's kinds, and under
   `fact_time` and `check_terms_class` in the checks) and in `terms_class`.
   Applying that file then makes its foreign keys and constraint deferred and grants the writer
   role what it has on every fact table.
4. **Its roles:** rows in `party_role` for roles not there yet.
5. **Its identity rule:** which identifiers and which terms decide that two records are the
   same instrument, as above; where terms decide, every column of its terms table, as a
   function the resolver calls (`ref.option_terms_key` gives an option-terms row's key).

Nothing else changes: no existing row, column or id, and every query gives the same answers for
the instruments that were there before. For warrants: a class `warrant`; `MONE`; the option's
terms (call or put, strike, expiry, exercise style, settlement; the ratio is the multiplier and
the deliverable), so one `terms_class` row; no new role, since the issuing bank is the `issuer`;
the underlying as `has_underlying`; one ISIN per warrant whatever market lists it, so its lines
are listings like a share's. `test_adding_a_family_keeps_every_existing_id_and_answer` loads the
examples, records what every as-of read answers, loads the warrant, and checks that every earlier
answer is still given and that only the warrant's rows were added.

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
- **Settled:** a ticker's scope and a series' MIC are checked against the venue's details at
  every moment they are believed, and a link's conventions likewise. A correction of a
  segment's operator, or the withdrawal or narrowing of a convention, is checked against the
  tickers, trading-line ids and links on it, under a lock on the venue or the convention, and
  must re-decide those it moves in the same transaction. `notation_class` became append-only for
  the same reason.
- **Settled:** foreign keys and the "one at a time" constraints are `DEFERRABLE INITIALLY
  DEFERRED`, so the rows of a transaction may be written in any order. Primary and unique keys
  stay immediate, because foreign keys reference them.
- **Settled:** a belief starts and ends no earlier than its recording, outside a declared
  backfill (RD011). `decided_at` is never later than `recorded_at`, so the database sets one to
  the other: a writer leaves `decided_at` out, and a decision dated otherwise needs a backfill.
  Facts are written and closed in the transaction that records the decision dating them. What
  remains is the time from a decision's recording to its commit.
- **Open:** a backfill covers one transaction. A history too large for one would need several,
  or a backfill that spans transactions and is closed when done; and it says nothing of how far
  back its decisions may be dated. Is a bound needed?
- **Settled:** loaders and services write as members of `ref_writer`, which owns nothing in
  `ref` and cannot switch the guards off; applying the schema refuses a role that could.
- **Open:** a reader role. Readers need only `SELECT` on `ref`; none is created yet.
- **Open:** the role's name is fixed (`ref_writer`) and roles are shared by every database on a
  server. Two `ref` schemas in two databases of one server share it, which is harmless, since
  its privileges are per database; should a deployment be able to name it?
- **Open:** who may make manual decisions, and how `decided_by` names them.
- **Open:** keeping source content. GLEIF data is free to reuse and EDGAR data is public, but a
  vendor's terms may forbid storing its records. Keep only a digest for those?
- **Open:** dates or timestamps for `valid`. A day is enough for listings and names; is it for
  intraday events?
- **Open:** fungible multi-listed options. US equity options trade on several exchanges and clear
  as one contract. This design follows ANNA's per-market allocation (one instrument per market);
  a feed keyed by the clearing house's symbol would need its series linked across markets.
- **Open:** baskets and composite deliverables. An instrument has one underlying at a time, and an
  option one deliverable (units of the underlying plus cash). An option adjusted into shares of
  two companies, or an option on a basket, needs a table of components.
- **Open:** option products. Futures have a product that owns the shared terms and roles; option
  series carry their exchange and clearing house each. Is an option class (all series on one
  underlying on one exchange) worth its own instrument?
- **Open:** the identity rule for derivatives (section 11) is applied by the resolver
  (`ref.option_series_with_terms` for options). The database does not refuse two instruments
  with identical terms, nor check the class of the instrument at the other end of `contract_of`
  or `has_underlying`. Should it?
- **Open:** a line should end no later than its instrument's life (a bond's maturity, a
  derivative's expiry). The tests check it for the worked rows; the database does not, because a
  correction of an instrument's life would then have to re-decide its listings, as a listing's
  correction re-decides its series links. Should it?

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
- OCC, [equity options product specifications](https://www.theocc.com/clearance-and-settlement/clearing/equity-options-product-specifications):
  a standard equity option covers 100 shares of its underlying; a corporate action can adjust the
  deliverable, the strike or the multiplier of the existing contracts, as `option_terms` periods
  record.
- CME Group, [E-mini S&P 500 product overview](https://www.cmegroup.com/education/lessons/product-e-mini-s-and-p):
  a contract unit of USD 50 times the index, quarterly contract months (March, June, September,
  December), cash settlement. The model of a product and its dated contracts follows it.
- ESMA, [FIRDS](https://registers.esma.europa.eu/publication/searchRegister?core=esma_registers_firds):
  instrument reference data per instrument and trading venue: ISIN, CFI, name, issuer LEI, MIC,
  and for derivatives the expiry, price multiplier, underlying (ISIN or index), option type,
  strike and its currency, exercise style and delivery type. The terms tables carry the same
  fields.
