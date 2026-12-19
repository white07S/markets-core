"""The original bytes of every file taken in, kept on disk before anything is parsed.

A file lands at `<dir>/<feed>/<date>/<name>`. Its bytes are written to a temporary file in the
same directory and flushed to disk, then linked to the final name, which fails if that name
exists: a version, once there, is never replaced, even by a writer racing this one. A resent
identical file is a no-op; one whose bytes differ is kept beside the first as `<name>.<sha256>`.

The three parts of the path come from the feed's catalogue, so each is checked: a feed id or a
file name is one plain path component, a date is YYYY-MM-DD, and neither the directories
nor the originals may be symbolic links.

The digest of each first version is recorded at `<dir>/.sha256/<feed>/<date>/<name>` (hex, one
line), so that a file damaged after it was kept, before anything committed its digest, is
refused rather than read as the file (the Rust engine checks it: market-ingest's landing.rs).
An alternate version carries its digest in its name.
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
    path, alternate = _paths(root, feed, date, name, digest)
    folder = path.parent
    folder.mkdir(parents=True, exist_ok=True)
    # A routine recheck should never write even a temporary copy. A previous attempt
    # might have stopped between the link and the directory sync.
    if path.exists(follow_symlinks=False) and _sha256(path) == digest:
        _fsync_dir(folder)
        if not _record_path(root, feed, date, name).exists(follow_symlinks=False):
            _record(root, feed, date, name, digest)
        return path, digest
    if alternate.exists(follow_symlinks=False):
        _verify(alternate, digest)
        _fsync_dir(folder)
        return alternate, digest
    # The record comes first: a first version is never visible without one. A keep that stops
    # before its link leaves a record the next keep of the name replaces.
    if not path.exists(follow_symlinks=False):
        _record(root, feed, date, name, digest)
    fd, tmp = tempfile.mkstemp(dir=folder, prefix=f".{name}.", suffix=".part")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
        if not _link(tmp, path) and _sha256(path) != digest:
            path = alternate
            if not _link(tmp, path):
                _verify(path, digest)
    finally:
        Path(tmp).unlink(missing_ok=True)
    _fsync_dir(folder)
    first = folder / name
    if path != first:
        # Another writer linked a first version of other bytes meanwhile, after writing its own
        # record, which the one above may have replaced: record its digest.
        actual = _sha256(first)
        record = _record_path(root, feed, date, name)
        if not record.exists(follow_symlinks=False) or record.read_text().strip() != actual:
            _record(root, feed, date, name, actual)
    return path, digest


def _record_path(root: Path, feed: str, date: str, name: str) -> Path:
    return root.absolute() / ".sha256" / feed / date / name


def _record(root: Path, feed: str, date: str, name: str, digest: str) -> None:
    """Records `digest` as that of the first version of `name`, durably, replacing any record."""
    record = _record_path(root, feed, date, name)
    folders = (record.parent.parent.parent, record.parent.parent, record.parent)
    for directory in folders:
        if directory.is_symlink():
            raise UnsafePath(f"{directory}: refusing a symbolic link")
    record.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(dir=record.parent, prefix=f".{name}.", suffix=".part")
    try:
        with os.fdopen(fd, "w") as f:
            f.write(digest + "\n")
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, record)
    finally:
        Path(tmp).unlink(missing_ok=True)
    for directory in (*reversed(folders), root.absolute()):
        _fsync_dir(directory)


def locate(root: Path, feed: str, day: str, name: str, digest: str) -> Path:
    """Find a recorded digest even if another version landed first or failed to load."""
    path, alternate = _paths(root, feed, day, name, digest)
    if alternate.exists(follow_symlinks=False):
        path = alternate
    _verify(path, digest)
    return path


def _verify(path: Path, digest: str) -> None:
    if _sha256(path) != digest:
        raise OSError(f"{path}: existing file does not match its digest")


def _paths(root: Path, feed: str, date: str, name: str, digest: str) -> tuple[Path, Path]:
    for label, part in (("feed", feed), ("file name", name)):
        if not COMPONENT.fullmatch(part) or ".." in part:
            raise UnsafePath(f"{label} {part!r} is not a plain file name")
    if not re.fullmatch("[0-9a-f]{64}", digest):
        raise ValueError(f"{name}: invalid SHA-256")
    try:
        if Date.fromisoformat(date).isoformat() != date:
            raise ValueError
    except ValueError:
        raise UnsafePath(f"date {date!r} is not YYYY-MM-DD") from None
    root = root.absolute()
    folder = root / feed / date
    for directory in (root, root / feed, folder):
        if directory.is_symlink():
            raise UnsafePath(f"{directory}: refusing a symbolic link")
    path, alternate = folder / name, folder / f"{name}.{digest}"
    for candidate in (path, alternate):
        if candidate.is_symlink():
            raise OSError(f"{candidate}: refusing a symbolic link")
    return path, alternate


def _link(source: str, target: Path) -> bool:
    """Gives `source` the name `target` unless that name exists. True if it did."""
    try:
        os.link(source, target)
        return True
    except FileExistsError:
        return False


def _sha256(path: Path) -> str:
    h = hashlib.sha256()
    # A link can appear after validation, including when another writer wins _link.
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW), "rb") as f:
        for block in iter(lambda: f.read(1 << 20), b""):
            h.update(block)
    return h.hexdigest()


def _fsync_dir(folder: Path) -> None:
    fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
