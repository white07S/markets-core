"""The fundamentals endpoints. The first part needs no database; the rest reads made-up companies
from the schemas `ref` and `fundamentals`, which these tests create and drop in the database
MARKETS_TEST_DATABASE_URL names (unset, they are skipped). The names, symbols, CIKs and figures
are invented."""

import json
import os
from contextlib import nullcontext
from datetime import UTC, date, datetime
from decimal import Decimal
from unittest.mock import MagicMock
from urllib.parse import quote

import psycopg
import pytest
from fastapi.testclient import TestClient
from psycopg.rows import dict_row
from psycopg.types.numeric import FloatLoader

from markets_core import fundamentals, fundamentals_queries, migrate
from markets_core.api import create_app
from markets_core.settings import ROOT, load

URL = os.environ.get("MARKETS_TEST_DATABASE_URL")
MIGRATIONS = sorted((ROOT / "rust/crates/market-fundamentals/migrations").glob("*.sql"))
BASE = load(ROOT / "examples" / "minimal.toml", {})
API = "/api/fundamentals"


class OnePool:
    """A pool of the one connection given."""

    def __init__(self, conn):
        self.conn = conn

    def connection(self):
        return nullcontext(self.conn)


def client(conn) -> TestClient:
    return TestClient(create_app(BASE, pool=OnePool(conn)))


def failing(error: Exception) -> MagicMock:
    """A connection whose every statement fails."""
    conn = MagicMock()
    conn.cursor.return_value.__enter__.return_value.execute.side_effect = error
    return conn


@pytest.mark.parametrize(
    "error, says",
    [
        (psycopg.errors.UndefinedTable, "migrate"),
        (psycopg.errors.UndefinedColumn, "migrate"),
        (psycopg.errors.InsufficientPrivilege, "login"),
    ],
)
def test_without_the_schema_or_the_right_to_read_it_only_these_endpoints_are_unavailable(error, says):
    c = client(failing(error()))
    for path in ("/universes", "/companies", "/metrics", "/companies/ABC", "/companies/ABC/statements"):
        answer = c.get(API + path)
        assert answer.status_code == 503 and says in answer.json()["detail"]
    assert c.get("/healthz").status_code == 200 and c.get("/api/glossary").status_code == 200


def test_numbers_are_written_as_stored():
    exact = {
        "integer": Decimal(123456789012345678901),
        "decimal": Decimal("0.1000000000000000055"),
        "small": Decimal("1E-9"),
        "ratio": 0.25,
        "at": [datetime(2026, 1, 5, 10, tzinfo=UTC), date(2026, 1, 5), None, 'a "name" é'],
    }
    body = fundamentals.ExactJSONResponse(exact).body.decode()
    assert body == (
        '{"integer":123456789012345678901,"decimal":0.1000000000000000055,"small":0.000000001,"ratio":0.25,'
        '"at":["2026-01-05T10:00:00+00:00","2026-01-05",null,"a \\"name\\" é"]}'
    )
    assert json.loads(body)["integer"] == 123456789012345678901


@pytest.mark.parametrize(
    "path",
    [
        "/companies?kind=bond",
        "/companies?state=done",
        "/companies?limit=501",
        "/companies?q=%00",
        "/companies/ABC/statements?period=month",
        "/companies/ABC/statements?basis=original",
        "/companies/ABC/statements?as_of=yesterday",
        "/companies/ABC/statements?from_year=0",
        "/companies/ABC/facts?limit=0",
        "/companies/ABC/facts?cursor=3",
        "/companies/ABC/filings?cursor=%E2%82%AC",
    ],
)
def test_a_parameter_that_means_nothing_is_refused(path):
    assert client(MagicMock()).get(API + path).status_code == 422


def test_a_cursor_comes_back_as_it_was_given_out_and_only_for_its_own_list():
    fact = fundamentals_queries.FactKey(7, 1, date(2024, 3, 31), None, 12, Decimal("1.50"))
    filing = fundamentals_queries.FilingKey(date(2024, 5, 2), datetime(2024, 5, 2, 20, 1, tzinfo=UTC), 12)
    for key in (fact, filing):
        token = fundamentals_queries.cursor_token(key)
        assert fundamentals_queries.parse_cursor(type(key), token) == key
    with pytest.raises(ValueError):
        fundamentals_queries.parse_cursor(
            fundamentals_queries.FactKey, fundamentals_queries.cursor_token(filing)
        )


def figure(year: int, quarter: int, start: str, end: str, revenue: str | int, unit: str = "USD") -> dict:
    return {
        "fiscal_year": year,
        "fiscal_quarter": quarter,
        "metric": "revenue",
        "period_start": date.fromisoformat(start),
        "period_end": date.fromisoformat(end),
        "value": Decimal(revenue),
        "derivation": "reported",
        "known_at": datetime(2026, 1, 5, tzinfo=UTC),
        "share_factor": None,
        "unit": unit,
        "source_key": "F-1",
        "form": "10-Q",
        "document_url": None,
    }


