"""The scratch store's own rules: never drop what a failed create found, drop only from the
server and with the token of the create, and never show the server's password."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest
import scratch

URL = "postgresql://postgres:hunter2-example@127.0.0.1:5432/postgres"
OTHER = "postgresql://postgres:other-example@10.0.0.9:5432/postgres"


class Seed:
    """Records what `seed` is asked, and the server it is pointed at; `create` fails like a seed
    that found the database taken."""

    def __init__(self, create_fails: bool):
        self.create_fails = create_fails
        self.calls: list[tuple[str, str, str]] = []

    def __call__(self, command, *, env, **kwargs):
        action, token = command[-3], command[-1]
        self.calls.append((action, token, env[scratch.VARIABLE]))
        assert not any("hunter2" in part for part in command)
        if action == "create" and self.create_fails:
            raise subprocess.CalledProcessError(1, command, stderr='database "market_py_test" already exists')
        out = json.dumps({"trades": 1}) if action == "create" else ""
        return subprocess.CompletedProcess(command, 0, stdout=out, stderr="")


def test_a_failed_create_drops_nothing():
    seed = Seed(create_fails=True)
    with pytest.raises(scratch.SeedError), scratch.store(scratch.Server(URL), seed):
        pass
    assert [call[0] for call in seed.calls] == ["create"]


def test_the_drop_goes_to_the_server_and_token_of_the_create(monkeypatch):
    seed = Seed(create_fails=False)
    monkeypatch.setenv(scratch.VARIABLE, URL)
    with scratch.store(scratch.Server.from_environment(), seed) as series:
        assert series == {"trades": 1}
        # The variable names another server by the time the tests end.
        monkeypatch.setenv(scratch.VARIABLE, OTHER)
    (create, create_token, create_url), (drop, drop_token, drop_url) = seed.calls
    assert (create, drop) == ("create", "drop")
    assert drop_url == create_url == URL
    assert drop_token == create_token and len(create_token) == 32


def test_a_server_never_shows_its_url():
    server = scratch.Server(URL)
    assert "hunter2" not in repr(server) and "127.0.0.1" not in repr(server)
    assert server.password() == "hunter2-example"
    assert "hunter2" not in server.reader_url()
    assert server.reader_url().startswith("postgresql://postgres@127.0.0.1:5432/market_py_test?")


@pytest.mark.skipif(shutil.which("cargo") is None, reason="runs the seed with cargo")
@pytest.mark.parametrize("flags", [[], ["--showlocals", "--tb=long"]])
def test_a_failed_seed_never_shows_the_password_in_pytest_output(flags):
    """The real fixture, in a pytest of its own, against a server nobody listens on."""
    env = {**os.environ, scratch.VARIABLE: "postgresql://postgres:hunter2-example@127.0.0.1:1/postgres"}
    tests = Path(__file__).resolve().parent
    done = subprocess.run(
        [
            sys.executable,
            "-m",
            "pytest",
            "-p",
            "no:cacheprovider",
            *flags,
            f"{tests}/test_market_py.py::test_latest",
        ],
        check=False,
        cwd=tests.parent,
        env=env,
        capture_output=True,
        text=True,
        timeout=600,
    )
    shown = done.stdout + done.stderr
    assert done.returncode != 0
    assert "seed create failed" in shown
    assert "hunter2" not in shown
