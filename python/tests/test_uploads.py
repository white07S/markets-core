import hashlib
import sys
import threading
from base64 import b64encode
from datetime import date
from unittest.mock import MagicMock, Mock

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
            return AWSResponse(request.url, 503 if len(calls) == 1 else 200, {}, raw)
        assert request.headers["x-amz-checksum-mode"] == b"ENABLED"
        headers = {"x-amz-checksum-sha256": CHECKSUM, "content-length": str(len(CONTENT))}
        return AWSResponse(request.url, 200, headers, raw)

    bucket.client.meta.events.register("before-send.s3", respond)
    bucket.upload(KEY, path, digest, len(CONTENT))
    assert calls == ["PUT", "PUT", "HEAD"]
    assert len(sleeps) == 1 and sleeps[0] >= 0
    assert path.read_bytes() == CONTENT


@pytest.mark.parametrize("checksum, size", [(None, len(CONTENT)), ("wrong", len(CONTENT)), (CHECKSUM, 0)])
def test_a_successful_put_is_insufficient_without_a_matching_head(bucket, tmp_path, checksum, size):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    head = {"ContentLength": size}
    if checksum:
        head["ChecksumSHA256"] = checksum
    with Stubber(bucket.client) as stub:
        stub.add_response("put_object", {})
        stub.add_response("head_object", head)
        with pytest.raises(OSError, match="SHA-256 or size"):
            bucket.upload(KEY, path, digest, len(CONTENT))
        stub.assert_no_pending_responses()
    assert path.read_bytes() == CONTENT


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


def database(*rows):
    conn = MagicMock()
    cursor = conn.cursor.return_value.__enter__.return_value
    cursor.execute.return_value.fetchall.side_effect = [rows, []]
    return conn


def test_corrupt_local_bytes_are_never_sent(tmp_path, bucket):
    path, digest = originals.keep(tmp_path, "lse-pre", str(DAY), NAME, CONTENT)
    path.write_bytes(b"damaged")
    conn = database(uploads.Record("files", "lse-pre", NAME, DAY, digest, len(CONTENT), False, None))
    with Stubber(bucket.client):
        uploads.upload_pending(conn, tmp_path, bucket, threading.Event())
    conn.execute.assert_not_called()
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
    conn.execute.assert_not_called()


def test_check_requires_s3(monkeypatch, capsys):
    monkeypatch.setattr(sys, "argv", ["originals-check", str(DAY)])
    monkeypatch.setattr(uploads.logs, "setup", lambda _: None)
    monkeypatch.setattr(uploads, "load_or_exit", lambda: load(ROOT / "examples/minimal.toml", {}))
    with pytest.raises(SystemExit) as error:
        uploads.main()
    assert error.value.code == 2 and "[s3]" in capsys.readouterr().err