QUARTERS = [
    figure(2023, 1, "2023-01-01", "2023-03-31", 100),
    figure(2023, 2, "2023-04-01", "2023-06-30", 110),
    figure(2023, 3, "2023-07-01", "2023-09-30", 120),
    figure(2023, 4, "2023-10-01", "2023-12-31", 130),
    figure(2024, 1, "2024-01-01", "2024-03-31", 150),
]


def computed(rows: list[dict]) -> dict:
    """What is computed for the last of the periods."""
    metrics = {"revenue": "income", "net_income": "income"}
    return fundamentals_queries.periods(rows, metrics, annual=False)[-1]["computed"]


def test_a_figure_no_report_states_says_how_it_was_had():
    rows = [
        figure(2024, 4, "2024-10-01", "2024-12-31", "1") | {"metric": metric, "derivation": how}
        for metric, how in [
            ("revenue", "subtracted"),
            ("eps_basic", "estimated"),
            ("eps_diluted", "released"),
        ]
    ]
    metrics = {"revenue": "income", "eps_basic": "per_share", "eps_diluted": "per_share"}
    (period,) = fundamentals_queries.periods(rows, metrics, annual=False)
    assert period["subtracted"] == ["revenue"]
    assert (period["released"], period["estimated"]) == (["eps_diluted"], ["eps_basic"])


@pytest.mark.parametrize(
    "metric, unit, value, factor, adjusted",
    [
        ("eps_diluted", "USD/shares", "39.75", "28", "1.4196"),
        ("eps_diluted", "USD/shares", "-0.31", "0.05", "-6.2000"),
        ("eps_diluted", "USD/shares", "2.980", "1", "2.980"),
        ("shares_diluted", "shares", "931662000", "28", "26086536000"),
        ("shares_diluted", "shares", "1000010", "0.3333333333", "333337"),
        ("shares_diluted", "shares", "1000010", None, None),
    ],
)
def test_figures_on_shares_are_put_on_the_newest_share_basis(metric, unit, value, factor, adjusted):
    row = figure(2024, 1, "2024-01-01", "2024-03-31", value, unit) | {
        "metric": metric,
        "share_factor": factor and Decimal(factor),
    }
    metrics = {"revenue": "income", "eps_diluted": "per_share", "shares_diluted": "shares"}
    (period,) = fundamentals_queries.periods([row], metrics, annual=False)
    other = "shares_diluted" if metric == "eps_diluted" else "eps_diluted"
    assert period["metrics"][metric] == Decimal(value)
    assert period["split_adjusted"] == {metric: adjusted and Decimal(adjusted), other: None}


def test_growth_and_trailing_quarters_need_periods_that_follow_on():
    assert computed(QUARTERS)["revenue_growth"] == 0.5 and computed(QUARTERS)["trailing_revenue"] == 510
    assert computed(QUARTERS)["trailing_net_income"] is None  # never stated
    without_third = QUARTERS[:2] + QUARTERS[3:]
    assert computed(without_third)["revenue_growth"] == 0.5
    assert computed(without_third)["trailing_revenue"] is None
    # A year end moved by six months: the quarters are numbered in a row, but do not follow on.
    moved = QUARTERS[:4] + [figure(2024, 1, "2024-07-01", "2024-09-30", 150)]
    assert computed(moved)["revenue_growth"] is None and computed(moved)["trailing_revenue"] is None


def test_amounts_in_different_currencies_are_never_put_together():
    changed = QUARTERS[:4] + [figure(2024, 1, "2024-01-01", "2024-03-31", 150, "EUR")]
    assert computed(changed)["revenue_growth"] is None and computed(changed)["trailing_revenue"] is None


def test_a_zero_denominator_gives_no_ratio():
    zero = [figure(2023, 1, "2023-01-01", "2023-03-31", 0), QUARTERS[4]]
    (first, last) = fundamentals_queries.periods(zero, {"revenue": "income"}, annual=False)
    assert last["computed"]["revenue_growth"] is None
    assert first["computed"]["net_margin"] is None and first["metrics"] == {"revenue": 0}


