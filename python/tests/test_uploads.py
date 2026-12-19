import hashlib
import re
import sys
import threading
from base64 import b64encode
from dataclasses import replace
from datetime import UTC, date, datetime, timedelta
from email.utils import format_datetime
from unittest.mock import Mock

import pytest
from botocore.awsrequest import AWSResponse
from botocore.stub import Stubber

from markets_core import originals, uploads
from markets_core.s3 import Bucket
from markets_core.settings import ROOT, S3Settings, load

DAY = date(2026, 1, 5)
NAME = "XLON-pre-2026-01-05T10_00.csv"
KEY = f"originals/lse-pre/{DAY}/{NAME}"
CONTENT = b"original\r\n"
SHA = hashlib.sha256(CONTENT)
CHECKSUM = b64encode(SHA.digest()).decode()
# When the database recorded the first PUT, and when an object from before the metadata was written.
PUT_AT = datetime(2026, 1, 6, 12, tzinfo=UTC)
LEGACY = PUT_AT - timedelta(days=2)


@pytest.fixture
def bucket():
    return Bucket(S3Settings("example-originals", "https://storage.example.com", "us-east-1", "id", "secret"))


def test_signed_put_rewinds_and_backs_off_before_verifying_head(bucket, tmp_path, monkeypatch):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    sleeps = []
    monkeypatch.setattr("time.sleep", sleeps.append)
    calls = []

    def respond(request, **kwargs):
        calls.append(request.method)
        assert request.url == f"https://storage.example.com/example-originals/{KEY}"
        assert b"Credential=id/" in request.headers["Authorization"]
        raw = Mock()
        raw.stream.return_value = []
        if request.method == "PUT":
            assert request.body.read() == CONTENT
            assert request.headers["If-None-Match"] == b"*"
            assert request.headers["x-amz-checksum-sha256"] == CHECKSUM.encode()
            assert request.headers["Content-MD5"] == b64encode(hashlib.md5(CONTENT).digest())
            assert request.headers["x-amz-meta-sha256"] == SHA.hexdigest().encode()
            return AWSResponse(request.url, 503 if len(calls) == 1 else 200, {}, raw)
        assert request.headers["x-amz-checksum-mode"] == b"ENABLED"
        headers = {"x-amz-checksum-sha256": CHECKSUM, "content-length": str(len(CONTENT))}
        return AWSResponse(request.url, 200, headers, raw)

    bucket.client.meta.events.register("before-send.s3", respond)
    bucket.upload(KEY, path, digest, len(CONTENT), put_at=PUT_AT)
    assert calls == ["PUT", "PUT", "HEAD"]
    assert len(sleeps) == 1 and sleeps[0] >= 0
    assert path.read_bytes() == CONTENT


MD5 = hashlib.md5(CONTENT).hexdigest()


@pytest.mark.parametrize(
    "head, error",
    [
        ({"ContentLength": len(CONTENT)}, "ETag is not the MD5"),
        ({"ContentLength": len(CONTENT), "ChecksumSHA256": "wrong"}, "invalid S3 SHA-256"),
        (
            {"ContentLength": len(CONTENT), "ChecksumSHA256": b64encode(bytes(32)).decode()},
            "S3 SHA-256 different",
        ),
        ({"ContentLength": 0, "ChecksumSHA256": CHECKSUM}, "size"),
        ({"ContentLength": 0, "ETag": f'"{MD5}"'}, "size"),
        ({"ContentLength": len(CONTENT), "ETag": '"0123"'}, "ETag is not the MD5"),
        ({"ContentLength": len(CONTENT), "ETag": f'"{MD5}-1"'}, "ETag is not the MD5"),
        ({"ContentLength": len(CONTENT), "ETag": f'"{MD5}"', "Metadata": {"sha256": "0" * 64}}, "metadata"),
        (
            {"ContentLength": len(CONTENT), "ChecksumSHA256": CHECKSUM, "Metadata": {"sha256": "0" * 64}},
            "metadata",
        ),
        # Our PUT succeeded, so the metadata must be there; only older objects may lack it.
        ({"ContentLength": len(CONTENT), "ETag": f'"{MD5}"'}, "no x-amz-meta-sha256"),
        # Metadata names are case-insensitive; botocore keeps the case the store returns.
        ({"ContentLength": len(CONTENT), "ETag": f'"{MD5}"', "Metadata": {"Sha256": "0" * 64}}, "metadata"),
        (
            {
                "ContentLength": len(CONTENT),
                "ETag": f'"{MD5}"',
                "Metadata": {"sha256": SHA.hexdigest(), "SHA256": "0" * 64},
            },
            "metadata",
        ),
    ],
)
def test_a_successful_put_is_insufficient_without_a_matching_head(bucket, tmp_path, head, error):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    with Stubber(bucket.client) as stub:
        stub.add_response("put_object", {})
        stub.add_response("head_object", head)
        with pytest.raises(OSError, match=error):
            bucket.upload(KEY, path, digest, len(CONTENT), put_at=PUT_AT)
        stub.assert_no_pending_responses()
    assert path.read_bytes() == CONTENT


