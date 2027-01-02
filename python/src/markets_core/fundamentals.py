"""Company fundamentals under /api/fundamentals: who is in a universe of listed companies, what
each filed, and its quarterly and annual figures. Read-only, from the schema that
market-fundamentals fills (markets_core.fundamentals_queries says how it is read).

Numbers are written exactly as stored: an amount is never rounded to a binary float on the way
out. Times are in UTC.
"""

import json
from collections.abc import Callable
from datetime import UTC, date, datetime
from decimal import Decimal
from typing import Annotated, Any, Literal

import psycopg
from fastapi import APIRouter, HTTPException, Query
from fastapi.responses import JSONResponse
from psycopg.rows import dict_row
from psycopg.types.numeric import NumericLoader

from markets_core import fundamentals_queries as queries

# PostgreSQL takes no NUL in text.
Text = Annotated[str | None, Query(max_length=200, pattern=r"^[^\x00]*$")]
Year = Annotated[int | None, Query(ge=1, le=9999)]
Limit = Annotated[int, Query(ge=1, le=1000)]
Cursor = Annotated[str | None, Query(max_length=1024)]
Kind = Literal["common", "depositary", "preferred", "warrant", "right", "unit", "note"]
State = Literal["pending", "loaded", "no_data", "failed"]


class ExactJSONResponse(JSONResponse):
    """JSON whose Decimals are written digit for digit. The standard encoder takes none, and
    FastAPI's would turn them into floats."""

    def render(self, content: Any) -> bytes:
        return _json(content).encode()


def _json(x: Any) -> str:
    match x:
        case dict():
            return "{" + ",".join(f"{json.dumps(k)}:{_json(v)}" for k, v in x.items()) + "}"
        case list():
            return "[" + ",".join(map(_json, x)) + "]"
        case Decimal():
            return format(x, "f")
        case datetime():
            return json.dumps(x.astimezone(UTC).isoformat())
        case date():
            return json.dumps(x.isoformat())
        case _:
            return json.dumps(x, ensure_ascii=False, allow_nan=False)