# The made-up companies. Tarnbrook reports quarterly, in USD, and has two symbols; its fourth
# quarter is subtracted, and its first quarter of 2024 is restated a year later. Vellmoor reports
# once a year, in EUR. Quillfen has filed nothing. ZYQX.U has no issuer yet, and OLDT has left.
REFERENCE = """
INSERT INTO ref.source (source, kind, name) VALUES ('example-registry', 'registry', 'An invented registry');
INSERT INTO ref.source_record (source_record_id, source, record_key, retrieved_at)
VALUES (1, 'example-registry', 'all', now());
INSERT INTO ref.resolution (resolution_id, subject_kind, subject, method, rule_name, rule_version, outcome)
VALUES (1, 'entity', '{}', 'rule', 'example', '1', 'linked');
INSERT INTO ref.resolution_evidence (resolution_id, source_record_id) VALUES (1, 1);
INSERT INTO ref.legal_entity (entity_id) VALUES (1), (2), (3), (4);
INSERT INTO ref.entity_detail (entity_id, legal_name, valid, resolution_id) VALUES
    (1, 'Tarnbrook Tools Inc.', '(,2020-07-01)', 1), (1, 'Tarnbrook Instruments Inc.', '[2020-07-01,)', 1),
    (2, 'Vellmoor Holdings plc', '(,)', 1), (3, 'Quillfen Labs Inc.', '(,)', 1), (4, 'Oldthorpe Corp.', '(,)', 1);
INSERT INTO ref.identifier (scheme, value, entity_id, resolution_id) VALUES
    ('cik', '0099990091', 1, 1), ('lei', 'ZZZZ00TARNBROOK00112', 1, 1), ('cik', '0099990092', 2, 1),
    ('cik', '0099990093', 3, 1), ('cik', '0099990094', 4, 1);
INSERT INTO ref.venue (venue_id, mic, mic_type) VALUES (1, 'ZXAA', 'OPRT');
INSERT INTO ref.instrument (instrument_id, class) SELECT n, 'share_class' FROM generate_series(1, 7) n;
INSERT INTO ref.listing (listing_id, instrument_id, venue_id, quote_currency, resolution_id)
SELECT n, n, 1, 'USD', 1 FROM generate_series(1, 7) n;
INSERT INTO ref.instrument_party (instrument_id, role, entity_id, valid, resolution_id) VALUES
    (1, 'issuer', 1, '(,)', 1), (2, 'issuer', 1, '(,)', 1), (3, 'issuer', 2, '(,)', 1), (4, 'issuer', 3, '(,)', 1),
    (6, 'issuer', 4, '(,)', 1);
"""
UNIVERSE = """
INSERT INTO fundamentals.universe (universe, country, source, description) VALUES
    ('example-a', 'US', 'example-registry', 'An invented list'),
    ('example-b', 'GB', 'example-registry', 'Another invented list');
INSERT INTO fundamentals.universe_member
    (universe, symbol, listing_id, name, kind, country_name, sector, industry, first_seen, last_seen) VALUES
    ('example-a', 'TRNB/A', 1, 'Tarnbrook Instruments Inc. Class A', 'common', 'United States', 'Industrials', 'Tools', '2026-01-02', '2026-01-05'),
    ('example-a', 'TRNB^C', 2, 'Tarnbrook Instruments Inc. 5% Preferred', 'preferred', 'United States', 'Industrials', 'Tools', '2026-01-02', '2026-01-05'),
    ('example-a', 'VLMR', 3, 'Vellmoor Holdings plc ADS', 'depositary', 'Ireland', 'Energy', NULL, '2026-01-02', '2026-01-05'),
    ('example-a', 'QLFN', 4, 'Quillfen Labs Inc. 100%_Pure', 'common', NULL, NULL, NULL, '2026-01-02', '2026-01-05'),
    ('example-a', 'ZYQX.U', 5, 'Zyqx Acquisition Unit', 'unit', NULL, NULL, NULL, '2026-01-02', '2026-01-05'),
    ('example-a', 'OLDT', 6, 'Oldthorpe Corp.', 'common', NULL, NULL, NULL, '2026-01-02', '2026-01-03'),
    ('example-b', 'QLFN', 7, 'Quillfenn Foods plc', 'common', NULL, NULL, NULL, '2026-01-04', '2026-01-04');
INSERT INTO fundamentals.reporter
    (source, source_key, entity_id, fiscal_year_end, reporting_currency, state, loaded_at) VALUES
    ('example-registry', '0099990091', 1, '1231', 'USD', 'loaded', '2026-01-05 12:00Z'),
    ('example-registry', '0099990092', 2, '0630', 'EUR', 'loaded', '2026-01-05 12:01Z'),
    ('example-registry', '0099990093', 3, NULL, NULL, 'no_data', NULL),
    ('example-registry', '0099990094', 4, NULL, NULL, 'pending', NULL);
INSERT INTO fundamentals.concept (taxonomy, tag, label) VALUES
    ('us-gaap', 'Revenues', 'Revenues'), ('us-gaap', 'Assets', NULL), ('ifrs-full', 'Revenue', 'Revenue');
INSERT INTO fundamentals.unit (unit) VALUES ('USD'), ('EUR'), ('USD/shares');
INSERT INTO fundamentals.metric (metric, statement, period, additive, ordinal, description) VALUES
    ('revenue', 'income', 'duration', true, 1, 'Total revenue.'),
    ('gross_profit', 'income', 'duration', true, 2, 'Revenue less its cost.'),
    ('operating_income', 'income', 'duration', true, 3, 'Profit from operations.'),
    ('net_income', 'income', 'duration', true, 4, 'Profit of the owners.'),
    ('eps_diluted', 'per_share', 'duration', false, 5, 'Diluted earnings per share.'),
    ('operating_cash_flow', 'cash_flow', 'duration', true, 6, 'Cash from operations.'),
    ('capex', 'cash_flow', 'duration', true, 7, 'Cash paid for equipment.'),
    ('assets', 'balance', 'instant', false, 8, 'Total assets.');
INSERT INTO fundamentals.metric_tag (metric, taxonomy, tag, tier, priority) VALUES
    ('revenue', 'ifrs-full', 'Revenue', 1, 2), ('revenue', 'us-gaap', 'SalesRevenueNet', 2, 1),
    ('revenue', 'us-gaap', 'Revenues', 1, 1), ('assets', 'us-gaap', 'Assets', 1, 1);
"""

