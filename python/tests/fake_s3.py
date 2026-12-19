"""An S3-compatible store on 127.0.0.1 for the tests, enough for botocore's PUT, HEAD and GET and
for DuckDB's reads (HEAD, ranged GET). Like a store that keeps no additional checksums, HEAD
returns no x-amz-checksum-sha256: the ETag is the MD5 of a single PUT's bytes.

Path-style requests only (`/<bucket>/<key>`); signatures are not checked. Tests can make the
next requests fail, and act after a PUT or a HEAD.

Versions: every PUT makes a version with an id (`x-amz-version-id`); HEAD, GET and
PutObjectRetention take `?versionId=`; the key alone means the current version. Tests that
replace `Store.objects[key]` replace the current version only.

Object Lock: PutObjectRetention (`PUT ?retention`) is taken when the bucket has Object Lock
enabled (`Store.object_lock`), never shortening a retention nor turning compliance into
governance; HEAD and GET state it. `Store.delete` with a version refuses one under retention;
without one it hides the current version, as a delete marker does.
"""

import hashlib
import threading
import time
import uuid
from base64 import b64decode
from collections.abc import Callable
from dataclasses import dataclass, field
from datetime import UTC, datetime
from email.utils import formatdate
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit
from xml.etree import ElementTree
from xml.sax.saxutils import escape


@dataclass
class Object:
    body: bytes
    metadata: dict[str, str]
    etag: str = ""
    modified: float = 0.0
    # Object Lock: the mode and the end of the retention, as the PUT ?retention gave them.
    lock_mode: str | None = None
    retain_until: datetime | None = None
    version_id: str = ""

    def __post_init__(self):
        self.etag = self.etag or hashlib.md5(self.body).hexdigest()
        self.version_id = self.version_id or uuid.uuid4().hex


@dataclass
class Failure:
    method: str
    key_part: str
    times: int
    status: int = 503


@dataclass
class Store:
    objects: dict[str, Object] = field(default_factory=dict)
    # Every version PUT, by version id, with its key.
    versions: dict[str, tuple[str, Object]] = field(default_factory=dict)
    failures: list[Failure] = field(default_factory=list)
    requests: list[tuple[str, str]] = field(default_factory=list)
    # Called with the key after every PUT the store accepts, and after every HEAD answered.
    after_put: Callable[[str], None] | None = None
    after_head: Callable[[str], None] | None = None
    # Whether the bucket was created with Object Lock enabled.
    object_lock: bool = True
    lock: threading.Lock = field(default_factory=threading.Lock)

    def fail(self, method: str, key_part: str, times: int, status: int = 503) -> None:
        """The next `times` requests of `method` on a key containing `key_part` get `status`."""
        with self.lock:
            self.failures.append(Failure(method, key_part, times, status))

    def delete(self, key: str, version_id: str | None = None) -> bool:
        """DeleteObject: with a version, refused (False) while that version is retained; without,
        the current version is hidden (a delete marker) and the versions stay."""
        with self.lock:
            if version_id is None:
                self.objects.pop(key, None)
                return True
            obj = self.get(key, version_id)
            if obj is not None and obj.retain_until is not None and obj.retain_until > datetime.now(UTC):
                return False
            self.versions.pop(version_id, None)
            if self.objects.get(key) is obj:
                del self.objects[key]
            return True

    def get(self, key: str, version_id: str | None) -> Object | None:
        """The version `version_id` of `key`, or its current version."""
        if version_id is None:
            return self.objects.get(key)
        found = self.versions.get(version_id)
        return found[1] if found is not None and found[0] == key else None

    def _failure(self, method: str, key: str) -> int | None:
        with self.lock:
            for f in self.failures:
                if f.method == method and f.key_part in key and f.times > 0:
                    f.times -= 1
                    return f.status
        return None


def _error(handler: BaseHTTPRequestHandler, status: int, code: str) -> None:
    body = b"" if handler.command == "HEAD" else f"<Error><Code>{code}</Code></Error>".encode()
    handler.send_response(status)
    handler.send_header("Content-Type", "application/xml")
    handler.send_header("Content-Length", str(len(body)))
    handler.end_headers()
    handler.wfile.write(body)


