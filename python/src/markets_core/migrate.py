"""Brings the database's schema forward and applies the retention setting. Safe to run on every
start; `markets-migrate` runs it.

1. **Version.** The database's schema version (table `schema_version`) must not be newer than
   SCHEMA_VERSION: a database written by a newer markets-core is refused, not altered.
2. **Tables** (sql/schema.sql): every statement can run again without harm.
3. **Continuous aggregates** (sql/aggregates/<name>.sql, one each): each is built from its file.
   The SHA-256 of the definition it was built from is kept in `aggregate_definitions`; when the file
   says something else (or the aggregate predates that record, as one made by the prototype's
   schema does), a replacement is built and refreshed before it takes the original name.
   That can take a while on a large database, and is logged as it happens.
4. **Retention:** with retention.days set, rows and per-minute aggregates older than that
   many days are dropped by TimescaleDB's retention jobs; unset, any such job is removed.
"""

import hashlib
import logging
import time
from pathlib import Path
from uuid import uuid4

import psycopg
import sqlparse
from psycopg.rows import tuple_row
from psycopg.sql import SQL as Statement
from psycopg.sql import Identifier, Literal

from markets_core import db, logs
from markets_core.settings import ROOT, load_or_exit

SQL = ROOT / "sql"
SCHEMA = SQL / "schema.sql"
# In dependency order. Each is defined in sql/aggregates/<name>.sql.
AGGREGATES = ("quotes_1m", "trades_1m")
# The hypertables and continuous aggregates a retention setting applies to.
RETAINED = ("quotes", "trades", "quotes_1m", "trades_1m")
# Raise it when a change to the schema needs this code (or newer) to read it.
SCHEMA_VERSION = 3

log = logging.getLogger("markets_core.migrate")


class SchemaTooNew(RuntimeError):
    pass


class AggregateError(RuntimeError):
    pass


def migrate(conn: psycopg.Connection, retention_days: int | None, sql: Path = SQL) -> None:
    """Every step above, in order. `conn` must be in autocommit mode."""
    found = schema_version(conn)
    if found is not None and found > SCHEMA_VERSION:
        raise SchemaTooNew(
            f"the database's schema is version {found}; this code knows up to {SCHEMA_VERSION}"
        )
    apply_schema(conn, (sql / "schema.sql").read_text(encoding="utf-8"))
    for name in AGGREGATES:
        apply_aggregate(conn, name, (sql / "aggregates" / f"{name}.sql").read_text(encoding="utf-8"))
    apply_retention(conn, retention_days)
    conn.execute(
        "INSERT INTO schema_version (version) VALUES (%s)"
        " ON CONFLICT (only_row) DO UPDATE SET version = excluded.version, applied_at = now()",
        [SCHEMA_VERSION],
    )


def schema_version(conn: psycopg.Connection) -> int | None:
    """The version recorded in the database, or None before there was one."""
    if _one(conn, "SELECT to_regclass('schema_version') IS NOT NULL"):
        return _one(conn, "SELECT version FROM schema_version")
    return None


def apply_schema(conn: psycopg.Connection, sql: str) -> None:
    """Runs the statements one at a time, outside a transaction block: TimescaleDB refuses to
    create a continuous aggregate inside one."""
    for statement in _statements(sql):
        conn.execute(statement)


def definition_hash(sql: str) -> str:
    """The SHA-256 of a definition with its comments and spacing set aside, so that rewording a
    comment does not rebuild an aggregate."""
    normalized = "\n".join(sqlparse.format(s, strip_whitespace=True) for s in _statements(sql))
    return hashlib.sha256(normalized.encode()).hexdigest()


def _check_dependents(conn: psycopg.Connection, name: str) -> None:
    """Report normal dependencies before doing an expensive refresh. Views depend via rewrite rules."""
    dependents = _one(
        conn,
        """
        SELECT string_agg(DISTINCT pg_describe_object(d.classid, d.objid, d.objsubid), ', ')
        FROM pg_depend d
        LEFT JOIN pg_rewrite r ON d.classid = 'pg_rewrite'::regclass AND r.oid = d.objid
        WHERE d.refclassid = 'pg_class'::regclass AND d.refobjid = %s::regclass
          AND d.deptype = 'n' AND r.ev_class IS DISTINCT FROM d.refobjid
        """,
        name,
    )
    if dependents:
        raise AggregateError(f"cannot rebuild {name}: dependent objects: {dependents}")


