"""One immutable S3 object per file. Verify even a previously accepted PUT by HEAD."""

from base64 import b64decode, b64encode
from binascii import Error as Base64Error
from pathlib import Path

from botocore.config import Config
from botocore.exceptions import ClientError
from botocore.session import get_session

from markets_core.settings import S3Settings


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

    def upload(self, key: str, path: Path, digest: str, size: int) -> str:
        with path.open("rb") as body:
            try:
                self.client.put_object(
                    Bucket=self.name,
                    Key=key,
                    Body=body,
                    ChecksumSHA256=b64encode(bytes.fromhex(digest)).decode(),
                    IfNoneMatch="*",
                )
            except ClientError as error:
                # The previous PUT may have succeeded before its response or the DB update was lost.
                if error.response["ResponseMetadata"]["HTTPStatusCode"] != 412:
                    raise
        return self.verify(key, digest, size)

    def verify(self, key: str, digest: str, size: int) -> str:
        head = self.client.head_object(Bucket=self.name, Key=key, ChecksumMode="ENABLED")
        try:
            remote = b64decode(head.get("ChecksumSHA256", ""), validate=True).hex()
        except Base64Error as error:
            raise OSError(f"{key}: invalid S3 SHA-256 or size") from error
        if remote != digest or head.get("ContentLength") != size:
            raise OSError(f"{key}: S3 SHA-256 or size missing or different")
        return remote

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
