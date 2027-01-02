"""What the fundamentals endpoints (markets_core.fundamentals) ask of the schema `fundamentals`,
which the Rust crate market-fundamentals owns and fills, and of the reference data in `ref`.

A symbol is a row of `fundamentals.universe_member`, which names a listing; its company is the
issuer of the listing's instrument as now believed (`upper_inf(known)`) on the day the symbol was
last seen. A symbol whose issuer is not known yet has no company, so nothing but itself to show.

Amounts are in the company's reporting currency. Figures are only compared, or added up, where
they share a currency and their dates follow on: a company that moved its year end has quarters
numbered in a row with months between them.
"""

import re
from base64 import urlsafe_b64decode, urlsafe_b64encode
from collections.abc import Iterable
from datetime import date, datetime
from decimal import Decimal
from itertools import groupby
from typing import NamedTuple

import psycopg
from pydantic import AwareDatetime, TypeAdapter

# A unit that is a currency; the others are such as `shares` and `USD/shares`.
CURRENCY = re.compile("[A-Z]{3}")

# Each symbol with its company and how far that company's load has come. A company several sources
# report is as the one that has loaded says, and of several issuers the first recorded counts.
MEMBERS = """
SELECT m.universe, m.symbol, m.name, m.kind, m.sector, m.industry, m.country_name AS country, m.last_seen,
       i.entity_id AS company_id, r.state, r.fiscal_year_end, r.reporting_currency, r.loaded_at
  FROM fundamentals.universe_member m
  JOIN ref.listing l USING (listing_id)
  LEFT JOIN LATERAL (
       SELECT p.entity_id FROM ref.instrument_party p
        WHERE p.instrument_id = l.instrument_id AND p.role = 'issuer'
          AND upper_inf(p.known) AND p.valid @> m.last_seen
        ORDER BY p.entity_id LIMIT 1) i ON true
  LEFT JOIN LATERAL (
       SELECT x.* FROM fundamentals.reporter x WHERE x.entity_id = i.entity_id
        ORDER BY (x.state = 'loaded') DESC, x.source, x.source_key LIMIT 1) r ON true
"""
# A universe's latest observation; its members are the symbols last seen then.
OBSERVED = (
    "(SELECT universe, max(last_seen) AS last_seen FROM fundamentals.universe_member GROUP BY universe)"
)


class UnknownSymbol(LookupError):
    """No universe has, or had, the symbol."""


class AmbiguousSymbol(LookupError):
    """Universes use the symbol for different companies."""


def universes(cur: psycopg.Cursor) -> list[dict]:
    return cur.execute(
        f"""SELECT u.universe, u.country, u.source, u.description, max(o.last_seen) AS observed_on,
                   count(m.symbol) AS members, count(DISTINCT m.company_id) AS companies,
                   count(DISTINCT m.company_id) FILTER (WHERE m.state = 'loaded') AS loaded
              FROM fundamentals.universe u
              LEFT JOIN {OBSERVED} o USING (universe)
              LEFT JOIN ({MEMBERS}) m USING (universe, last_seen)
             GROUP BY u.universe ORDER BY u.universe"""
    ).fetchall()


def spellings(symbol: str) -> list[str]:
    """How a symbol as given may be stored, likeliest first: as it is, in capitals, and with the
    `-` or `.` others write for `/` (`brk-b` and `BRK.B` for `BRK/B`)."""
    return list(dict.fromkeys([symbol, symbol.upper(), re.sub("[-.]", "/", symbol.upper())]))


def _literal(text: str) -> str:
    """`text` for a LIKE pattern, matching only itself."""
    return re.sub(r"([\\%_])", r"\\\1", text)


def companies(
    cur: psycopg.Cursor,
    universe: str | None,
    q: str,
    sector: str | None,
    kind: str | None,
    state: str | None,
    limit: int,
    offset: int,
) -> dict:
    """The members of the latest observation that match every filter given, by symbol."""
    p = {"universe": universe, "sector": sector, "kind": kind, "state": state}
    where = [f"m.{column} = %({column})s" for column, value in p.items() if value is not None]
    if q:
        where.append("(m.symbol ILIKE ANY(%(symbols)s) OR m.name ILIKE %(name)s)")
        p |= {"symbols": [f"{_literal(s)}%" for s in spellings(q)], "name": f"%{_literal(q)}%"}
    found = f"""FROM ({MEMBERS}) m JOIN {OBSERVED} o USING (universe, last_seen)
                WHERE {" AND ".join(where) or "true"}"""
    total = cur.execute(f"SELECT count(*) AS n {found}", p).fetchone()["n"]
    items = cur.execute(
        f"""SELECT universe, symbol, name, kind, sector, industry, country, company_id, state {found}
             ORDER BY symbol, universe LIMIT %(limit)s OFFSET %(offset)s""",
        p | {"limit": limit, "offset": offset},
    ).fetchall()
    return {"total": total, "items": items}


