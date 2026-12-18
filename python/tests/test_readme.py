"""The README's Quick start, run where it can be without Docker or the network."""

import os
import stat
import subprocess

from markdown_it import MarkdownIt

from markets_core.settings import ROOT


def quick_start() -> list[str]:
    """The lines of the Quick start's first shell block."""
    tokens = MarkdownIt("commonmark").parse((ROOT / "README.md").read_text())
    start = next(i for i, t in enumerate(tokens) if t.type == "inline" and t.content == "Quick start")
    block = next(t for t in tokens[start:] if t.type == "fence" and t.info == "sh")
    return block.content.splitlines()


def test_the_quick_start_writes_the_password_file_for_its_owner_only(tmp_path):
    # The file holds the database superuser's password; the usual umask 022 would make it
    # readable by every user of the machine.
    (line,) = [line for line in quick_start() if ".env" in line]
    old = os.umask(0o022)
    try:
        subprocess.run(["bash", "-ec", line], cwd=tmp_path, check=True)
    finally:
        os.umask(old)
    env = tmp_path / ".env"
    assert stat.S_IMODE(env.stat().st_mode) == 0o600
    name, value = env.read_text().strip().split("=", 1)
    assert name == "MARKETS_DATABASE_PASSWORD" and len(value) >= 32
