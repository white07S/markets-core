"""The DMD site's API: the catalogue of files, and a file's bytes.

The site's data comes from its API (`https://dmd.lseg.com/api/web`, collector.dmd_url):
  GET /files                       every file of the last two days, per market title
  GET /download?fileName=<key>     a short-lived signed link to one file
"""

import gzip
import re
from dataclasses import dataclass
from datetime import date

import httpx

from markets_core.feeds import Feed

_DAILY_ARCHIVE = re.compile(r"[A-Z]{4}-(?:pre|post)-([0-9]{4}-[0-9]{2}-[0-9]{2})\.csv\.gz")


class DownloadError(Exception):
    """A file could not be fetched whole. Its message never holds a URL's query string, which
    for a signed link is a credential."""


@dataclass(frozen=True)
class FileRef:
    name: str
    key: str
    date: str
    time: str | None  # "HH:MM" UTC of a minute file; None for a daily archive

    @property
    def archive(self) -> bool:
        return self.name.endswith(".gz")

    @property
    def daily_archive(self) -> bool:
        """A feed's archive of one day, `<MIC>-<pre|post>-<YYYY-MM-DD>.csv.gz`, its minute files
        again. Any other compressed name is not one."""
        m = _DAILY_ARCHIVE.fullmatch(self.name)
        if m is None:
            return False
        try:
            date.fromisoformat(m[1])
        except ValueError:
            return False
        return True


Catalogue = dict[str, list[FileRef]]  # by market title


def files(catalogue: Catalogue, feed: Feed) -> list[FileRef]:
    """The feed's files in the catalogue, newest first."""
    refs = catalogue.get(feed.title, [])
    return sorted(refs, key=lambda r: (r.date, r.time or ""), reverse=True)


class Client:
    def __init__(self, http: httpx.Client, api: str):
        self.http = http
        self.api = api

    def catalogue(self) -> Catalogue:
        """Every file the site lists now; asked afresh on each call (once per collector round)."""
        body = self.http.get(f"{self.api}/files").raise_for_status().json()
        details = body["result"]["initialPayloadResponse"]["fileDetails"]
        return {title: [_ref(f) for f in refs] for title, refs in details.items()}

    def content(self, ref: FileRef) -> bytes:
        """The file's bytes exactly as published (an archive stays compressed). Raises
        DownloadError for a failed request, an empty body or one shorter than announced."""
        try:
            link = self.http.get(f"{self.api}/download", params={"fileName": ref.key.replace("%3D", "=")})
            url = link.raise_for_status().json()["result"]["preSignedUrl"]
            response = self.http.get(url).raise_for_status()
        except httpx.HTTPError as e:
            # `from None`: the original exception's text and traceback name the signed URL.
            raise DownloadError(f"{ref.name}: {_describe(e)}") from None
        body = response.content
        if not body:
            raise DownloadError(f"{ref.name}: empty body")
        # Content-Length counts the bytes on the wire; compare only when they are the body's own.
        announced = response.headers.get("Content-Length", "")
        encoded = response.headers.get("Content-Encoding", "identity") != "identity"
        if announced.isdigit() and not encoded and int(announced) != len(body):
            raise DownloadError(f"{ref.name}: {len(body)} bytes of {announced} announced")
        return body


def text(ref: FileRef, content: bytes) -> str:
    """A file's bytes as text: decompressed when it is an archive, without a byte-order mark."""
    return (gzip.decompress(content) if ref.archive else content).decode("utf-8-sig")


def http_client(user_agent: str) -> httpx.Client:
    return httpx.Client(headers={"User-Agent": user_agent}, timeout=120, follow_redirects=True)


def _describe(e: httpx.HTTPError) -> str:
    """The error's kind, status and URL without its query string."""
    try:
        url = e.request.url.copy_with(query=None, fragment=None)
    except RuntimeError:  # no request attached
        url = "?"
    status = f" {e.response.status_code}" if isinstance(e, httpx.HTTPStatusError) else ""
    return f"{type(e).__name__}{status} from {url}"


def _ref(f: dict) -> FileRef:
    m = re.search(r"T(\d{2})_(\d{2})\.csv", f["fileName"])
    return FileRef(f["fileName"], f["fileKey"], f["fileDate"], f"{m[1]}:{m[2]}" if m else None)
