"""The reference-data schema (sql/reference_data.sql, schema `ref`) next to the main schema: applied
twice after `markets-migrate`, then the worked rows and the SQL test file, whose assertions raise.
Needs MARKETS_TEST_DATABASE_URL like test_database.py; unset, it is skipped. The same files also
run on their own in CI's `sql` job.
"""

import os

import psycopg
import pytest

from markets_core import migrate

URL = os.environ.get("MARKETS_TEST_DATABASE_URL", "")
pytestmark = pytest.mark.skipif(not URL, reason="MARKETS_TEST_DATABASE_URL is not set")

FILES = [
    "reference_data.sql",
    "reference_data.sql",  # a second run changes nothing
    "reference_data_examples.sql",
    "tests/reference_data_test.sql",
]


def run_file(conn: psycopg.Connection, name: str) -> None:
    # Without parameters psycopg sends the file as one simple query: every statement runs, in order.
    conn.execute((migrate.SQL / name).read_text(encoding="utf-8"))


def test_reference_data_applies_next_to_the_main_schema_and_its_tests_pass():
    with psycopg.connect(URL, autocommit=True, connect_timeout=10) as conn:
        conn.execute("SET client_min_messages = warning")
        conn.execute("DROP SCHEMA IF EXISTS ref CASCADE")
        migrate.migrate(conn, None)
        for name in FILES:
            run_file(conn, name)
        examples = conn.execute("SELECT count(*) FROM ref.series_link").fetchone()
        assert examples is not None and examples[0] > 0