class FakeS3:
    """An S3-compatible store behind botocore's real request path. Without `checksums` it
    keeps no additional checksums and answers HEAD with only the length, ETag and metadata."""

    def __init__(self, bucket, checksums, keeps_metadata=True, lost_responses=0, failures=0):
        self.checksums = checksums
        self.keeps_metadata = keeps_metadata
        self.lost_responses = lost_responses  # PUTs stored, then answered 503
        self.failures = failures  # PUTs answered 503 before anything is looked at
        self.objects = {}
        self.now = PUT_AT  # the store's clock, stamped on what it writes
        self.modified = {}  # Last-Modified per key; LEGACY for an object put in by a test
        self.puts = []
        bucket.client.meta.events.register("before-send.s3", self.respond)

    def respond(self, request, **kwargs):
        key = request.url.split("/example-originals/", 1)[1]
        raw = Mock()
        raw.stream.return_value = []
        if request.method == "PUT":
            self.puts.append(key)
            body = request.body.read()
            assert request.headers["Content-MD5"] == b64encode(hashlib.md5(body).digest())
            if self.failures:
                self.failures -= 1
                return AWSResponse(request.url, 503, {}, raw)
            if key in self.objects:
                return AWSResponse(request.url, 412, {}, raw)
            sha256 = request.headers["x-amz-meta-sha256"].decode()
            self.objects[key] = (body, {"sha256": sha256} if self.keeps_metadata else {})
            self.modified[key] = self.now
            if self.lost_responses:
                self.lost_responses -= 1
                return AWSResponse(request.url, 503, {}, raw)
            return AWSResponse(request.url, 200, {"etag": f'"{hashlib.md5(body).hexdigest()}"'}, raw)
        assert request.method == "HEAD"
        if key not in self.objects:
            return AWSResponse(request.url, 404, {}, raw)
        body, metadata = self.objects[key]
        headers = {
            "content-length": str(len(body)),
            "etag": f'"{hashlib.md5(body).hexdigest()}"',
            "last-modified": format_datetime(self.modified.get(key, LEGACY), usegmt=True),
        }
        headers.update({f"x-amz-meta-{name}": value for name, value in metadata.items()})
        if self.checksums:
            headers["x-amz-checksum-sha256"] = b64encode(hashlib.sha256(body).digest()).decode()
        return AWSResponse(request.url, 200, headers, raw)


@pytest.mark.parametrize("checksums", [True, False])
def test_a_verified_upload_is_recorded_once_and_never_sent_again(bucket, tmp_path, checksums):
    store = FakeS3(bucket, checksums)
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None)
    conn = database(record)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY]
    assert store.objects[KEY] == (CONTENT, {"sha256": digest})
    assert marked(conn) == [("lse-pre", NAME, digest)]
    assert recorded(conn) == [(digest, "lse-pre", NAME, digest)]
    # A lost DB update leaves it pending: the next round must not replace it and must record it.
    conn = database(replace(record, put_at=PUT_AT))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY, KEY] and store.objects[KEY][0] == CONTENT
    assert marked(conn) == [] and recorded(conn) == [(digest, "lse-pre", NAME, digest)]


