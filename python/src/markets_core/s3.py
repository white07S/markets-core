"""One immutable S3 object per file. Verify even a previously accepted PUT by HEAD."""

import hashlib
from base64 import b64decode, b64encode
from binascii import Error as Base64Error
from datetime import datetime, timedelta
from pathlib import Path

from botocore.config import Config
from botocore.exceptions import ClientError
from botocore.session import get_session

from markets_core.settings import S3Settings

# How much older than the first PUT an object without x-amz-meta-sha256 must be to count as
# written before it. The store stamps Last-Modified and the database stamps put_at, each by its
# own clock; the margin keeps clock skew from passing our own PUT off as an older object.
CLOCK_MARGIN = timedelta(hours=1)


class Bucket:
    def __init__(self, settings: S3Settings):
        self.name = settings.bucket
        self.client = get_session().create_client(
            "s3",
            endpoint_url=settings.endpoint,
            region_name=settings.region,
            aws_access_key_id=settings.access_key_id,
            aws_secret_access_key=settings.secret_access_key,
            config=Config(
                signature_version="s3v4",
                s3={"addressing_style": "path"},
                # Standard mode backs off exponentially with jitter on transient failures.
                retries={"mode": "standard", "total_max_attempts": 4},
            ),
        )

    def upload(self, key: str, path: Path, digest: str, size: int, *, put_at: datetime) -> str:
        """`put_at`: when the first PUT of this object was recorded, before any was sent."""
        md5 = local_md5(path, digest)
        with path.open("rb") as body:
            try:
                self.client.put_object(
                    Bucket=self.name,
                    Key=key,
                    Body=body,
                    ChecksumSHA256=b64encode(bytes.fromhex(digest)).decode(),
                    # Every store checks Content-MD5, so bytes changed since hashing are refused.
                    ContentMD5=b64encode(bytes.fromhex(md5)).decode(),
                    Metadata={"sha256": digest},
                    IfNoneMatch="*",
                )
            except ClientError as error:
                # The previous PUT may have succeeded before its response or the DB update was lost.
                if error.response["ResponseMetadata"]["HTTPStatusCode"] != 412:
                    raise
                # An object that predates our writes may predate x-amz-meta-sha256 too. Only its
                # age shows that: whatever try or round of ours got the 412, another uploader's
                # PUT, sent after put_at was claimed, may have overtaken it.
                return self.verify(key, digest, size, md5, legacy=False, written_before=put_at)
        return self.verify(key, digest, size, md5, legacy=False)

    def verify(
        self,
        key: str,
        digest: str,
        size: int,
        md5: str,
        *,
        legacy: bool,
        written_before: datetime | None = None,
        version_id: str | None = None,
    ) -> str:
        """Return the verified SHA-256. Without the store's SHA-256, trust the ETag of a
        single-part PUT, which is the MD5 of its bytes; `md5` was computed from the same
        local bytes as `digest`. Only an object which may predate `x-amz-meta-sha256` may lack
        that metadata then: any object when `legacy` (a read-only check, which cannot know),
        or one whose Last-Modified is more than CLOCK_MARGIN before `written_before`."""
        head = self.client.head_object(
            Bucket=self.name, Key=key, ChecksumMode="ENABLED", **_version(version_id)
        )
        if head.get("ContentLength") != size:
            raise OSError(f"{key}: S3 size missing or different")
        # Metadata names are case-insensitive, and botocore keeps the case the store returns.
        stated = {value for name, value in head.get("Metadata", {}).items() if name.lower() == "sha256"}
        if stated - {digest}:
            raise OSError(f"{key}: S3 metadata SHA-256 different")
        if "ChecksumSHA256" in head:
            try:
                remote = b64decode(head["ChecksumSHA256"], validate=True).hex()
            except Base64Error as error:
                raise OSError(f"{key}: invalid S3 SHA-256") from error
            if remote != digest:
                raise OSError(f"{key}: S3 SHA-256 different")
        elif head.get("ETag", "").strip('"').lower() != md5:
            raise OSError(f"{key}: no S3 SHA-256 and the ETag is not the MD5")
        elif not stated and not (legacy or _older(head.get("LastModified"), written_before)):
            raise OSError(f"{key}: no S3 SHA-256 and no x-amz-meta-sha256 after a PUT")
        return digest

    def keys_under(self, prefix: str) -> set[str]:
        pages = self.client.get_paginator("list_objects_v2")
        return {
            obj["Key"]
            for page in pages.paginate(Bucket=self.name, Prefix=prefix)
            for obj in page.get("Contents", [])
        }

    def retention(self, key: str, version_id: str) -> tuple[str | None, datetime | None]:
        """The Object Lock mode of one version of the object, and when its retention ends."""
        head = self.client.head_object(Bucket=self.name, Key=key, VersionId=version_id)
        return head.get("ObjectLockMode"), head.get("ObjectLockRetainUntilDate")

    def protect(
        self,
        key: str,
        digest: str,
        size: int,
        md5: str,
        mode: str,
        until: datetime,
        version_id: str | None = None,
    ) -> tuple[str, str, datetime]:
        """Put one version of the object (`version_id`, else the current one), verified as `digest`,
        under Object Lock retention until `until` at least, in `mode` (a version already under
        compliance stays so; a retention is never shortened). Returns that version's id, mode and
        end of retention, as S3 states them for that very version after the change. The bucket
        must have versioning and Object Lock enabled."""
        version = version_id or self.client.head_object(Bucket=self.name, Key=key).get("VersionId")
        if not version or version == "null":
            raise OSError(f"{key}: the bucket keeps no versions; enable versioning and Object Lock")
        self.verify(key, digest, size, md5, legacy=False, version_id=version)
        current_mode, current_until = self.retention(key, version)
        wanted = "COMPLIANCE" if "COMPLIANCE" in (mode.upper(), current_mode) else "GOVERNANCE"
        if current_until is None or current_until < until or current_mode != wanted:
            self.client.put_object_retention(
                Bucket=self.name,
                Key=key,
                VersionId=version,
                Retention={"Mode": wanted, "RetainUntilDate": max(until, current_until or until)},
            )
        mode_now, until_now = self.retention(key, version)
        if mode_now != wanted or until_now is None or until_now < until:
            raise OSError(f"{key}: version {version} is not under {wanted} retention until {until}")
        return version, mode_now, until_now

    def download(self, key: str, path: Path, version_id: str | None = None) -> None:
        """Write the object's bytes (of one version, if given) to `path`, a chunk at a time."""
        body = self.client.get_object(Bucket=self.name, Key=key, **_version(version_id))["Body"]
        with path.open("wb") as out:
            while chunk := body.read(1 << 20):
                out.write(chunk)

    def read(self, key: str) -> bytes:
        return self.client.get_object(Bucket=self.name, Key=key)["Body"].read()

    def keys(self, day: str) -> set[str]:
        """Include feeds no longer collected, without listing every day of their history."""
        pages = self.client.get_paginator("list_objects_v2")
        keys = set()
        for page in pages.paginate(Bucket=self.name, Prefix="originals/", Delimiter="/"):
            for feed in page.get("CommonPrefixes", []):
                prefix = f"{feed['Prefix']}{day}/"
                for batch in pages.paginate(Bucket=self.name, Prefix=prefix):
                    keys.update(obj["Key"] for obj in batch.get("Contents", []))
        return keys


def _version(version_id: str | None) -> dict[str, str]:
    return {"VersionId": version_id} if version_id else {}


def _older(modified: datetime | None, than: datetime | None) -> bool:
    return modified is not None and than is not None and modified < than - CLOCK_MARGIN


def file_digests(path: Path) -> tuple[str, str]:
    """The SHA-256 and the MD5 of a file, read once."""
    sha256, md5 = hashlib.sha256(), hashlib.md5()
    with path.open("rb") as file:
        while chunk := file.read(1 << 20):
            sha256.update(chunk)
            md5.update(chunk)
    return sha256.hexdigest(), md5.hexdigest()


def local_md5(path: Path, digest: str) -> str:
    """Read the file once, refuse it unless its SHA-256 is `digest`, and return its MD5."""
    sha256, md5 = file_digests(path)
    if sha256 != digest:
        raise OSError(f"{path}: local SHA-256 differs from database")
    return md5