def handler_for(store: Store, bucket: str):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def _key(self) -> str | None:
            path = unquote(urlsplit(self.path).path)
            prefix = f"/{bucket}/"
            return path[len(prefix) :] if path.startswith(prefix) else None

        def _start(self) -> str | None:
            key = self._key()
            if key is None:
                _error(self, 404, "NoSuchBucket")
                return None
            store.requests.append((self.command, key))
            status = store._failure(self.command, key)
            if status is not None:
                length = int(self.headers.get("Content-Length") or 0)
                self.rfile.read(length)
                _error(self, status, "SlowDown" if status == 503 else "InternalError")
                return None
            return key

        def do_PUT(self):
            key = self._start()
            if key is None:
                return
            if "aws-chunked" in self.headers.get("Content-Encoding", ""):
                _error(self, 400, "NotImplemented")
                return
            body = self.rfile.read(int(self.headers["Content-Length"]))
            md5 = self.headers.get("Content-MD5")
            if md5 and b64decode(md5) != hashlib.md5(body).digest():
                _error(self, 400, "BadDigest")
                return
            if "retention" in parse_qs(urlsplit(self.path).query, keep_blank_values=True):
                self._retain(key, body)
                return
            metadata = {
                name[len("x-amz-meta-") :]: value
                for name, value in self.headers.items()
                if name.lower().startswith("x-amz-meta-")
            }
            with store.lock:
                if self.headers.get("If-None-Match") == "*" and key in store.objects:
                    _error(self, 412, "PreconditionFailed")
                    return
                obj = Object(body, metadata, modified=time.time())
                store.objects[key] = obj
                store.versions[obj.version_id] = (key, obj)
            if store.after_put:
                store.after_put(key)
            self.send_response(200)
            self.send_header("ETag", f'"{obj.etag}"')
            self.send_header("x-amz-version-id", obj.version_id)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def _retain(self, key: str, body: bytes) -> None:
            if not store.object_lock:
                _error(self, 400, "InvalidRequest")
                return
            tree = ElementTree.fromstring(body)
            ns = tree.tag[: tree.tag.index("}") + 1] if tree.tag.startswith("{") else ""
            mode = tree.findtext(f"{ns}Mode")
            until = datetime.fromisoformat(tree.findtext(f"{ns}RetainUntilDate"))
            with store.lock:
                obj = store.get(key, self._version())
                if obj is None:
                    _error(self, 404, "NoSuchKey")
                    return
                weaker = obj.lock_mode == "COMPLIANCE" and mode != "COMPLIANCE"
                if obj.retain_until is not None and (until < obj.retain_until or weaker):
                    _error(self, 403, "AccessDenied")
                    return
                obj.lock_mode, obj.retain_until = mode, until
            self.send_response(200)
            self.send_header("Content-Length", "0")
            self.end_headers()

        def _version(self) -> str | None:
            return parse_qs(urlsplit(self.path).query).get("versionId", [None])[0]

        def _object(self) -> tuple[str, Object] | None:
            key = self._start()
            if key is None:
                return None
            obj = store.get(key, self._version())
            if obj is None:
                _error(self, 404, "NoSuchKey")
                return None
            return key, obj

        def _headers(self, obj: Object, length: int) -> None:
            self.send_header("Content-Length", str(length))
            self.send_header("ETag", f'"{obj.etag}"')
            self.send_header("x-amz-version-id", obj.version_id)
            self.send_header("Last-Modified", formatdate(obj.modified, usegmt=True))
            self.send_header("Accept-Ranges", "bytes")
            for name, value in obj.metadata.items():
                self.send_header(f"x-amz-meta-{name}", value)
            if obj.retain_until is not None:
                self.send_header("x-amz-object-lock-mode", obj.lock_mode)
                until = obj.retain_until.astimezone(UTC).strftime("%Y-%m-%dT%H:%M:%S.%fZ")
                self.send_header("x-amz-object-lock-retain-until-date", until)

        def do_HEAD(self):
            found = self._object()
            if found is None:
                return
            _, obj = found
            self.send_response(200)
            self._headers(obj, len(obj.body))
            self.end_headers()
            if store.after_head:
                store.after_head(found[0])

        def _list(self) -> None:
            """ListObjectsV2 under a prefix, in one page."""
            query = parse_qs(urlsplit(self.path).query)
            prefix = query.get("prefix", [""])[0]
            with store.lock:
                keys = sorted(k for k in store.objects if k.startswith(prefix))
            contents = "".join(
                f"<Contents><Key>{escape(k)}</Key><Size>{len(store.objects[k].body)}</Size></Contents>"
                for k in keys
            )
            body = (
                '<?xml version="1.0" encoding="UTF-8"?><ListBucketResult>'
                f"<Name>{bucket}</Name><Prefix>{escape(prefix)}</Prefix><KeyCount>{len(keys)}</KeyCount>"
                f"<MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
            ).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/xml")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if unquote(urlsplit(self.path).path).rstrip("/") == f"/{bucket}":
                self._list()
                return
            found = self._object()
            if found is None:
                return
            _, obj = found
            body, status = obj.body, 200
            ranged = self.headers.get("Range")
            if ranged and ranged.startswith("bytes="):
                start, _, end = ranged[len("bytes=") :].partition("-")
                first, last = int(start), min(int(end) if end else len(body) - 1, len(body) - 1)
                body, status = body[first : last + 1], 206
            self.send_response(status)
            self._headers(obj, len(body))
            if status == 206:
                self.send_header("Content-Range", f"bytes {first}-{last}/{len(obj.body)}")
            self.end_headers()
            self.wfile.write(body)

    return Handler


class FakeS3:
    """Serves `bucket` on 127.0.0.1 at a free port until `close()`."""

    def __init__(self, bucket: str):
        self.store = Store()
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), handler_for(self.store, bucket))
        self.server.daemon_threads = True
        self.endpoint = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()