def test_an_object_from_before_the_metadata_verifies_by_size_and_etag(bucket, tmp_path):
    store = FakeS3(bucket, checksums=False)
    store.objects[KEY] = (CONTENT, {})
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.objects[KEY] == (CONTENT, {})
    assert recorded(conn) == [(digest, "lse-pre", NAME, digest)]


@pytest.mark.parametrize("before", [timedelta(0), timedelta(minutes=59), -timedelta(minutes=5)])
def test_an_object_without_metadata_written_near_an_earlier_put_of_ours_is_not_recorded(
    bucket, tmp_path, before
):
    """It may be our own PUT, stamped by a store clock that runs behind the database's."""
    store = FakeS3(bucket, checksums=False)
    store.objects[KEY] = (CONTENT, {})
    store.modified[KEY] = PUT_AT - before
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None, put_at=PUT_AT)
    conn = database(record)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY] and recorded(conn) == []


def test_a_put_that_overtook_our_first_put_is_not_taken_for_an_older_object(bucket, tmp_path):
    """This uploader claimed the first PUT and paused; another read that put_at, sent its PUT
    first, and the store kept no metadata. The 412 to this uploader's first try then proves
    nothing about the object's age."""
    store = FakeS3(bucket, checksums=False)
    store.objects[KEY] = (CONTENT, {})
    store.modified[KEY] = PUT_AT
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY] and marked(conn) == [("lse-pre", NAME, digest)]
    assert recorded(conn) == []


def test_an_object_from_before_the_metadata_verifies_after_a_put_was_lost(bucket, tmp_path):
    """put_at was recorded but the PUT never reached the store (a crash, a network error), so
    the next round's PUT is not the first: the object's age shows it predates both."""
    store = FakeS3(bucket, checksums=False)
    store.objects[KEY] = (CONTENT, {})
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None, put_at=PUT_AT)
    conn = database(record)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY] and store.objects[KEY] == (CONTENT, {})
    assert marked(conn) == [] and recorded(conn) == [(digest, "lse-pre", NAME, digest)]


def test_an_object_from_before_the_metadata_verifies_after_a_retried_first_put(bucket, tmp_path, monkeypatch):
    monkeypatch.setattr("time.sleep", lambda _: None)
    store = FakeS3(bucket, checksums=False, failures=1)
    store.objects[KEY] = (CONTENT, {})
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    # botocore retried the 503; the 412 to the retry alone proves nothing, the age does.
    assert store.puts == [KEY, KEY] and store.objects[KEY] == (CONTENT, {})
    assert marked(conn) == [("lse-pre", NAME, digest)]
    assert recorded(conn) == [(digest, "lse-pre", NAME, digest)]


@pytest.mark.parametrize(
    "head",
    [
        {},  # a store that sends no Last-Modified
        {"LastModified": PUT_AT - timedelta(minutes=59)},
    ],
)
def test_an_object_without_metadata_or_a_clear_age_is_refused(bucket, head):
    head = {"ContentLength": len(CONTENT), "ETag": f'"{MD5}"', **head}
    with Stubber(bucket.client) as stub:
        stub.add_response("head_object", head)
        with pytest.raises(OSError, match="no x-amz-meta-sha256"):
            bucket.verify(KEY, SHA.hexdigest(), len(CONTENT), MD5, legacy=False, written_before=PUT_AT)


def test_a_first_put_another_uploader_claimed_or_a_load_moved_is_left_for_the_next_round(bucket, tmp_path):
    store = FakeS3(bucket, checksums=False)
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("unloaded_originals", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None)
    conn = Database([record], answer=lambda statement: None)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    (claim,) = conn.updates
    assert "put_at IS NULL" in claim[0]
    assert store.puts == [] and recorded(conn) == []


