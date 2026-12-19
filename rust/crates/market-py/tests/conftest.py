"""A scratch store for the database tests (scratch.py), made once per session. They run when
MARKETS_TEST_DATABASE_URL names a PostgreSQL server with TimescaleDB, and are skipped otherwise.
"""

import os

import pytest
import scratch

PASSWORD_ENV = "MARKET_PY_TEST_PASSWORD"


@pytest.fixture(scope="session")
def server_url() -> str:
    url = os.environ.get("MARKETS_TEST_DATABASE_URL")
    if url is None:
        pytest.skip("MARKETS_TEST_DATABASE_URL is unset")
    if not url.strip():
        raise RuntimeError("MARKETS_TEST_DATABASE_URL is empty")
    return url


@pytest.fixture(scope="session")
def seeded(server_url: str):
    """The series ids of the made-up data, and how to read it as `markets_read`: a URL without
    the password, which is handed over in the environment variable PASSWORD_ENV."""
    url, password = scratch.reader(server_url)
    with scratch.store(server_url) as series:
        if password is not None:
            os.environ[PASSWORD_ENV] = password
        try:
            yield {**series, "url": url, "password_env": PASSWORD_ENV if password is not None else None}
        finally:
            os.environ.pop(PASSWORD_ENV, None)