# key: company, form, report date, filed on, accepted at
FILINGS = {
    "T-23Q1": (1, "10-Q", "2023-03-31", "2023-05-02", "2023-05-02 20:00Z"),
    "T-23Q2": (1, "10-Q", "2023-06-30", "2023-08-02", "2023-08-02 20:00Z"),
    "T-23Q3": (1, "10-Q", "2023-09-30", "2023-11-02", "2023-11-02 20:00Z"),
    "T-23FY": (1, "10-K", "2023-12-31", "2024-02-20", "2024-02-20 21:00Z"),
    "T-24Q1": (1, "10-Q", "2024-03-31", "2024-05-02", "2024-05-02 20:00Z"),
    "T-24Q1-8K": (1, "8-K", None, "2024-05-02", "2024-05-02 11:00Z"),
    "T-24Q1-OLD": (1, "8-K", None, "2024-05-02", None),
    "T-25Q1": (1, "10-Q", "2025-03-31", "2025-05-02", "2025-05-02 20:00Z"),
    "V-23": (2, "20-F", "2023-06-30", "2023-10-02", "2023-10-02 10:00Z"),
    "V-24": (2, "20-F", "2024-06-30", "2024-10-02", "2024-10-02 10:00Z"),
}
Q = {
    1: ("01-01", "03-31"),
    2: ("04-01", "06-30"),
    3: ("07-01", "09-30"),
    4: ("10-01", "12-31"),
    0: ("01-01", "12-31"),
}