def test_a_receipt_follows_an_original_loaded_during_its_upload(bucket, tmp_path):
    store = FakeS3(bucket, checksums=False)
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("unloaded_originals", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None)
    # Gone from unloaded_originals by the time of the receipt; loaded as a correction.
    moved = {"unloaded_originals": None, "files": None, "file_versions": (1,)}
    conn = Database([record], answer=lambda s: (PUT_AT,) if "SET put_at" in s else moved[table(s)])
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY]
    expected = [(digest, "lse-pre", NAME, digest)]
    assert recorded(conn, "unloaded_originals") == recorded(conn, "files") == expected
    assert recorded(conn, "file_versions") == expected
    assert len(recorded(conn)) == 3


def test_a_put_the_store_kept_without_metadata_is_not_recorded_in_later_rounds(bucket, tmp_path):
    store = FakeS3(bucket, checksums=False, keeps_metadata=False)
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None)
    conn = database(record)
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert marked(conn) == [("lse-pre", NAME, digest)] and recorded(conn) == []
    # The next round reads put_at back, and its PUT gets 412. The object is newer than put_at
    # by the store's clock, even one running half an hour behind the database's.
    store.modified[KEY] -= timedelta(minutes=30)
    conn = database(replace(record, put_at=PUT_AT))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY, KEY] and recorded(conn) == []


def test_a_put_the_store_kept_without_metadata_is_not_recorded_after_a_retry(bucket, tmp_path, monkeypatch):
    monkeypatch.setattr("time.sleep", lambda _: None)
    store = FakeS3(bucket, checksums=False, keeps_metadata=False, lost_responses=1)
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    # botocore retried the 503, and the store answered the retry with 412.
    assert store.puts == [KEY, KEY] and recorded(conn) == []


def test_metadata_names_are_compared_without_case(bucket, tmp_path):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    head = {"ContentLength": len(CONTENT), "ETag": f'"{MD5}"', "Metadata": {"SHA256": digest}}
    with Stubber(bucket.client) as stub:
        stub.add_response("put_object", {})
        stub.add_response("head_object", head)
        assert bucket.upload(KEY, path, digest, len(CONTENT), put_at=PUT_AT) == digest


def test_a_new_upload_the_store_kept_without_metadata_is_not_recorded(bucket, tmp_path):
    store = FakeS3(bucket, checksums=False, keeps_metadata=False)
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert store.puts == [KEY] and recorded(conn) == []


@pytest.mark.parametrize("checksums", [True, False])
def test_a_different_object_under_the_key_is_refused_and_kept(bucket, tmp_path, checksums):
    store = FakeS3(bucket, checksums)
    other = b"0riginal\r\n"
    store.objects[KEY] = (other, {})
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    with pytest.raises(OSError, match="SHA-256 different|ETag is not the MD5"):
        bucket.upload(KEY, path, digest, len(CONTENT), put_at=PUT_AT)
    assert store.objects[KEY] == (other, {})


def test_local_bytes_that_no_longer_match_the_digest_are_never_sent(bucket, tmp_path):
    store = FakeS3(bucket, checksums=False)
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    path.write_bytes(CONTENT.upper())
    with pytest.raises(OSError, match="local SHA-256"):
        bucket.upload(KEY, path, digest, len(CONTENT), put_at=PUT_AT)
    assert store.puts == []


def test_check_verifies_objects_without_a_store_checksum(tmp_path, bucket):
    store = FakeS3(bucket, checksums=False)
    store.objects[KEY] = (CONTENT, {})
    _, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    record = uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), True, digest)
    bucket.keys = lambda day: {KEY}
    assert uploads.check(database(record), tmp_path, bucket, DAY) == []
    store.objects[KEY] = (CONTENT.upper(), {})
    (problem,) = uploads.check(database(record), tmp_path, bucket, DAY)
    assert problem.endswith(f"{KEY}: no S3 SHA-256 and the ETag is not the MD5")


