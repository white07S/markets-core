"""The database suite must never pass green against a database it could not reach: named in
MARKETS_TEST_DATABASE_URL but unreachable is a failure, not a skip. This runs the suite in a child
pytest against a port nothing listens on."""

import os
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).parent


def run_suite(url: str | None) -> subprocess.CompletedProcess:
    env = {k: v for k, v in os.environ.items() if k != "MARKETS_TEST_DATABASE_URL"}
    if url is not None:
        env["MARKETS_TEST_DATABASE_URL"] = url
    return subprocess.run(
        [sys.executable, "-m", "pytest", "-q", "-p", "no:cacheprovider", str(HERE / "test_database.py")],
        cwd=HERE.parent,
        check=False,
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )


def test_a_named_but_unreachable_database_fails_the_suite():
    result = run_suite("postgresql://nobody@127.0.0.1:1/none?connect_timeout=2")
    assert result.returncode != 0, result.stdout
    assert "skipped" not in result.stdout.splitlines()[-1]


def test_no_database_named_skips_the_suite():
    result = run_suite(None)
    assert result.returncode == 0 and "skipped" in result.stdout.splitlines()[-1], result.stdout
