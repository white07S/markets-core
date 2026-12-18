"""Brings the database's schema forward (sql/schema.sql) and applies the retention setting.

Every statement in the schema can run again without harm, so `markets-migrate` is safe to run on
every start. Retention: with MARKETS_RETENTION_DAYS set, rows and per-minute aggregates older
than that many days are dropped by TimescaleDB's retention jobs; unset, any such job is removed
and everything is kept.
"""

import logging

import psycopg
import sqlparse

from markets_core import db
from markets_core.settings import ROOT, load_or_exit

SCHEMA = ROOT / "sql" / "schema.sql"
# The hypertables and continuous aggregates a retention setting applies to.
RETAINED = ("quotes", "trades", "quotes_1m", "trades_1m")

log = logging.getLogger("markets_core.migrate")


def apply_schema(conn: psycopg.Connection, sql: str) -> None:
    """Runs the statements one at a time, outside a transaction block: TimescaleDB refuses to
    create a continuous aggregate inside one."""
    for statement in sqlparse.split(sql):
        if sqlparse.format(statement, strip_comments=True).strip():
            conn.execute(statement)


def apply_retention(conn: psycopg.Connection, days: int | None) -> None:
    """Replaces every retention job of RETAINED with one for `days`, or with none, in one
    transaction: a failure part way leaves the policies as they were."""
    with conn.transaction():
        for name in RETAINED:
            conn.execute("SELECT remove_retention_policy(%s, if_exists => true)", [name])
            if days is not None:
                conn.execute("SELECT add_retention_policy(%s, make_interval(days => %s))", [name, days])


def main() -> None:
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(name)s %(message)s")
    settings = load_or_exit()
    with db.connect(settings.database_url) as conn:
        conn.execute("SET client_min_messages = warning")
        apply_schema(conn, SCHEMA.read_text(encoding="utf-8"))
        apply_retention(conn, settings.retention_days)
    kept = f"{settings.retention_days} days" if settings.retention_days else "everything"
    log.info("schema applied; retention: %s", kept)


if __name__ == "__main__":
    main()