def router(pool: Any) -> APIRouter:
    """The endpoints, reading through `pool` (as markets_core.api.create_app has it)."""
    r = APIRouter(prefix="/api/fundamentals", default_response_class=ExactJSONResponse)

    def read(query: Callable[[psycopg.Cursor], Any]) -> ExactJSONResponse:
        try:
            with pool.connection() as conn, conn.cursor(row_factory=dict_row) as cur:
                # The explorer's views of the engine's store read numeric as floats, and say so on
                # the pooled connection (engine_queries.begin); this cursor reads it exactly.
                cur.adapters.register_loader("numeric", NumericLoader)
                return ExactJSONResponse(query(cur))
        except queries.UnknownSymbol as e:
            raise HTTPException(404, str(e)) from None
        except queries.AmbiguousSymbol as e:
            raise HTTPException(409, str(e)) from None
        except (psycopg.errors.UndefinedTable, psycopg.errors.UndefinedColumn):
            raise HTTPException(
                503,
                "no fundamentals here: this release's `markets-fundamentals migrate` has not run on this database",
            ) from None
        except psycopg.errors.InsufficientPrivilege:
            raise HTTPException(
                503, "the API's database login may not read the schemas fundamentals and ref"
            ) from None

    def key(kind, token: str | None):
        """Where a page starts, None for the first."""
        try:
            return None if token is None else queries.parse_cursor(kind, token)
        except ValueError as e:
            raise HTTPException(422, str(e)) from None

    @r.get("/universes")
    def universes():
        """Each universe: the day it was last observed, its members then, the companies they
        belong to and how many of those are loaded."""
        return read(queries.universes)

    @r.get("/companies")
    def companies(
        universe: Text = None,
        q: Text = None,
        sector: Text = None,
        kind: Kind | None = None,
        state: State | None = None,
        limit: Annotated[int, Query(ge=1, le=500)] = 100,
        offset: Annotated[int, Query(ge=0, le=1_000_000)] = 0,
    ):
        """The symbols in each universe's latest observation, by symbol, with their `total`. `q` is
        the start of a symbol or any part of a name. `company_id` is null while a symbol's issuer
        is not known, and symbols of one company share it."""
        return read(
            lambda cur: queries.companies(
                cur, universe, (q or "").strip(), sector, kind, state, limit, offset
            )
        )

    # A symbol can hold a slash (BRK/B), which arrives decoded however it was sent: `path` takes
    # it, and the longer paths come before the bare symbol's.

    @r.get("/companies/{symbol:path}/statements")
    def statements(
        symbol: str,
        universe: Text = None,
        period: Literal["quarter", "annual"] = "quarter",
        basis: Literal["latest", "first"] = "latest",
        from_year: Year = None,
        to_year: Year = None,
        as_of: datetime | None = None,
    ):
        """Every fiscal period held, oldest first, or those of fiscal years `from_year` to
        `to_year`. `fiscal_quarter` is 0 for a whole year, whose balances are those at its end.
        A company that reports once a year has only balances in its (fourth) quarters.

        Each period has every metric of /metrics, null when the company states none; `subtracted`
        names those had by subtracting year-to-date amounts, `released` the fourth quarters'
        earnings per share read from the earnings release, and `estimated` those worked out from
        the year and its other quarters, which nobody stated and which may be a few cents off.
        `known_at` and `filing` are of the last filing any of its figures rests on. `split_adjusted` has the share counts and the
        figures per share on the share basis of the company's newest filing, so that they compare
        over time: every split, reverse split and stock dividend since is applied, also with
        `as_of`. One since the newest filing is not in it yet. `computed` has the margins; `free_cash_flow`
        (operating cash flow less capex); `revenue_growth` on the same period a year earlier; and
        `trailing_revenue` and `trailing_net_income`, over the four quarters the period ends (of a
        year, its own), null unless all four are held and follow on. A missing input or a zero
        denominator gives null.

        `basis` is `latest`, each figure as last restated, or `first`, as first filed. `as_of` (an
        ISO timestamp, UTC unless it names an offset) leaves out every figure whose `known_at` is
        later. With `basis=latest` that hides a figure a later filing restated: it does not bring
        back the one it replaced. What was known at a moment is `basis=first` with `as_of`."""
        if as_of is not None and as_of.tzinfo is None:
            as_of = as_of.replace(tzinfo=UTC)
        return read(
            lambda cur: queries.statements(
                cur,
                queries.member(cur, symbol, universe),
                period == "annual",
                basis,
                from_year,
                to_year,
                as_of,
            )
        )

    @r.get("/companies/{symbol:path}/facts")
    def facts(
        symbol: str,
        universe: Text = None,
        taxonomy: Text = None,
        tag: Text = None,
        limit: Limit = 200,
        cursor: Cursor = None,
    ):
        """The facts as the company filed them, restatements included, by tag, unit and period.
        `next` is the `cursor` of the next page, null on the last."""
        after = key(queries.FactKey, cursor)
        return read(
            lambda cur: queries.facts(cur, queries.member(cur, symbol, universe), taxonomy, tag, limit, after)
        )

    @r.get("/companies/{symbol:path}/filings")
    def filings(
        symbol: str,
        universe: Text = None,
        form: Text = None,
        limit: Limit = 200,
        cursor: Cursor = None,
    ):
        """The company's filings, newest first, or those of one `form` (`10-K`, exactly). `next` is
        the `cursor` of the next page, null on the last."""
        after = key(queries.FilingKey, cursor)
        return read(
            lambda cur: queries.filings(cur, queries.member(cur, symbol, universe), form, limit, after)
        )

    @r.get("/companies/{symbol:path}")
    def company(symbol: str, universe: Text = None):
        """The company a symbol belongs to: its names and identifiers, how far its load has come,
        all its symbols, and the first and last fiscal period held. `BRK-B` and `BRK.B` find
        `BRK/B`, in any case. `universe` is needed only for a symbol that universes use for
        different companies. `fiscal_year_end` is a month and day, MMDD."""
        return read(lambda cur: queries.company(cur, queries.member(cur, symbol, universe)))

    @r.get("/metrics")
    def metrics():
        """The figures of /statements in order: what each is, and the reported tags that state it,
        the preferred first."""
        return read(queries.metrics)

    return r