def insert_figures(conn) -> None:
    """Filings, the figures of both bases, and the revenue and assets facts behind them."""
    ids = {}
    for key, (company, form, report, filed, accepted) in FILINGS.items():
        ids[key] = conn.execute(
            """INSERT INTO fundamentals.filing
                   (source, source_key, entity_id, form, report_date, filed_on, accepted_at, document_url)
               VALUES ('example-registry', %s, %s, %s, %s, %s, %s, %s) RETURNING filing_id""",
            [key, company, form, report, filed, accepted, f"https://filings.example.com/{key}"],
        ).fetchone()["filing_id"]

    def put(company, bases, year, quarter, start, end, filing, unit, prior=None, **values):
        for metric, value in values.items():
            for basis in bases:
                conn.execute(
                    """INSERT INTO fundamentals.period_value
                       SELECT %(company)s, %(basis)s, %(year)s, %(quarter)s, %(metric)s,
                              CASE WHEN %(metric)s <> 'assets' THEN %(start)s::date END, %(end)s, unit_id, %(value)s,
                              CASE WHEN %(prior)s::bigint IS NULL THEN 'reported' ELSE 'subtracted' END, 1,
                              %(filing)s, %(prior)s,
                              (SELECT accepted_at FROM fundamentals.filing WHERE filing_id = %(filing)s),
                              CASE WHEN %(metric)s = 'eps_diluted' THEN 4 END
                         FROM fundamentals.unit WHERE unit = %(unit)s""",
                    {
                        "company": company,
                        "basis": basis,
                        "year": year,
                        "quarter": quarter,
                        "metric": metric,
                        "start": start,
                        "end": end,
                        "unit": "USD/shares" if metric == "eps_diluted" else unit,
                        "value": Decimal(str(value)),
                        "filing": ids[filing],
                        "prior": ids[prior] if prior else None,
                    },
                )

    both = ("first", "latest")

    def quarter(bases, year, n, filing, prior=None, **values):
        put(1, bases, year, n, *(f"{year}-{day}" for day in Q[n]), filing, "USD", prior, **values)

    quarter(both, 2023, 1, "T-23Q1", revenue=100, gross_profit=40, operating_income=20, net_income=10)
    quarter(both, 2023, 1, "T-23Q1", eps_diluted="0.10", operating_cash_flow=30, capex=5, assets=1000)
    quarter(both, 2023, 2, "T-23Q2", revenue=110, net_income=11)
    quarter(both, 2023, 3, "T-23Q3", revenue=120, net_income=12)
    quarter(both, 2023, 4, "T-23FY", "T-23Q3", revenue="130.25", net_income=13)
    quarter(both, 2023, 4, "T-23FY", assets=1300)
    quarter(both, 2023, 0, "T-23FY", revenue="460.25", net_income=46, eps_diluted="0.46")
    quarter(("first",), 2024, 1, "T-24Q1", revenue=150, net_income=15)
    quarter(("latest",), 2024, 1, "T-24Q1", net_income=15)
    quarter(("latest",), 2024, 1, "T-25Q1", revenue=145)
    for year, filing, revenue in ((2023, "V-23", 800), (2024, "V-24", 1000)):
        dates = (f"{year - 1}-07-01", f"{year}-06-30", filing, "EUR")
        put(2, both, year, 0, *dates, revenue=revenue, operating_cash_flow=90, capex=100)
        put(2, both, year, 4, *dates, assets=5000 + year)

    facts = [
        (1, 1, 1, "2023-01-01", "2023-03-31", "T-23Q1", "100"),
        (1, 1, 1, "2024-01-01", "2024-03-31", "T-24Q1", "150"),
        (1, 1, 1, "2024-01-01", "2024-03-31", "T-25Q1", "145"),
        (1, 1, 1, "2023-01-01", "2023-12-31", "T-23FY", "460.25"),
        (1, 1, 1, "2023-10-01", "2023-12-31", "T-23FY", "12345678901234567890.123456789"),
        (1, 1, 1, None, "2023-12-31", "T-23FY", "1"),
        (1, 2, 1, None, "2023-12-31", "T-23FY", "1300"),
        (2, 3, 2, "2022-07-01", "2023-06-30", "V-23", "800"),
    ]
    for company, concept, unit, start, end, filing, value in facts:
        conn.execute(
            "INSERT INTO fundamentals.fact VALUES (%s, %s, %s, %s, %s, %s, %s)",
            [company, concept, unit, start, end, ids[filing], Decimal(value)],
        )


@pytest.fixture(scope="module")
def conn():
    if URL is None:
        pytest.skip("MARKETS_TEST_DATABASE_URL is not set")
    if not URL:
        pytest.fail("MARKETS_TEST_DATABASE_URL is empty")
    with psycopg.connect(URL, autocommit=True, row_factory=dict_row, connect_timeout=10) as c:
        c.execute("SET client_min_messages = warning")
        drop = "DROP SCHEMA IF EXISTS fundamentals, ref CASCADE"
        c.execute(drop)
        c.execute((migrate.SQL / "reference_data.sql").read_text(encoding="utf-8"))
        for migration in MIGRATIONS:
            c.execute(migration.read_text(encoding="utf-8"))
        with c.transaction():
            c.execute(REFERENCE)
            c.execute(UNIVERSE)
            insert_figures(c)
        # What a view of the engine's store leaves on a pooled connection.
        c.adapters.register_loader("numeric", FloatLoader)
        yield c
        c.execute(drop)


@pytest.fixture
def get(conn):
    c = client(conn)

    def ask(path: str, **params):
        answer = c.get(API + path, params=params)
        assert answer.status_code == 200, answer.text
        return json.loads(answer.text, parse_float=Decimal)

    return ask


def test_universes_count_their_current_members_and_companies(get):
    a, b = get("/universes")
    assert a == {
        "universe": "example-a",
        "country": "US",
        "source": "example-registry",
        "description": "An invented list",
        "observed_on": "2026-01-05",
        "members": 5,
        "companies": 3,
        "loaded": 2,
    }
    assert (b["universe"], b["members"], b["companies"], b["loaded"]) == ("example-b", 1, 0, 0)


def test_companies_are_those_of_the_latest_observation(get):
    answer = get("/companies", universe="example-a")
    assert answer["total"] == 5
    assert [i["symbol"] for i in answer["items"]] == ["QLFN", "TRNB/A", "TRNB^C", "VLMR", "ZYQX.U"]
    assert answer["items"][1] == {
        "universe": "example-a",
        "symbol": "TRNB/A",
        "name": "Tarnbrook Instruments Inc. Class A",
        "kind": "common",
        "sector": "Industrials",
        "industry": "Tools",
        "country": "United States",
        "company_id": 1,
        "state": "loaded",
    }
    assert answer["items"][4]["company_id"] is None and answer["items"][4]["state"] is None