def test_lists_all_pages_for_the_day_including_another_feed(bucket):
    other = f"originals/another/{DAY}/file"
    with Stubber(bucket.client) as stub:
        stub.add_response(
            "list_objects_v2",
            {"CommonPrefixes": [{"Prefix": "originals/lse-pre/"}, {"Prefix": "originals/another/"}]},
            {"Bucket": bucket.name, "Prefix": "originals/", "Delimiter": "/"},
        )
        params = {"Bucket": bucket.name, "Prefix": f"originals/lse-pre/{DAY}/"}
        stub.add_response("list_objects_v2", {"IsTruncated": True, "NextContinuationToken": "more"}, params)
        stub.add_response(
            "list_objects_v2",
            {"Contents": [{"Key": KEY}]},
            {**params, "ContinuationToken": "more"},
        )
        stub.add_response(
            "list_objects_v2",
            {"Contents": [{"Key": other}]},
            {"Bucket": bucket.name, "Prefix": f"originals/another/{DAY}/"},
        )
        assert bucket.keys(str(DAY)) == {KEY, other}
        stub.assert_no_pending_responses()


class Database:
    """A connection that answers the uploader's page query with `rows`, then nothing, and
    every UPDATE with `answer(statement)`: by default (PUT_AT,), a row that took the change."""

    def __init__(self, rows, answer=lambda statement: (PUT_AT,)):
        self.pages = [list(rows), []]
        self.answer = answer
        self.updates = []  # (statement, params)
        self.result = None

    def cursor(self, row_factory=None):
        return self

    def __enter__(self):
        return self

    def __exit__(self, *error):
        return False

    def execute(self, query, params=()):
        statement = str(query)
        if statement.lstrip().startswith("SELECT"):
            self.result = self.pages.pop(0)
        else:
            self.updates.append((statement, params))
            self.result = self.answer(statement)
        return self

    def fetchall(self):
        return self.result

    def fetchone(self):
        return self.result


def table(statement):
    return re.search(r"Identifier\('(\w+)'\)", statement)[1]


def statements(conn, assignment, source=None):
    return [p for s, p in conn.updates if assignment in s and source in (None, table(s))]


def marked(conn):
    return statements(conn, "SET put_at = now()")


def recorded(conn, source=None):
    return statements(conn, "SET uploaded_at = now()", source)


def database(*rows):
    """The rows for one page; marking a row's first PUT records it at PUT_AT."""
    return Database(rows)


def test_corrupt_local_bytes_are_never_sent(tmp_path, bucket):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    path.write_bytes(b"damaged")
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    with Stubber(bucket.client):
        uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    assert conn.updates == []
    assert path.read_bytes() == b"damaged"


def test_check_compares_all_three_inventories_without_writes(tmp_path, bucket):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    path.with_name("another.csv").write_bytes(b"unknown")
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    with Stubber(bucket.client) as stub:
        stub.add_response("list_objects_v2", {"CommonPrefixes": [{"Prefix": "originals/lse-pre/"}]})
        stub.add_response("list_objects_v2", {"Contents": [{"Key": KEY + ".extra"}]})
        problems = uploads.check(conn, tmp_path, bucket, DAY)
    assert any("database upload missing" in p for p in problems)
    assert any("missing in S3" in p for p in problems)
    assert any("another.csv: unmatched local" in p for p in problems)
    assert any(".extra: unmatched S3" in p for p in problems)
    assert conn.updates == []


def test_check_requires_s3(monkeypatch, capsys):
    monkeypatch.setattr(sys, "argv", ["originals-check", str(DAY)])
    monkeypatch.setattr(uploads.logs, "setup", lambda _: None)
    monkeypatch.setattr(uploads, "load_or_exit", lambda: load(ROOT / "examples/minimal.toml", {}))
    with pytest.raises(SystemExit) as error:
        uploads.main()
    assert error.value.code == 2 and "[s3]" in capsys.readouterr().err
