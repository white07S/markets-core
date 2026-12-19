"""A stand-in for the DMD site, for the Compose smoke test: it serves the made-up minute files
in `feed/` through the same API the collector uses (collector.dmd_url):

  GET /api/web/files                      the catalogue, every file under its market title
  GET /api/web/download?fileName=<key>    a link to the file, as the site's signed links are
  GET /blob/<name>                        the file's bytes
  POST /v3/mapping                        OpenFIGI's mapping API (names.openfigi_url): every ISIN
                                          is an equity named "EXAMPLE <isin>"

Each file is published under today's UTC date (in its name and its rows), so the explorer shows
it as today's. Standard library only: it runs in the markets-core image.
"""

import json
import re
import sys
from datetime import UTC, datetime
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

FILES = Path(__file__).parent / "feed"
FIXTURE_DAY = "2026-01-05"  # the date the files in feed/ are written for
TITLES = {"XLON-pre": "LSE Pre-Trade Documents", "XLON-post": "LSE Post-Trade Documents"}


def published() -> dict[str, bytes]:
    """Every file under the name and with the rows it has today."""
    today = datetime.now(UTC).date().isoformat()
    return {
        p.name.replace(FIXTURE_DAY, today): p.read_text().replace(FIXTURE_DAY, today).encode()
        for p in sorted(FILES.glob("*.csv"))
    }


def catalogue(names) -> dict:
    details: dict[str, list[dict]] = {}
    for name in names:
        prefix, day = re.match(r"^([A-Z]{4}-(?:pre|post))-(\d{4}-\d{2}-\d{2})T", name).groups()
        details.setdefault(TITLES[prefix], []).append({"fileName": name, "fileKey": name, "fileDate": day})
    return {"result": {"initialPayloadResponse": {"fileDetails": details}}}


class Handler(BaseHTTPRequestHandler):
    def do_GET(self) -> None:
        url = urlsplit(self.path)
        files = published()
        if url.path == "/api/web/files":
            self.send(200, json.dumps(catalogue(files)).encode(), "application/json")
        elif url.path == "/api/web/download":
            name = parse_qs(url.query).get("fileName", [""])[0]
            if name not in files:
                return self.send(404, b"no such file\n", "text/plain")
            link = f"http://{self.headers['Host']}/blob/{name}"
            self.send(200, json.dumps({"result": {"preSignedUrl": link}}).encode(), "application/json")
        elif url.path.startswith("/blob/") and url.path.removeprefix("/blob/") in files:
            self.send(200, files[url.path.removeprefix("/blob/")], "text/csv")
        else:
            self.send(404, b"not found\n", "text/plain")

    def do_POST(self) -> None:
        if urlsplit(self.path).path != "/v3/mapping":
            return self.send(404, b"not found\n", "text/plain")
        jobs = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))))
        answers = [
            {"data": [{"name": f"EXAMPLE {job['idValue']}", "marketSector": "Equity", "securityType2": "Common Stock"}]}
            for job in jobs
        ]
        self.send(200, json.dumps(answers).encode(), "application/json")

    def send(self, status: int, body: bytes, kind: str) -> None:
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8080
    ThreadingHTTPServer(("0.0.0.0", port), Handler).serve_forever()
