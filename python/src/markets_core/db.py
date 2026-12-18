"""Connections to the database (PostgreSQL with TimescaleDB), at the URL the settings name."""

import psycopg
from psycopg.rows import dict_row
from psycopg_pool import ConnectionPool


def connect(url: str) -> psycopg.Connection:
    return psycopg.connect(url, autocommit=True)


def pool(url: str) -> ConnectionPool:
    """A pool for the API: rows as dicts, opened on first use."""
    return ConnectionPool(
        url, min_size=1, max_size=8, open=False, kwargs={"autocommit": True, "row_factory": dict_row}
    )