def member(cur: psycopg.Cursor, symbol: str, universe: str | None) -> dict:
    """The row of MEMBERS a symbol means (see `spellings`), where it was last seen: a symbol can
    pass to another company, and one that has left its universe is still known."""
    rows = []
    if symbol.isascii() and symbol.isprintable():  # as every symbol is
        rows = cur.execute(
            f"""{MEMBERS}
             WHERE m.universe = ANY(ARRAY(SELECT universe FROM fundamentals.universe
                                           WHERE universe = coalesce(%(universe)s, universe)))
               AND m.symbol = ANY(%(symbols)s)
             ORDER BY array_position(%(symbols)s, m.symbol), m.last_seen DESC, m.universe""",
            {"universe": universe, "symbols": spellings(symbol)},
        ).fetchall()
    if not rows:
        raise UnknownSymbol(f"no symbol {symbol}" + (f" in universe {universe}" if universe else ""))
    newest: dict[str, dict] = {}
    for r in rows:
        if r["symbol"] == rows[0]["symbol"]:
            newest.setdefault(r["universe"], r)
    if len({r["company_id"] for r in newest.values()}) > 1:
        raise AmbiguousSymbol(
            f"{rows[0]['symbol']} is another company in each of the universes {', '.join(sorted(newest))}:"
            " say which with universe="
        )
    return rows[0]


def _head(m: dict) -> dict:
    """What every answer about one company starts with."""
    return {k: m[k] for k in ("universe", "symbol", "company_id", "state")}


def company(cur: psycopg.Cursor, m: dict) -> dict:
    p = {"company": m["company_id"]}
    names = cur.execute(
        """SELECT legal_name, lower(valid) AS start, upper(valid) - 1 AS end FROM ref.entity_detail
            WHERE entity_id = %(company)s AND upper_inf(known)
            ORDER BY valid @> current_date DESC, lower(valid) DESC NULLS LAST""",
        p,
    ).fetchall()
    identifiers = cur.execute(
        """SELECT scheme, value FROM ref.identifier
            WHERE entity_id = %(company)s AND upper_inf(known) AND valid @> current_date
            ORDER BY scheme, scope, value""",
        p,
    ).fetchall()
    symbols = cur.execute(
        f"""SELECT DISTINCT ON (m.universe, m.symbol) m.universe, m.symbol, m.name, m.kind,
                   m.last_seen = o.last_seen AS current
              FROM ref.instrument_party i
              JOIN ref.listing l USING (instrument_id)
              JOIN fundamentals.universe_member m USING (listing_id)
              JOIN {OBSERVED} o USING (universe)
             WHERE i.entity_id = %(company)s AND i.role = 'issuer'
               AND upper_inf(i.known) AND i.valid @> m.last_seen
             ORDER BY m.universe, m.symbol, m.last_seen DESC""",
        p,
    ).fetchall()
    filings = cur.execute(
        "SELECT count(*) AS n FROM fundamentals.filing WHERE entity_id = %(company)s", p
    ).fetchone()["n"]
    return _head(m) | {
        "name": m["name"],
        "legal_name": names[0]["legal_name"] if names else None,
        "names": names,
        "identifiers": identifiers,
        "kind": m["kind"],
        "sector": m["sector"],
        "industry": m["industry"],
        "country": m["country"],
        "fiscal_year_end": m["fiscal_year_end"],
        "reporting_currency": m["reporting_currency"],
        "loaded_at": m["loaded_at"],
        "symbols": symbols,
        "first_period": _outermost(cur, m, ""),
        "last_period": _outermost(cur, m, "DESC"),
        "filings": filings,
    }


