"""The original bytes of every file taken in, kept on disk before anything is parsed.

A file lands at `<dir>/<feed>/<date>/<name>`. Its bytes are written to a temporary file in the
same directory and flushed to disk, then linked to the final name, which fails if that name
exists: a version, once there, is never replaced, even by a writer racing this one. A resent
identical file is a no-op; one whose bytes differ is kept beside the first as `<name>.<sha256>`.

The three parts of the path come from the feed's catalogue, so each is checked: a feed id or a
file name is one plain path component, a date is YYYY-MM-DD, and the result must lie under the
directory.
"""

import hashlib
import os
import re
import tempfile
from datetime import date as Date
from pathlib import Path

COMPONENT = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")


class UnsafePath(ValueError):
    pass


def keep(root: Path, feed: str, date: str, name: str, content: bytes) -> tuple[Path, str]:
    """Keeps `content` durably; returns where it is and its SHA-256 (hex)."""
    digest = hashlib.sha256(content).hexdigest()
    folder = _folder(root, feed, date, name)
    folder.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=folder, prefix=f".{name}.", suffix=".part")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
        path = folder / name
        if not _link(tmp, path) and _sha256(path) != digest:
            path = folder / f"{name}.{digest}"
            _link(tmp, path)  # if it exists, it holds these very bytes: its name is their digest
    finally:
        Path(tmp).unlink(missing_ok=True)
    _fsync_dir(folder)
    return path, digest


def _folder(root: Path, feed: str, date: str, name: str) -> Path:
    for label, part in (("feed", feed), ("file name", name)):
        if not COMPONENT.match(part) or ".." in part:
            raise UnsafePath(f"{label} {part!r} is not a plain file name")
    try:
        if Date.fromisoformat(date).isoformat() != date:
            raise ValueError
    except ValueError:
        raise UnsafePath(f"date {date!r} is not YYYY-MM-DD") from None
    base = root.resolve()
    folder = (base / feed / date).resolve()
    if not folder.is_relative_to(base) or not (folder / name).resolve().is_relative_to(base):
        raise UnsafePath(f"{feed}/{date}/{name} would land outside {base}")
    return folder


def _link(source: str, target: Path) -> bool:
    """Gives `source` the name `target` unless that name exists. True if it did."""
    try:
        os.link(source, target)
        return True
    except FileExistsError:
        return False


def _sha256(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def _fsync_dir(folder: Path) -> None:
    fd = os.open(folder, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
