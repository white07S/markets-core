"""Brings the database's schema forward and applies the retention setting. Safe to run on every
start; `markets-migrate` runs it.

1. **Version.** The database's schema version (table `schema_version`) must not be newer than
   SCHEMA_VERSION: a database written by a newer markets-core is refused, not altered.
2. **Tables** (sql/schema.sql): every statement can run again without harm.
3. **Held days of a database from before version 5**, whose files have no entries in `file_days`:
   the rows they hold are described day by day, each day in a transaction of its own and logged
   with its progress, then `files.days_recorded` is required. Loads go on meanwhile: from step 2
   on, a collector of an earlier release, which does not describe its files, is refused (the
   trigger files_refuse_older_collector), so the files to describe are fixed. Run again after a
   failure, it reads every day again and adds what is missing.
4. **Continuous aggregates** (sql/aggregates/<name>.sql, one each): each is built from its file.
   The SHA-256 of the definition it was built from is kept in `aggregate_definitions`; when the file
   says something else (or the aggregate predates that record, as one made by the prototype's
   schema does), a replacement is built and refreshed before it takes the original name.
   That can take a while on a large database, and is logged as it happens. The old aggregate's
   TimescaleDB jobs are paused just before it is dropped (a refresh still running would fail the
   drop), and scheduled again if the rebuild fails.
5. **Serving summaries** (markets_core.serving): their procedures are created or replaced.
6. **Retention:** with retention.days set, rows (with their serving summaries) and per-minute
   aggregates older than that many days are dropped by TimescaleDB jobs; unset, any such job is
   removed. An older version's retention and columnstore policies on the rows are stopped first:
   they take none of serving's locks, and TimescaleDB starts a new job at once.
7. **Compression:** serving's job that moves old chunks of rows to the columnstore is scheduled,
   in place of those columnstore policies (they deadlock with retention).
8. **Summaries of a database from before version 4**, which has rows but no summaries of them:
   every day held is rebuilt from its rows, one transaction per day, logged. After retention, so
   no old policy drops rows already summed.
"""

import hashlib
import logging
import time
from datetime import UTC, datetime, timedelta
from pathlib import Path
from uuid import uuid4

import psycopg
import sqlparse
from psycopg.rows import tuple_row
from psycopg.sql import SQL as Statement
from psycopg.sql import Identifier, Literal

from markets_core import db, logs, serving
from markets_core.settings import ROOT, load_or_exit

SQL = ROOT / "sql"
SCHEMA = SQL / "schema.sql"
# In dependency order. Each is defined in sql/aggregates/<name>.sql.
AGGREGATES = ("quotes_1m", "trades_1m")
# The hypertables and continuous aggregates a retention setting applies to.
RETAINED = ("quotes", "trades", "quotes_1m", "trades_1m")
# Raise it when a change to the schema needs this code (or newer) to read it.
SCHEMA_VERSION = 5
# The first version with serving summaries written as files are taken in.
SERVING_SINCE = 4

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
    describe_held_days(conn)
    for name in AGGREGATES:
        apply_aggregate(conn, name, (sql / "aggregates" / f"{name}.sql").read_text(encoding="utf-8"))
    serving.install(conn)
    # Retention first: TimescaleDB's policies of an older version drop rows without their summaries.
    apply_retention(conn, retention_days)
    serving.schedule_compression(conn)
    if found is None or found < SERVING_SINCE:
        serving.rebuild_all(conn)
    grant_reading(conn)
    conn.execute(
        "INSERT INTO schema_version (version) VALUES (%s)"
        " ON CONFLICT (only_row) DO UPDATE SET version = excluded.version, applied_at = now()",
        [SCHEMA_VERSION],
    )


# What markets-api reads of these tables (markets_core.queries).
READ_TABLES = (
    "files",
    "file_days",
    "quotes",
    "trades",
    "quotes_1m",
    "trades_1m",
    "instruments",
    "serving.feed_minute",
    "serving.quotes_day",
    "serving.trades_day",
)