def _outermost(cur: psycopg.Cursor, m: dict, direction: str) -> dict | None:
    """The first or (DESC) last fiscal period held. Of a year and the quarter that ends it, the
    year, so a company that reports once a year is not shown with a fourth quarter."""
    return cur.execute(
        f"""SELECT fiscal_year, fiscal_quarter, period_end AS end FROM fundamentals.period_value
             WHERE entity_id = %s AND basis = 'latest'
             ORDER BY fiscal_year {direction}, period_end {direction}, fiscal_quarter LIMIT 1""",
        [m["company_id"]],
    ).fetchone()


def statements(
    cur: psycopg.Cursor,
    m: dict,
    annual: bool,
    basis: str,
    from_year: int | None,
    to_year: int | None,
    as_of: datetime | None,
) -> dict:
    """Every fiscal period held in the years asked for, oldest first. The year before the first is
    read too: growth and the trailing quarters of the first year rest on it."""
    metrics = {
        r["metric"]: r["statement"]
        for r in cur.execute("SELECT metric, statement FROM fundamentals.metric ORDER BY ordinal")
    }
    # Balances are kept at quarters only, so a year's are those of its fourth.
    which = (
        "(v.fiscal_quarter = 0 OR v.fiscal_quarter = 4 AND d.period = 'instant')"
        if annual
        else "v.fiscal_quarter > 0"
    )
    rows = cur.execute(
        f"""SELECT v.fiscal_year, v.fiscal_quarter, v.metric, v.period_start, v.period_end, v.value, v.derivation,
                   v.known_at, v.share_factor, u.unit, f.source_key, f.form, f.document_url
              FROM fundamentals.period_value v
              JOIN fundamentals.metric d USING (metric)
              JOIN fundamentals.unit u USING (unit_id)
              JOIN fundamentals.filing f USING (filing_id)
             WHERE v.entity_id = %(company)s AND v.basis = %(basis)s
               AND v.fiscal_year >= %(from)s AND v.fiscal_year <= %(to)s
               AND {which} AND v.known_at <= coalesce(%(as_of)s, 'infinity'::timestamptz)
             ORDER BY v.fiscal_year, v.fiscal_quarter, d.ordinal""",
        {
            "company": m["company_id"],
            "basis": basis,
            "from": 0 if from_year is None else from_year - 1,
            "to": 9999 if to_year is None else to_year,
            "as_of": as_of,
        },
    )
    held = periods(rows, metrics, annual)
    return _head(m) | {
        "period": "annual" if annual else "quarter",
        "basis": basis,
        "as_of": as_of,
        "periods": [p for p in held if from_year is None or p["fiscal_year"] >= from_year],
    }


# How a figure was had that no report states for its period, as a period's entry lists them.
DERIVED = ("subtracted", "released", "estimated")


def periods(rows: Iterable[dict], metrics: dict[str, str], annual: bool) -> list[dict]:
    """One company's figures, in order of time, as one entry per fiscal period; `metrics` names
    the statement each metric is in. `known_at` and `filing` are those of the last filing any of
    the period's figures rests on."""
    on_shares = [metric for metric, statement in metrics.items() if statement in ("per_share", "shares")]
    out = []
    for (year, quarter), group in groupby(
        rows, key=lambda r: (r["fiscal_year"], 0 if annual else r["fiscal_quarter"])
    ):
        figures = list(group)
        last = max(figures, key=lambda r: r["known_at"])
        currencies = {r["unit"] for r in figures if CURRENCY.fullmatch(r["unit"])}
        out.append(
            {
                "fiscal_year": year,
                "fiscal_quarter": quarter,
                "start": min((r["period_start"] for r in figures if r["period_start"]), default=None),
                "end": max(r["period_end"] for r in figures),
                "currency": currencies.pop() if len(currencies) == 1 else None,
                "metrics": dict.fromkeys(metrics) | {r["metric"]: r["value"] for r in figures},
                "split_adjusted": dict.fromkeys(on_shares)
                | {r["metric"]: _split_adjusted(r) for r in figures if r["metric"] in on_shares},
                **{how: [r["metric"] for r in figures if r["derivation"] == how] for how in DERIVED},
                "known_at": last["known_at"],
                "filing": {"key": last["source_key"], "form": last["form"], "url": last["document_url"]},
            }
        )
    by_period = {(p["fiscal_year"], p["fiscal_quarter"]): p for p in out}
    for p in out:
        p["computed"] = _computed(p, by_period)
    return out


