# market-originals

A second copy of every original: each file version's bytes, uploaded from the landing area to
an S3-compatible bucket and verified there
([the design](../../../docs/DESIGN.md#4-from-a-file-to-a-visible-batch), step 2).
`markets-engine` runs it when `markets.toml` has the `[s3]` section
([`market-service`](../market-service/README.md)).

```text
pending (market_store::originals) ─▶ read from the landing area, checked against the SHA-256
  ─▶ claim the first PUT ─▶ PUT if absent ─▶ HEAD ─▶ verify ─▶ record as uploaded
```

## What it does

`upload_pending(client, landing, bucket, now, stop)` goes once through every file version whose
upload is not recorded (store migration 13, `market_store::originals`), a page of 100 at a
time, holding no transaction across a request to the bucket. For each:

1. **Read.** Its bytes are read from the landing area at the day the ledger recorded
   (`Landing::version`: the alternate `<name>.<sha256>` if there is one, else `<name>`) and
   checked against the version's SHA-256. A version committed before the store recorded days
   is looked for under each day of its feed that holds its name (`Landing::days_with`); the
   day that holds its bytes is recorded.
2. **Claim.** The first PUT is claimed in the store (`put_ns`, the caller's clock) before any
   is sent, so every object a PUT of ours writes is newer than the claim. When another
   uploader claimed it meanwhile, it is left to a later round, which reads that claim.
3. **PUT**, only if no object is under the key (`If-None-Match: *`), at
   `originals/<feed>/<day>/<file>`: the original's path under the landing area's root, the key
   `markets-collect` gives its own originals, so both may share one landing area and one bucket
   and a version both kept is one object. It sends the SHA-256 for the store to check
   (`x-amz-checksum-sha256`), the MD5 (`Content-MD5`, which every store checks, so bytes that
   changed on the way are refused) and the SHA-256 as metadata (`x-amz-meta-sha256`). An
   object is never replaced.
4. **Verify** what a HEAD says of the object (below). A 412 alone proves nothing: the object
   may be one of ours whose answer was lost, or another's.
5. **Record** the upload, with its key. A recorded upload never changes, and nothing here
   removes or changes a file of the landing area: a copy there may be removed only once its
   upload is recorded.

One original that fails (not in the landing area, bytes that do not match, an object that is
not a verified copy, a refused request) is passed over and returned in the `Round`, so it
cannot hold up the rest; the next round tries it again. After three failed requests to the
bucket in a row (`FAILED_REQUESTS_ENDING_A_ROUND`) the round ends, rather than wait out each
request's deadline against a bucket that is away. `stop` is asked before each original. An
error of the store ends the round; what was recorded stays.

## Verification

`verify` is the rule of `python/src/markets_core/s3.py` (`Bucket.verify`), so the engine and
the Python collector accept and refuse the same objects. Not every S3-compatible store keeps
the SHA-256 a PUT sends, so an object is checked by the strongest evidence its store gives:

| Check | Refusal |
| --- | --- |
| its length is the original's | `Size` |
| no `x-amz-meta-sha256` it carries names another digest | `MetadataDiffers` |
| the store's SHA-256, when HEAD with `x-amz-checksum-mode: ENABLED` returns one, is base64 of 32 bytes (a multipart object's composite checksum is not)... | `InvalidChecksum` |
| ...and is the original's | `ChecksumDiffers` |
| without it, the ETag is the MD5 of the original, as a store gives for one single-part PUT without encryption by a KMS key | `EtagNotMd5` |
| and the object carries `x-amz-meta-sha256`, unless it was found under the key (412) and was last modified more than an hour (`CLOCK_MARGIN`, for the clocks of the store and of the uploader) before the first PUT was claimed: only an object older than our writes may predate the metadata | `NoMetadataAfterPut` |

## The bucket

`Bucket` is the port: `put_new` (a conditional PUT; `Put::Exists` for 412) and `head`. `S3`
implements it for an S3-compatible store addressed by path (`<endpoint>/<bucket>/<key>`), with
requests signed by AWS Signature Version 4 in the query string, every header the request
depends on (the checksums, the metadata, the condition) among the signed ones, and a deadline
per request. An error never shows the signed URL. Whole files are read into memory, one at a
time, as the scheduler reads them.

```rust
use std::time::Duration;
use market_originals::{S3, upload_pending};

let mut bucket = S3::new(
    "https://storage.example.com",
    "example-originals",
    "us-east-1",
    (access_key_id, secret_access_key),
    Duration::from_secs(60),
)?;
let round = upload_pending(&mut client, &landing, &mut bucket, || clock.now(), || stop.is_set())?;
```

## Tests

- `src/verify.rs`: each refusal of the rule, the cases of `python/tests/test_uploads.py`; the
  store's SHA-256 or the MD5 ETag with the metadata verifies; only an object older than the
  claim by more than the margin may lack the metadata, never one our PUT created.
- `tests/s3.rs`, against a stand-in store on 127.0.0.1: the PUT's path, body, condition,
  checksums and metadata, and that each is a signed header; 412 read as an object already
  there; the HEAD asks for the store's checksum and is read into what the rule needs (several
  metadata values, Last-Modified as an HTTP date); errors without the signed URL; endpoints
  with credentials, a query or no host refused.
- `tests/uploads.rs`, with `MARKETS_TEST_DATABASE_URL` (a database of its own, under the
  ingestion role), versions committed through the ledger and an in-memory store: stores with
  and without the SHA-256 checksum each get a verified copy at the landing path (an alternate
  under `<name>.<sha256>`), recorded, the landing area unchanged and nothing sent again; a lost
  answer is verified by the next round; without metadata, only an object older than our writes
  counts; a missing original, damaged bytes and another object under the key are reported and
  stay pending while the rest are uploaded; a version without a recorded day is found and its
  day recorded; a bucket that does not answer ends the round; a stop ends it.
- The Compose smoke test (`.github/workflows/ci.yml`, job `compose`, the bundled run) runs the
  engine and the collector against the profile `s3`'s store (Versity S3 Gateway) and checks
  that every version the engine committed is recorded as uploaded, its object is there, and the
  landing area kept its copy.