@pytest.mark.parametrize(
    "params, symbols",
    [
        ({"q": "trnb"}, ["TRNB/A", "TRNB^C"]),
        ({"q": "TRNB.A"}, ["TRNB/A"]),
        ({"q": "LFN"}, []),
        ({"q": "holdings"}, ["VLMR"]),
        ({"q": "100%_p"}, ["QLFN"]),
        ({"q": "%"}, ["QLFN", "TRNB^C"]),
        ({"q": "_"}, ["QLFN"]),
        ({"sector": "Industrials", "kind": "preferred"}, ["TRNB^C"]),
        ({"state": "no_data"}, ["QLFN"]),
        ({"state": "pending"}, []),
        ({"universe": "example-b"}, ["QLFN"]),
        ({"universe": "no-such"}, []),
    ],
)
def test_companies_are_filtered(get, params, symbols):
    answer = get("/companies", **({"universe": "example-a"} | params))
    assert [i["symbol"] for i in answer["items"]] == symbols and answer["total"] == len(symbols)


def test_companies_are_paged_with_their_total(get):
    page = get("/companies", limit=2, offset=5)
    assert page["total"] == 6 and [i["symbol"] for i in page["items"]] == ["ZYQX.U"]


def test_a_company_has_its_names_identifiers_symbols_and_what_is_held(get):
    assert get("/companies/" + quote("TRNB^C", safe="")) == {
        "universe": "example-a",
        "symbol": "TRNB^C",
        "company_id": 1,
        "state": "loaded",
        "name": "Tarnbrook Instruments Inc. 5% Preferred",
        "legal_name": "Tarnbrook Instruments Inc.",
        "names": [
            {"legal_name": "Tarnbrook Instruments Inc.", "start": "2020-07-01", "end": None},
            {"legal_name": "Tarnbrook Tools Inc.", "start": None, "end": "2020-06-30"},
        ],
        "identifiers": [
            {"scheme": "cik", "value": "0099990091"},
            {"scheme": "lei", "value": "ZZZZ00TARNBROOK00112"},
        ],
        "kind": "preferred",
        "sector": "Industrials",
        "industry": "Tools",
        "country": "United States",
        "fiscal_year_end": "1231",
        "reporting_currency": "USD",
        "loaded_at": "2026-01-05T12:00:00+00:00",
        "symbols": [
            {
                "universe": "example-a",
                "symbol": "TRNB/A",
                "name": "Tarnbrook Instruments Inc. Class A",
                "kind": "common",
                "current": True,
            },
            {
                "universe": "example-a",
                "symbol": "TRNB^C",
                "name": "Tarnbrook Instruments Inc. 5% Preferred",
                "kind": "preferred",
                "current": True,
            },
        ],
        "first_period": {"fiscal_year": 2023, "fiscal_quarter": 1, "end": "2023-03-31"},
        "last_period": {"fiscal_year": 2024, "fiscal_quarter": 1, "end": "2024-03-31"},
        "filings": 8,
    }


def test_a_company_that_reports_once_a_year_is_held_by_years(get):
    vellmoor = get("/companies/VLMR")
    assert vellmoor["first_period"] == {"fiscal_year": 2023, "fiscal_quarter": 0, "end": "2023-06-30"}
    assert vellmoor["last_period"] == {"fiscal_year": 2024, "fiscal_quarter": 0, "end": "2024-06-30"}


@pytest.mark.parametrize("spelling", ["TRNB%2FA", "TRNB/A", "trnb%2fa", "TRNB-A", "TRNB.A", "trnb.a"])
def test_a_symbol_is_found_however_it_is_spelled(get, spelling):
    assert get(f"/companies/{spelling}")["symbol"] == "TRNB/A"
    for list_ in ("statements", "facts", "filings"):
        assert get(f"/companies/{spelling}/{list_}")["symbol"] == "TRNB/A"


def test_a_symbol_with_a_dot_of_its_own_is_found(get):
    assert get("/companies/zyqx.u")["symbol"] == "ZYQX.U"


def test_an_unknown_symbol_is_not_found(conn):
    c = client(conn)
    for path in ("/companies/NOSUCH", "/companies/NOSUCH/statements", "/companies/%00", "/companies/"):
        answer = c.get(API + path)
        assert answer.status_code == 404 and answer.json()["detail"].startswith("no symbol")
    assert c.get(f"{API}/companies/VLMR?universe=example-b").status_code == 404


def test_a_symbol_of_two_companies_needs_its_universe(conn, get):
    answer = client(conn).get(API + "/companies/QLFN")
    assert answer.status_code == 409 and "example-a, example-b" in answer.json()["detail"]
    assert get("/companies/QLFN", universe="example-a")["company_id"] == 3
    assert get("/companies/QLFN", universe="example-b")["company_id"] is None