def _split_adjusted(r: dict) -> Decimal | None:
    """A share count or a per-share figure on the share basis of the company's newest filing. One
    that no split has touched is as filed; another is rounded, to whole shares or four decimals."""
    value, factor = r["value"], r["share_factor"]
    if factor is None or factor == 1:
        return None if factor is None else value
    return round(value * factor) if r["unit"] == "shares" else round(value / factor, 4)


def _computed(p: dict, by_period: dict[tuple[int, int], dict]) -> dict:
    """What follows from a period's figures and earlier ones; None where an input is missing or
    would be divided by zero. Ratios are floats, amounts exact."""
    revenue, net_income = p["metrics"].get("revenue"), p["metrics"].get("net_income")
    operating, capex = p["metrics"].get("operating_cash_flow"), p["metrics"].get("capex")
    earlier = by_period.get((p["fiscal_year"] - 1, p["fiscal_quarter"]))
    base = None
    if earlier and earlier["currency"] == p["currency"] and _a_year(earlier["end"], p["end"]):
        base = earlier["metrics"].get("revenue")
    year = _four_quarters(p, by_period)
    return {
        "gross_margin": _ratio(p["metrics"].get("gross_profit"), revenue),
        "operating_margin": _ratio(p["metrics"].get("operating_income"), revenue),
        "net_margin": _ratio(net_income, revenue),
        "free_cash_flow": None if operating is None or capex is None else operating - capex,
        "revenue_growth": None if revenue is None or not base else float((revenue - base) / abs(base)),
        "trailing_revenue": _total(year, "revenue"),
        "trailing_net_income": _total(year, "net_income"),
    }


def _ratio(part: Decimal | None, whole: Decimal | None) -> float | None:
    return None if part is None or not whole else float(part / whole)


def _total(of: list[dict], metric: str) -> Decimal | None:
    values = [p["metrics"].get(metric) for p in of]
    return None if not values or None in values else sum(values)


def _a_year(start: date, end: date) -> bool:
    """Whether the dates are a year apart, of 52 or 53 weeks or by the calendar."""
    return 350 <= (end - start).days <= 380