def apply_aggregate(conn: psycopg.Connection, name: str, sql: str) -> bool:
    """Build and refresh under a unique name, then publish the result and its hash atomically."""
    # Hash the definition with its public name to keep existing records valid. Only the generated
    # identifier (safe both unquoted and in the policy's regclass literal) goes into executed SQL.
    digest = definition_hash(sql.replace("{aggregate}", name))
    recorded = _one(conn, "SELECT sha256 FROM aggregate_definitions WHERE name = %s", name)
    exists = _one(conn, "SELECT to_regclass(%s) IS NOT NULL", name)
    if exists and recorded == digest:
        return False
    if exists:
        _check_dependents(conn, name)
        why = "its definition changed" if recorded else "it predates recorded definitions"
        log.warning("rebuilding %s: %s", name, why)
    else:
        log.info("creating %s", name)

    began = time.monotonic()
    stage = f"aggregate_build_{uuid4().hex}"
    created = False
    try:
        # The first statement creates the aggregate. Never clean up a name we failed to create.
        create, *policies = _statements(sql.replace("{aggregate}", stage))
        conn.execute(create)
        created = True
        conn.execute(Statement("CALL refresh_continuous_aggregate({}, NULL, NULL)").format(Literal(stage)))

        with conn.transaction():
            # A scheduled refresh must not race the initial refresh or a failed build's cleanup.
            for policy in policies:
                conn.execute(policy)
            if exists:
                # RESTRICT also protects dependencies added while we were building.
                conn.execute(Statement("DROP MATERIALIZED VIEW {} RESTRICT").format(Identifier(name)))
            conn.execute(
                Statement("ALTER MATERIALIZED VIEW {} RENAME TO {}").format(
                    Identifier(stage), Identifier(name)
                )
            )
            conn.execute(
                "INSERT INTO aggregate_definitions (name, sha256) VALUES (%s, %s)"
                " ON CONFLICT (name) DO UPDATE SET sha256 = excluded.sha256, built_at = now()",
                [name, digest],
            )
    except (psycopg.Error, ValueError) as exc:
        message = f"failed to build {name} as {stage}: {exc}"
        if created:
            try:
                conn.execute(Statement("DROP MATERIALIZED VIEW {} RESTRICT").format(Identifier(stage)))
            except psycopg.Error as cleanup:
                message += f"; failed to remove {stage}: {cleanup}"
        raise AggregateError(message) from exc
    log.info("%s built and refreshed in %.1f s", name, time.monotonic() - began)
    return True


def apply_retention(conn: psycopg.Connection, days: int | None) -> None:
    """Replaces every retention job of RETAINED with one for `days`, or with none, in one
    transaction: a failure part way leaves the policies as they were."""
    with conn.transaction():
        for name in RETAINED:
            conn.execute("SELECT remove_retention_policy(%s, if_exists => true)", [name])
            if days is not None:
                conn.execute("SELECT add_retention_policy(%s, make_interval(days => %s))", [name, days])


def _one(conn: psycopg.Connection, sql: str, *params):
    """The first column of the first row, or None; whatever row factory `conn` has."""
    row = conn.cursor(row_factory=tuple_row).execute(sql, params or None).fetchone()
    return row[0] if row else None


def _statements(sql: str) -> list[str]:
    return [s for s in sqlparse.split(sqlparse.format(sql, strip_comments=True)) if s.strip()]


def main() -> None:
    settings = load_or_exit()
    logs.setup(settings.secrets())
    with db.connect(settings.database_url) as conn:
        conn.execute("SET client_min_messages = warning")
        try:
            migrate(conn, settings.retention_days)
        except (SchemaTooNew, AggregateError) as e:
            raise SystemExit(f"markets-migrate: {e}") from None
    kept = f"{settings.retention_days} days" if settings.retention_days else "everything"
    log.info("schema version %d applied; retention: %s", SCHEMA_VERSION, kept)


if __name__ == "__main__":
    main()