def grant_reading(conn: psycopg.Connection) -> None:
    """Lets the store's read role (`markets_read`, created by `markets-engine migrate`) read what
    the API reads here, so an API that reads the engine's store under a login granted only that
    role can still show the days before `api.collector_before` from these tables. Without the
    role, nothing: run this again after `markets-engine migrate` has created it."""
    if not _one(conn, "SELECT EXISTS (SELECT FROM pg_roles WHERE rolname = 'markets_read')"):
        return
    conn.execute("GRANT USAGE ON SCHEMA serving TO markets_read")
    conn.execute(f"GRANT SELECT ON {', '.join(READ_TABLES)} TO markets_read")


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


# Per UTC day, the rows of files not yet described (files.days_recorded unset), as the collector
# describes a file's rows (ingest._record_days): per file and day, the count, first and last time,
# and the chunk that holds the day.
_DESCRIBE_DAY = """
INSERT INTO file_days (feed, name, day, rows, first_at, last_at, chunk)
SELECT r.feed, r.file, %(day)s, r.n, r.first_at, r.last_at, format('%%I.%%I', c.chunk_schema, c.chunk_name)
FROM (
    SELECT 'quotes' AS tbl, feed, file, count(*) AS n, min(ts) AS first_at, max(ts) AS last_at
    FROM quotes WHERE ts >= %(start)s AND ts < %(end)s GROUP BY 1, 2, 3
    UNION ALL
    SELECT 'trades', feed, file, count(*), min(published), max(published)
    FROM trades WHERE published >= %(start)s AND published < %(end)s GROUP BY 1, 2, 3
) r
JOIN files f ON f.feed = r.feed AND f.name = r.file AND f.days_recorded IS NULL
JOIN timescaledb_information.chunks c
    ON format('%%I.%%I', c.hypertable_schema, c.hypertable_name)::regclass = r.tbl::regclass
   AND c.range_start <= %(start)s AND c.range_end > %(start)s
ON CONFLICT DO NOTHING
"""


def describe_held_days(conn: psycopg.Connection) -> None:
    """Step 3: describes the rows of files taken in before `file_days`, then requires
    files.days_recorded. Does nothing once it is required."""
    required = (
        "SELECT attnotnull FROM pg_attribute WHERE attrelid = 'files'::regclass AND attname = 'days_recorded'"
    )
    if _one(conn, required):
        return
    began = time.monotonic()
    if _one(conn, "SELECT EXISTS (SELECT FROM files WHERE days_recorded IS NULL)"):
        days = serving.chunk_days(conn)
        log.warning("describing where the rows of earlier files are held: %d days to read", len(days))
        for i, day in enumerate(days, start=1):
            start = datetime.combine(day, datetime.min.time(), UTC)
            with conn.transaction():
                # As a file does (serving.LOCK): the retention job drops no chunk while this reads it.
                conn.execute("SELECT pg_advisory_xact_lock_shared(%s)", [serving.LOCK])
                added = conn.execute(
                    _DESCRIBE_DAY, {"day": day, "start": start, "end": start + timedelta(days=1)}
                )
            log.info(
                "held rows of %s described: %d entries; day %d of %d, %.1f s so far",
                day, added.rowcount, i, len(days), time.monotonic() - began,
            )  # fmt: skip
    with conn.transaction():
        conn.execute("UPDATE files SET days_recorded = true WHERE days_recorded IS NULL")
        conn.execute("ALTER TABLE files ALTER COLUMN days_recorded SET NOT NULL")
    log.info("files.days_recorded required, %.1f s", time.monotonic() - began)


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
    paused: list[int] = []
    try:
        # The first statement creates the aggregate. Never clean up a name we failed to create.
        create, *policies = _statements(sql.replace("{aggregate}", stage))
        conn.execute(create)
        created = True
        conn.execute(Statement("CALL refresh_continuous_aggregate({}, NULL, NULL)").format(Literal(stage)))

        # The drop below takes the old aggregate's jobs with it, but fails under one still running.
        paused = pause_jobs(conn, _jobs_on(conn, name) if exists else [])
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
        for job in paused:
            try:
                conn.execute("SELECT alter_job(%s, scheduled => true)", [job])
            except psycopg.Error as resume:
                message += f"; failed to schedule job {job} again: {resume}"
        raise AggregateError(message) from exc
    log.info("%s built and refreshed in %.1f s", name, time.monotonic() - began)
    return True


