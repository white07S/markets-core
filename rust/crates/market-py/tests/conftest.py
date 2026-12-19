"""A scratch store for the database tests (scratch.py), made once per session. They run when
MARKETS_TEST_DATABASE_URL names a PostgreSQL server with TimescaleDB, and are skipped otherwise.
"""

import os

import pytest
import scratch

PASSWORD_ENV = "MARKET_PY_TEST_PASSWORD"


@pytest.fixture(scope="session")
def server() -> scratch.Server:
    found = scratch.Server.from_environment()
    if found is None:
        pytest.skip(f"{scratch.VARIABLE} is unset")
    return found


@pytest.fixture(scope="session")
def seeded(server: scratch.Server):
    """The series ids of the made-up data, and how to read it as `markets_read`: a URL without
    the password, which is handed over in the environment variable PASSWORD_ENV."""
    with scratch.store(server) as series:
        if server.password() is not None:
            os.environ[PASSWORD_ENV] = server.password()
        try:
            yield {
                **series,
                "url": server.reader_url(),
                "password_env": PASSWORD_ENV if server.password() is not None else None,
            }
        finally:
            os.environ.pop(PASSWORD_ENV, None)
