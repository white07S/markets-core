"""The DMD site's API: the catalogue of files, and a file's bytes.

The site's data comes from `https://dmd.lseg.com/api/web`:
  GET /files                       every file of the last two days, per market title
  GET /download?fileName=<key>     a short-lived signed link to one file
"""

import gzip
import re
import threading
import time
from dataclasses import dataclass

import httpx

from markets_core.feeds import Feed

API = "https://dmd.lseg.com/api/web"
CATALOGUE_TTL = 60  # seconds; new files appear once a minute


@dataclass(frozen=True)
class FileRef:
    name: str
    key: str
    date: str
    time: str | None  # "HH:MM" UTC of a minute file; None for a daily archive

    @property
    def archive(self) -> bool:
        return self.name.endswith(".gz")


class Client:
    def __init__(self, http: httpx.Client):
        self.http = http
        self._catalogue: dict[str, list[FileRef]] = {}
        self._fetched_at = 0.0
        self._lock = threading.Lock()

    def catalogue(self) -> dict[str, list[FileRef]]:
        with self._lock:
            if time.time() - self._fetched_at > CATALOGUE_TTL or not self._catalogue:
                body = self.http.get(f"{API}/files").raise_for_status().json()
                details = body["result"]["initialPayloadResponse"]["fileDetails"]
                self._catalogue = {title: [_ref(f) for f in files] for title, files in details.items()}
                self._fetched_at = time.time()
            return self._catalogue

    def files(self, feed: Feed) -> list[FileRef]:
        """The feed's files in the catalogue, newest first."""
        refs = self.catalogue().get(feed.title, [])
        return sorted(refs, key=lambda r: (r.date, r.time or ""), reverse=True)

    def content(self, ref: FileRef) -> bytes:
        """The file's bytes exactly as published (an archive stays compressed)."""
        link = self.http.get(f"{API}/download", params={"fileName": ref.key.replace("%3D", "=")})
        url = link.raise_for_status().json()["result"]["preSignedUrl"]
        return self.http.get(url).raise_for_status().content


def text(ref: FileRef, content: bytes) -> str:
    """A file's bytes as text: decompressed when it is an archive, without a byte-order mark."""
    return (gzip.decompress(content) if ref.archive else content).decode("utf-8-sig")


def http_client(user_agent: str) -> httpx.Client:
    return httpx.Client(headers={"User-Agent": user_agent}, timeout=120, follow_redirects=True)


def _ref(f: dict) -> FileRef:
    m = re.search(r"T(\d{2})_(\d{2})\.csv", f["fileName"])
    return FileRef(f["fileName"], f["fileKey"], f["fileDate"], f"{m[1]}:{m[2]}" if m else None)
