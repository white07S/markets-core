"""The scratch store the database tests read: made by the crate's example `seed`
(examples/seed.rs), which takes the server from MARKETS_TEST_DATABASE_URL in its environment,
never on its command line.

The server is read once, into a `Server`, and both `create` and `drop` go to that one, whatever
the environment says by the time the tests end. `create` tags what it makes with a token of
this run and `drop` removes only what carries it, so a teardown never removes a database or
roles another run (or another server) holds. No value pytest shows holds the password: the
`Server` hides its URL from `repr`, and no function takes the URL as an argument or keeps it
in a local variable.
"""

import json
import os
import secrets
import subprocess
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import unquote, urlsplit, urlunsplit

DATABASE = "market_py_test"
VARIABLE = "MARKETS_TEST_DATABASE_URL"
RUST = Path(__file__).resolve().parents[3]
COMMAND = ["cargo", "run", "--locked", "--quiet", "-p", "market-py", "--example", "seed", "--"]

Run = Callable[..., subprocess.CompletedProcess]


class SeedError(RuntimeError):
    """`seed` failed; the message is its standard error."""


class Server:
    """The server MARKETS_TEST_DATABASE_URL named when it was read."""

    def __init__(self, url: str):
        self.__url = url

    @classmethod
    def from_environment(cls) -> "Server | None":
        """`None` when the variable is unset; refused when it is empty."""
        if VARIABLE not in os.environ:
            return None
        if not os.environ[VARIABLE].strip():
            raise RuntimeError(f"{VARIABLE} is empty")
        return cls(os.environ[VARIABLE])

    def __repr__(self) -> str:
        return f"Server(<from {VARIABLE}>)"

    def environment(self) -> dict[str, str]:
        """The environment for `seed`: this server, whatever the variable says now."""
        return {**os.environ, VARIABLE: self.__url}

    def password(self) -> str | None:
        password = urlsplit(self.__url).password
        return unquote(password) if password else None

    def reader_url(self) -> str:
        """The scratch store as `markets_read`, without the password."""
        parts = urlsplit(self.__url)
        netloc = f"{parts.username}@{parts.hostname or ''}" if parts.username else parts.hostname or ""
        if parts.port:
            netloc = f"{netloc}:{parts.port}"
        query = "&".join(q for q in [parts.query, "options=-c%20role%3Dmarkets_read"] if q)
        return urlunsplit((parts.scheme, netloc, f"/{DATABASE}", query, ""))


def seed(action: str, server: Server, token: str, run: Run = subprocess.run) -> str:
    try:
        done = run(
            [*COMMAND, action, DATABASE, token],
            cwd=RUST,
            env=server.environment(),
            check=True,
            capture_output=True,
            text=True,
        )
    except subprocess.CalledProcessError as error:
        # Not chained: the original holds the whole command and its output.
        raise SeedError(f"seed {action} failed: {error.stderr}") from None
    return done.stdout


@contextmanager
def store(server: Server, run: Run = subprocess.run) -> Iterator[dict]:
    """The scratch store for the length of the block: its series ids. Dropped after only when
    `create` succeeded, and then only what this `create` made."""
    token = secrets.token_hex(16)
    series = json.loads(seed("create", server, token, run))
    try:
        yield series
    finally:
        seed("drop", server, token, run)