@pytest.mark.parametrize(
    "symbol, state",
    [("QLFN", "no_data"), ("ZYQX.U", None), ("OLDT", "pending")],
    ids=["filed nothing", "no issuer", "left"],
)
def test_a_known_symbol_without_data_answers_with_its_state(get, symbol, state):
    at = {"universe": "example-a"}
    company = get(f"/companies/{symbol}", **at)
    assert company["state"] == state and company["first_period"] is None and company["filings"] == 0
    assert get(f"/companies/{symbol}/statements", **at)["periods"] == []
    for list_ in ("facts", "filings"):
        answer = get(f"/companies/{symbol}/{list_}", **at)
        assert (answer["state"], answer["items"], answer["next"]) == (state, [], None)


def by_period(answer: dict) -> dict:
    return {(p["fiscal_year"], p["fiscal_quarter"]): p for p in answer["periods"]}


def test_statements_are_every_quarter_held_with_what_follows_from_them(get):
    answer = get("/companies/TRNB-A/statements")
    assert (answer["period"], answer["basis"], answer["as_of"]) == ("quarter", "latest", None)
    held = by_period(answer)
    assert list(held) == [(2023, 1), (2023, 2), (2023, 3), (2023, 4), (2024, 1)]
    assert held[2023, 1] == {
        "fiscal_year": 2023,
        "fiscal_quarter": 1,
        "start": "2023-01-01",
        "end": "2023-03-31",
        "currency": "USD",
        "metrics": {
            "revenue": 100,
            "gross_profit": 40,
            "operating_income": 20,
            "net_income": 10,
            "eps_diluted": Decimal("0.10"),
            "operating_cash_flow": 30,
            "capex": 5,
            "assets": 1000,
        },
        "split_adjusted": {"eps_diluted": Decimal("0.025")},
        "subtracted": [],
        "released": [],
        "estimated": [],
        "known_at": "2023-05-02T20:00:00+00:00",
        "filing": {"key": "T-23Q1", "form": "10-Q", "url": "https://filings.example.com/T-23Q1"},
        "computed": {
            "gross_margin": Decimal("0.4"),
            "operating_margin": Decimal("0.2"),
            "net_margin": Decimal("0.1"),
            "free_cash_flow": 25,
            "revenue_growth": None,
            "trailing_revenue": None,
            "trailing_net_income": None,
        },
    }
    fourth = held[2023, 4]
    assert fourth["subtracted"] == ["revenue", "net_income"] and fourth["metrics"]["assets"] == 1300
    assert fourth["computed"]["trailing_revenue"] == Decimal("460.25")
    assert fourth["computed"]["trailing_net_income"] == 46
    assert fourth["metrics"]["gross_profit"] is None and fourth["computed"]["gross_margin"] is None
    restated = held[2024, 1]
    assert restated["metrics"]["revenue"] == 145 and restated["filing"]["key"] == "T-25Q1"
    assert restated["computed"]["revenue_growth"] == Decimal("0.45")
    assert restated["computed"]["trailing_revenue"] == Decimal("505.25")


def test_the_years_asked_for_still_compare_with_those_before(get):
    (only,) = get("/companies/TRNB-A/statements", from_year=2024)["periods"]
    assert only["computed"]["revenue_growth"] == Decimal("0.45")
    assert only["computed"]["trailing_revenue"] == Decimal("505.25")
    assert len(get("/companies/TRNB-A/statements", to_year=2023)["periods"]) == 4


def test_a_year_has_the_balances_at_its_end(get):
    held = by_period(get("/companies/VLMR/statements", period="annual"))
    assert list(held) == [(2023, 0), (2024, 0)]
    year = held[2024, 0]
    assert (year["start"], year["end"], year["currency"]) == ("2023-07-01", "2024-06-30", "EUR")
    assert year["metrics"]["revenue"] == 1000 and year["metrics"]["assets"] == 7024
    assert year["computed"]["revenue_growth"] == Decimal("0.25")
    assert year["computed"]["free_cash_flow"] == -10 and year["computed"]["trailing_revenue"] == 1000
    (tarnbrook,) = get("/companies/TRNB-A/statements", period="annual")["periods"]
    assert tarnbrook["metrics"]["revenue"] == Decimal("460.25") and tarnbrook["metrics"]["assets"] == 1300
    assert tarnbrook["subtracted"] == []