def pause_jobs(conn: psycopg.Connection, job_ids: list[int], timeout: float = 30.0) -> list[int]:
    """Unschedules the TimescaleDB jobs `job_ids`, so the scheduler starts none of them again, then
    ends any still running and waits for it. Returns the ids of those that were scheduled: the
    ones to schedule again to undo this. A job someone had already unscheduled (a retention
    policy held back to keep old rows, say) must stay so. Dropping a table or an aggregate while
    one of its jobs runs fails with "tuple concurrently deleted" (or updated)."""
    cur = conn.cursor(row_factory=tuple_row)
    names, paused = [], []
    for job in job_ids:
        name, on = cur.execute(
            "SELECT application_name, scheduled FROM timescaledb_information.jobs WHERE job_id = %s", [job]
        ).fetchone()
        names.append(name)
        if on:
            paused.append(job)
            cur.execute("SELECT alter_job(%s, scheduled => false)", [job])
    # A job's worker reports the job's application name ("<policy> [<job id>]") until it ends.
    # Job ids are per database, so another database's worker may carry the same name.
    deadline = time.monotonic() + timeout
    running = (
        "SELECT pid FROM pg_stat_activity WHERE datname = current_database() AND application_name = ANY(%s)"
    )
    while pids := [pid for (pid,) in cur.execute(running, [names])]:
        if time.monotonic() > deadline:
            raise TimeoutError(f"TimescaleDB jobs {names} still running after {timeout:.0f} s")
        for pid in pids:
            cur.execute("SELECT pg_terminate_backend(%s)", [pid])
        time.sleep(0.05)
    return paused


def stop_jobs(conn: psycopg.Connection, job_ids: list[int], timeout: float = 30.0) -> None:
    """Pauses the TimescaleDB jobs `job_ids` (`pause_jobs`) and deletes them."""
    pause_jobs(conn, job_ids, timeout)
    for job in job_ids:
        conn.execute("SELECT delete_job(%s)", [job])


def _jobs_on(conn: psycopg.Connection, name: str) -> list[int]:
    """The ids of the TimescaleDB jobs on the hypertable or continuous aggregate `name`, resolved
    as the drop resolves it (by search_path), not those of a namesake in another schema. (A job on
    no hypertable has no name: quote_ident keeps it null, where format() would fail.)"""
    cur = conn.cursor(row_factory=tuple_row)
    return [
        job
        for (job,) in cur.execute(
            "SELECT job_id FROM timescaledb_information.jobs"
            " WHERE to_regclass(quote_ident(hypertable_schema) || '.' || quote_ident(hypertable_name))"
            " = to_regclass(%s)",
            [name],
        )
    ]


def apply_retention(conn: psycopg.Connection, days: int | None) -> None:
    """Replaces every retention job of RETAINED with one for `days`, or with none, in one
    transaction: a failure part way leaves the jobs as they were, an older version's policies
    paused below scheduled again. The aggregates have TimescaleDB's
    retention policies; the rows are dropped with their summaries by serving's own job."""
    # An older version's retention and columnstore policies on the rows: stopped before serving's
    # job, which TimescaleDB may start at once, is scheduled. Neither takes serving.LOCK, so
    # either could change chunks beside it (drop_chunks and compression deadlock).
    old = (
        conn.cursor(row_factory=tuple_row)
        .execute(
            "SELECT job_id, proc_name FROM timescaledb_information.jobs"
            " WHERE proc_name IN ('policy_retention', 'policy_compression')"
            " AND hypertable_schema = current_schema() AND hypertable_name IN ('quotes', 'trades')"
        )
        .fetchall()
    )
    paused = pause_jobs(conn, [job for job, _ in old])
    try:
        with conn.transaction():
            # Retention policies go below; columnstore policies have serving's job instead.
            for job, proc in old:
                if proc == "policy_compression":
                    conn.execute("SELECT delete_job(%s)", [job])
            for name in RETAINED:
                conn.execute("SELECT remove_retention_policy(%s, if_exists => true)", [name])
                # The rows go with their serving summaries, in one job of their own (serving).
                if days is not None and name in AGGREGATES:
                    conn.execute("SELECT add_retention_policy(%s, make_interval(days => %s))", [name, days])
            serving.apply_retention(conn, days)
    except psycopg.Error as exc:
        for job in paused:
            try:
                conn.execute("SELECT alter_job(%s, scheduled => true)", [job])
            except psycopg.Error as resume:
                exc.add_note(f"failed to schedule job {job} again: {resume}")
        raise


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
