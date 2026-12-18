"""The original bytes of every file taken in, kept on disk before anything is parsed.

A file lands at `<dir>/<feed>/<date>/<name>`: written to a temporary file in the same directory,
flushed to disk, then renamed, so a reader never sees half a file. A resent identical file is a
no-op; one whose bytes differ is kept beside the first as `<name>.<sha256>`.
"""

import hashlib
import os
import tempfile
from pathlib import Path


def keep(root: Path, feed: str, date: str, name: str, content: bytes) -> tuple[Path, str]:
    """Keeps `content` durably; returns where it is and its SHA-256 (hex)."""
    digest = hashlib.sha256(content).hexdigest()
    folder = root / feed / date
    folder.mkdir(parents=True, exist_ok=True)
    path = folder / name
    if path.exists():
        if _sha256(path) == digest:
            return path, digest
        path = folder / f"{name}.{digest}"
        if path.exists():
            return path, digest
    fd, tmp = tempfile.mkstemp(dir=folder, prefix=f".{name}.", suffix=".part")
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(content)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise
    _fsync_dir(folder)
    return path, digest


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