def test_as_of_hides_what_was_not_known_yet(get):
    path = "/companies/TRNB-A/statements"
    before = {"as_of": "2025-01-01T00:00:00Z"}
    first = by_period(get(path, basis="first", **before))
    assert first[2024, 1]["metrics"]["revenue"] == 150
    assert first[2024, 1]["computed"]["revenue_growth"] == Decimal("0.5")
    # The restated figure is hidden, and the one it replaced is not brought back.
    latest = by_period(get(path, **before))
    assert latest[2024, 1]["metrics"]["revenue"] is None and latest[2024, 1]["metrics"]["net_income"] == 15
    assert latest[2024, 1]["known_at"] == "2024-05-02T20:00:00+00:00"
    # Before the annual report the fourth quarter did not exist; a time without an offset is UTC.
    at_the_second = get(path, basis="first", as_of="2024-02-20T21:00:00")
    assert at_the_second["as_of"] == "2024-02-20T21:00:00+00:00" and (2023, 4) in by_period(at_the_second)
    assert (2023, 4) not in by_period(get(path, basis="first", as_of="2024-02-20T20:59:59"))
    assert get(path, as_of="2020-01-01T00:00:00+01:00")["periods"] == []


def pages(get, path: str, **params) -> list[dict]:
    """Every item, read a page at a time."""
    items, cursor = [], {}
    while True:
        page = get(path, **params, **cursor)
        assert len(page["items"]) <= params["limit"]
        items += page["items"]
        if page["next"] is None:
            return items
        cursor = {"cursor": page["next"]}


def test_facts_are_as_filed_and_paged_without_a_gap(get):
    path = "/companies/TRNB-A/facts"
    whole = get(path)
    assert whole["next"] is None and len(whole["items"]) == 7
    assert whole["items"][0] == {
        "taxonomy": "us-gaap",
        "tag": "Revenues",
        "label": "Revenues",
        "unit": "USD",
        "start": "2023-01-01",
        "end": "2023-03-31",
        "value": 100,
        "filing": {
            "key": "T-23Q1",
            "form": "10-Q",
            "filed_on": "2023-05-02",
            "url": "https://filings.example.com/T-23Q1",
        },
    }
    for limit in (1, 2, 3):
        assert pages(get, path, limit=limit) == whole["items"]
    # Both the figure first filed and the restated one.
    assert [i["value"] for i in whole["items"] if i["end"] == "2024-03-31"] == [150, 145]


def test_a_fact_keeps_every_digit(conn):
    answer = client(conn).get(f"{API}/companies/TRNB-A/facts?tag=Revenues")
    assert '"value":12345678901234567890.123456789,' in answer.text and '"value":460.25,' in answer.text


def test_facts_are_filtered_by_taxonomy_and_tag(get):
    path = "/companies/TRNB-A/facts"
    assert [i["value"] for i in get(path, taxonomy="us-gaap", tag="Assets")["items"]] == [1300]
    assert len(pages(get, path, tag="Revenues", limit=2)) == 6
    assert get(path, taxonomy="ifrs-full")["items"] == []


def test_filings_are_newest_first_and_paged_without_a_gap(get):
    path = "/companies/TRNB-A/filings"
    whole = get(path)
    keys = [i["key"] for i in whole["items"]]
    assert keys[:4] == ["T-25Q1", "T-24Q1", "T-24Q1-8K", "T-24Q1-OLD"] and len(keys) == 8
    assert whole["items"][0] == {
        "source": "example-registry",
        "key": "T-25Q1",
        "form": "10-Q",
        "report_date": "2025-03-31",
        "filed_on": "2025-05-02",
        "accepted_at": "2025-05-02T20:00:00+00:00",
        "items": None,
        "url": "https://filings.example.com/T-25Q1",
    }
    for limit in (1, 2, 3):
        assert pages(get, path, limit=limit) == whole["items"]
    assert [i["key"] for i in pages(get, path, form="8-K", limit=1)] == ["T-24Q1-8K", "T-24Q1-OLD"]


def test_metrics_name_their_tags_in_order(get):
    metrics = get("/metrics")
    assert [m["metric"] for m in metrics][:2] == ["revenue", "gross_profit"] and len(metrics) == 8
    assert metrics[0] == {
        "metric": "revenue",
        "statement": "income",
        "period": "duration",
        "additive": True,
        "description": "Total revenue.",
        "tags": [
            {"taxonomy": "us-gaap", "tag": "Revenues", "tier": 1},
            {"taxonomy": "ifrs-full", "tag": "Revenue", "tier": 1},
            {"taxonomy": "us-gaap", "tag": "SalesRevenueNet", "tier": 2},
        ],
    }
    assert metrics[1]["tags"] == []


def test_without_the_schema_the_answer_is_503(conn):
    """A real database's error, and the connection serves on."""
    with conn.transaction(force_rollback=True):
        conn.execute("ALTER SCHEMA fundamentals RENAME TO elsewhere")
        with conn.transaction(force_rollback=True):
            assert client(conn).get(API + "/universes").status_code == 503
    assert client(conn).get(API + "/universes").status_code == 200
