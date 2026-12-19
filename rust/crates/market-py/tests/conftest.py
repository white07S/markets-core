"""A scratch store for the tests: created, migrated and filled with made-up data by the crate's
`seed` example (examples/seed.rs), dropped at the end. The database tests run when
MARKETS_TEST_DATABASE_URL names a PostgreSQL server with TimescaleDB, and are skipped otherwise.
"""

import json
import os
import subprocess
from pathlib import Path
from urllib.parse import urlsplit, urlunsplit

import pytest

DATABASE = "market_py_test"
RUST = Path(__file__).resolve().parents[3]


def seed(action: str, url: str) -> str:
    command = ["cargo", "run", "--locked", "--quiet", "-p", "market-py", "--example", "seed", "--"]
    done = subprocess.run(
        [*command, action, url, DATABASE], cwd=RUST, check=True, capture_output=True, text=True
    )
    return done.stdout


@pytest.fixture(scope="session")
def server_url() -> str:
    url = os.environ.get("MARKETS_TEST_DATABASE_URL")
    if url is None:
        pytest.skip("MARKETS_TEST_DATABASE_URL is unset")
    if not url.strip():
        raise RuntimeError("MARKETS_TEST_DATABASE_URL is empty")
    return url


@pytest.fixture(scope="session")
def seeded(server_url: str) -> dict:
    """The series ids of the made-up data, and the URL of its database read as `markets_read`."""
    try:
        series = json.loads(seed("create", server_url))
        parts = urlsplit(server_url)
        query = "&".join(q for q in [parts.query, "options=-c%20role%3Dmarkets_read"] if q)
        url = urlunsplit((parts.scheme, parts.netloc, f"/{DATABASE}", query, ""))
        yield {**series, "url": url}
    except subprocess.CalledProcessError as error:
        raise RuntimeError(f"seed failed: {error.stderr}") from error
    finally:
        seed("drop", server_url)