def _four_quarters(p: dict, by_period: dict[tuple[int, int], dict]) -> list[dict]:
    """The four quarters a period ends, itself the last: none unless all are held, in one currency
    and over one year. A whole fiscal year is its own four."""
    if p["fiscal_quarter"] == 0:
        return [p]
    n = 4 * p["fiscal_year"] + p["fiscal_quarter"] - 1
    four = [by_period.get((i // 4, i % 4 + 1)) for i in range(n - 3, n + 1)]
    if None in four or len({q["currency"] for q in four}) > 1:
        return []
    start = four[0]["start"]
    return four if start is not None and _a_year(start, p["end"]) else []


class FactKey(NamedTuple):
    """A fact's place among its company's, in the order of the table's unique index."""

    concept_id: int
    unit_id: int
    period_end: date
    period_start: date | None
    filing_id: int
    value: Decimal


class FilingKey(NamedTuple):
    """A filing's place among its company's, newest first."""

    filed_on: date
    accepted_at: AwareDatetime | None
    filing_id: int


def cursor_token(key: FactKey | FilingKey) -> str:
    """Where the next page starts, just after `key`, as the API hands it out: opaque, URL-safe."""
    return urlsafe_b64encode(TypeAdapter(type(key)).dump_json(key)).rstrip(b"=").decode()


def parse_cursor[K: (FactKey, FilingKey)](kind: type[K], token: str) -> K:
    """A token from cursor_token. Raises ValueError for anything else: it is read from a URL."""
    try:
        return TypeAdapter(kind).validate_json(urlsafe_b64decode(token + "=" * (-len(token) % 4)))
    except ValueError:
        raise ValueError("not a cursor of this list") from None


def facts(
    cur: psycopg.Cursor, m: dict, taxonomy: str | None, tag: str | None, limit: int, after: FactKey | None
) -> dict:
    """One page of a company's facts as filed, by tag, unit and period."""
    p = {"company": m["company_id"], "taxonomy": taxonomy, "tag": tag, "limit": limit + 1}
    where = ["f.entity_id = %(company)s"]
    if taxonomy is not None:
        where.append("c.taxonomy = %(taxonomy)s")
    if tag is not None:
        where.append("c.tag = %(tag)s")
    if after is not None:
        # The first comparison is the one the index can start from; a balance, without a first
        # day, sorts after the periods that end on its date.
        at = "(f.concept_id, f.unit_id, f.period_end) {} (%(concept_id)s, %(unit_id)s, %(period_end)s)"
        where.append(at.format(">="))
        where.append(
            f"""({at.format(">")} OR (coalesce(f.period_start, 'infinity'), f.filing_id, f.value)
                 > (coalesce(%(period_start)s::date, 'infinity'), %(filing_id)s, %(value)s))"""
        )
        p |= after._asdict()
    rows = cur.execute(
        f"""SELECT f.concept_id, f.unit_id, f.period_end, f.period_start, f.filing_id, f.value,
                   c.taxonomy, c.tag, c.label, u.unit, g.source_key, g.form, g.filed_on, g.document_url
              FROM fundamentals.fact f
              JOIN fundamentals.concept c USING (concept_id)
              JOIN fundamentals.unit u USING (unit_id)
              JOIN fundamentals.filing g USING (filing_id)
             WHERE {" AND ".join(where)}
             ORDER BY f.concept_id, f.unit_id, f.period_end, f.period_start, f.filing_id, f.value
             LIMIT %(limit)s""",
        p,
    ).fetchall()
    items = [
        {
            "taxonomy": r["taxonomy"],
            "tag": r["tag"],
            "label": r["label"],
            "unit": r["unit"],
            "start": r["period_start"],
            "end": r["period_end"],
            "value": r["value"],
            "filing": {
                "key": r["source_key"],
                "form": r["form"],
                "filed_on": r["filed_on"],
                "url": r["document_url"],
            },
        }
        for r in rows[:limit]
    ]
    return _head(m) | {"items": items, "next": _next(FactKey, rows, limit)}


def filings(cur: psycopg.Cursor, m: dict, form: str | None, limit: int, after: FilingKey | None) -> dict:
    """One page of a company's filings, newest first; of one day, the last accepted first."""
    p = {"company": m["company_id"], "form": form, "limit": limit + 1}
    where = ["entity_id = %(company)s"]
    if form is not None:
        where.append("form = %(form)s")
    if after is not None:
        where.append(
            """(filed_on, coalesce(accepted_at, '-infinity'), filing_id)
               < (%(filed_on)s, coalesce(%(accepted_at)s::timestamptz, '-infinity'), %(filing_id)s)"""
        )
        p |= after._asdict()
    rows = cur.execute(
        f"""SELECT filing_id, source, source_key AS key, form, report_date, filed_on, accepted_at, items,
                   document_url AS url
              FROM fundamentals.filing WHERE {" AND ".join(where)}
             ORDER BY filed_on DESC, coalesce(accepted_at, '-infinity') DESC, filing_id DESC
             LIMIT %(limit)s""",
        p,
    ).fetchall()
    items = [{k: v for k, v in r.items() if k != "filing_id"} for r in rows[:limit]]
    return _head(m) | {"items": items, "next": _next(FilingKey, rows, limit)}


def _next(kind: type[FactKey] | type[FilingKey], rows: list[dict], limit: int) -> str | None:
    """The token of the page after the first `limit` of `rows`, when there are more."""
    if len(rows) <= limit:
        return None
    last = rows[limit - 1]
    return cursor_token(kind(**{k: last[k] for k in kind._fields}))


def metrics(cur: psycopg.Cursor) -> list[dict]:
    """The figures served, in order, each with the reported tags that state it, in the order they
    are preferred (`tier`: a later one is used only for a period no earlier one states)."""
    return cur.execute(
        """SELECT m.metric, m.statement, m.period, m.additive, m.description,
                  coalesce(json_agg(json_build_object('taxonomy', t.taxonomy, 'tag', t.tag, 'tier', t.tier)
                                    ORDER BY t.tier, t.priority) FILTER (WHERE t.tag IS NOT NULL), '[]') AS tags
             FROM fundamentals.metric m LEFT JOIN fundamentals.metric_tag t USING (metric)
            GROUP BY m.metric ORDER BY m.ordinal"""
    ).fetchall()
