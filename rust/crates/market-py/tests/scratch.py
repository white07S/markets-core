"""The scratch store the database tests read: made by the crate's example `seed`
(examples/seed.rs), which takes the server from MARKETS_TEST_DATABASE_URL in its environment,
never on its command line.

Only what a successful `create` made is dropped: a failed `create` has dropped what it made
itself, and anything it found (a database of the same name, the roles) is left alone. A failure
never shows the server's password.
"""

import json
import subprocess
from collections.abc import Callable, Iterator
from contextlib import contextmanager
from pathlib import Path
from urllib.parse import unquote, urlsplit, urlunsplit

DATABASE = "market_py_test"
RUST = Path(__file__).resolve().parents[3]
COMMAND = ["cargo", "run", "--locked", "--quiet", "-p", "market-py", "--example", "seed", "--"]

Run = Callable[..., subprocess.CompletedProcess]


class SeedError(RuntimeError):
    """`seed` failed; the message is its standard error, without the password."""


def redact(text: str, server_url: str) -> str:
    password = urlsplit(server_url).password
    for secret in {password, unquote(password)} if password else set():
        text = text.replace(secret, "***")
    return text


def seed(action: str, server_url: str, run: Run = subprocess.run) -> str:
    try:
        done = run([*COMMAND, action, DATABASE], cwd=RUST, check=True, capture_output=True, text=True)
    except subprocess.CalledProcessError as error:
        # Not chained: the original holds the command and its output as they were.
        raise SeedError(f"seed {action} failed: {redact(error.stderr or '', server_url)}") from None
    return done.stdout


def create(server_url: str, run: Run = subprocess.run) -> dict:
    """Creates and fills the scratch store; its series ids."""
    return json.loads(seed("create", server_url, run))


def drop(server_url: str, run: Run = subprocess.run) -> None:
    seed("drop", server_url, run)


@contextmanager
def store(server_url: str, run: Run = subprocess.run) -> Iterator[dict]:
    """The scratch store for the length of the block: its series ids. Dropped after only when
    `create` succeeded."""
    series = create(server_url, run)
    try:
        yield series
    finally:
        drop(server_url, run)


def reader(server_url: str) -> tuple[str, str | None]:
    """The URL of the scratch store as `markets_read`, without the password, and the password."""
    parts = urlsplit(server_url)
    host = parts.hostname or ""
    netloc = f"{parts.username}@{host}" if parts.username else host
    if parts.port:
        netloc = f"{netloc}:{parts.port}"
    query = "&".join(q for q in [parts.query, "options=-c%20role%3Dmarkets_read"] if q)
    password = unquote(parts.password) if parts.password else None
    return urlunsplit((parts.scheme, netloc, f"/{DATABASE}", query, "")), password
