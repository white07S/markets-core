"""The scratch store's own rules, with `seed` stood in for: never drop what a failed create
found, and never show the server's password."""

import subprocess
import traceback

import pytest
import scratch

URL = "postgresql://postgres:hunter2-example@127.0.0.1:5432/postgres"


class Seed:
    """Records the actions asked; `create` fails like a seed that found the database taken."""

    def __init__(self, create_fails: bool):
        self.create_fails = create_fails
        self.actions: list[str] = []

    def __call__(self, command, **kwargs):
        action = command[-2]
        self.actions.append(action)
        assert URL not in command and "hunter2-example" not in " ".join(command)
        if action == "create" and self.create_fails:
            raise subprocess.CalledProcessError(
                1, command, output="", stderr=f'database "market_py_test" already exists ({URL})'
            )
        out = '{"trades": 1, "quotes": 2, "mixed": 3, "wide": 4}' if action == "create" else ""
        return subprocess.CompletedProcess(command, 0, stdout=out, stderr="")


def session(seed: Seed) -> None:
    """The fixture's store, around a test."""
    with scratch.store(URL, seed) as series:
        assert series["trades"] == 1


def test_a_failed_create_drops_nothing():
    seed = Seed(create_fails=True)
    with pytest.raises(scratch.SeedError):
        session(seed)
    assert seed.actions == ["create"]


def test_a_successful_create_is_dropped_after():
    seed = Seed(create_fails=False)
    session(seed)
    assert seed.actions == ["create", "drop"]


def test_a_failure_never_shows_the_password():
    with pytest.raises(scratch.SeedError) as failed:
        scratch.create(URL, Seed(create_fails=True))
    shown = "".join(traceback.format_exception(failed.value))
    assert "already exists" in shown
    assert "hunter2-example" not in shown


def test_the_reader_url_holds_no_password():
    url, password = scratch.reader(URL)
    assert password == "hunter2-example"
    assert "hunter2" not in url
    assert url.startswith("postgresql://postgres@127.0.0.1:5432/market_py_test?")
