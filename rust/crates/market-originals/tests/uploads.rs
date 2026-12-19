//! Upload rounds against the store (TimescaleDB, `MARKETS_TEST_DATABASE_URL`) under the
//! ingestion role, a landing area in a temporary folder and an in-memory bucket that behaves as
//! the S3-compatible stores do (with or without the SHA-256 checksum, with or without keeping
//! metadata, answers lost after the object was stored, refusals): the cases of
//! `python/tests/test_uploads.py`, for the engine's originals.
//!
//! The suite works in a database of its own (`markets_originals_test`) and drops it, and the
//! four roles the migration creates, at the end. It refuses to start on a cluster where those
//! roles exist already. Without the variable, it is skipped.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

use std::cell::Cell;
use std::collections::BTreeMap;
use std::env;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use market_core::{
    AvailableAt, FeedId, FileName, FileVersion, FileVersionId, FileVersionKey, ReceivedAt, Sha256, UtcNanos,
};
use market_ingest::{FileDate, Landing};
use market_originals::{Bucket, BucketError, Failure, Head, Md5, Put, Refusal, upload_pending};
use market_store::ledger::{self, Content, File, Opened};
use md5::Digest;
use postgres::{Client, Config, NoTls};

const DATABASE: &str = "markets_originals_test";
const ROLES: [&str; 4] = [
    "markets_ingest",
    "markets_read",
    "markets_publish",
    "markets_evict",
];
const FEED: &str = "lse-pre";
const DAY: &str = "2026-01-05";
const NAME: &str = "XLON-pre-2026-01-05T10_00.csv";
const CONTENT: &[u8] = b"original\r\n";
const HOUR: i64 = 3_600_000_000_000;
/// The uploader's clock: when it claims a first PUT and records an upload.
const NOW: i64 = 1_767_700_800_000_000_000;

/// One scratch database at a time in this process.
static SERIAL: Mutex<()> = Mutex::new(());

/// A migrated database of its own, dropped with the roles when the value is.
struct Scratch {
    server: Client,
    config: Config,
}

impl Scratch {
    fn create() -> Option<Self> {
        let url = match env::var("MARKETS_TEST_DATABASE_URL") {
            Ok(url) => url,
            Err(_) => {
                eprintln!("Skipping TimescaleDB tests: MARKETS_TEST_DATABASE_URL is unset");
                return None;
            }
        };
        let server_config: Config = url.parse().unwrap();
        let mut server = server_config.connect(NoTls).unwrap();
        let taken: i64 = server
            .query_one(
                "SELECT count(*) FROM pg_roles WHERE rolname = ANY($1)",
                &[&ROLES.as_slice()],
            )
            .unwrap()
            .get(0);
        assert_eq!(taken, 0, "the markets_* roles exist on this cluster");
        server
            .batch_execute(&format!("CREATE DATABASE {DATABASE}"))
            .unwrap();
        let mut config = server_config;
        config.dbname(DATABASE);
        let scratch = Self { server, config };
        market_store::migrate(&mut scratch.admin()).unwrap();
        Some(scratch)
    }

    fn admin(&self) -> Client {
        self.config.connect(NoTls).unwrap()
    }

    /// A session with the ingestion role only, as the engine's login has.
    fn writer(&self) -> Client {
        let mut client = self.admin();
        client.batch_execute("SET ROLE markets_ingest").unwrap();
        client
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let database = format!("DROP DATABASE IF EXISTS {DATABASE} WITH (FORCE)");
        let roles = format!("DROP ROLE IF EXISTS {}", ROLES.join(", "));
        for cleanup in [database, roles] {
            if let Err(error) = self.server.batch_execute(&cleanup) {
                eprintln!("could not clean up the scratch database: {cleanup}: {error}");
            }
        }
    }
}

fn sha256(bytes: &[u8]) -> Sha256 {
    Sha256::from_bytes(sha2::Sha256::digest(bytes).into())
}

/// Keeps `bytes` in the landing area and commits the version, as the engine does, recording
/// the landing day when `with_day` (a version committed before store migration 13 has none).
fn commit(client: &mut Client, landing: &Landing, name: &str, bytes: &[u8], with_day: bool) -> FileVersionId {
    let feed = FeedId::parse(FEED).unwrap();
    let date = FileDate::parse(DAY).unwrap();
    let file = FileName::parse(name).unwrap();
    landing.keep(&feed, date, &file, bytes).unwrap();
    let key = FileVersionKey {
        feed,
        name: file,
        sha256: sha256(bytes),
    };
    let Opened::Pending(id) = ledger::open(client, &key).unwrap() else {
        panic!("{name} is committed already");
    };
    let version = FileVersion {
        id,
        key,
        received: ReceivedAt::new(UtcNanos::from_nanos(NOW - HOUR)),
        available: AvailableAt::observed(UtcNanos::from_nanos(NOW - HOUR)),
    };
    let committed = ledger::commit(
        client,
        &File {
            version: &version,
            landed_on: with_day.then_some(date),
            header: &[],
            content: Content::Refused { reason: "a test" },
        },
    )
    .unwrap();
    assert!(matches!(committed, ledger::Commit::Applied { .. }));
    id
}

/// An object in the [`Store`].
#[derive(Debug, Clone)]
struct Object {
    bytes: Vec<u8>,
    stated: Option<String>,
    modified: i64,
}

/// An S3-compatible store in memory. Without `checksums` it keeps no SHA-256 of its own and
/// answers HEAD with the length, the ETag and the metadata; without `keeps_metadata` it drops
/// `x-amz-meta-sha256`.
struct Store {
    checksums: bool,
    keeps_metadata: bool,
    /// PUTs stored, then answered 503: the answer was lost.
    lost_answers: u32,
    /// Requests answered 503 before anything is looked at.
    failures: u32,
    objects: BTreeMap<String, Object>,
    /// The store's clock, stamped on what it writes.
    now: i64,
    puts: Vec<String>,
    heads: u32,
}

impl Store {
    fn new(checksums: bool) -> Self {
        Self {
            checksums,
            keeps_metadata: true,
            lost_answers: 0,
            failures: 0,
            objects: BTreeMap::new(),
            now: NOW,
            puts: Vec::new(),
            heads: 0,
        }
    }

    /// An object put in by someone else, last modified at `modified`.
    fn put_in(&mut self, key: &str, bytes: &[u8], stated: Option<String>, modified: i64) {
        self.objects.insert(
            key.to_owned(),
            Object {
                bytes: bytes.to_vec(),
                stated,
                modified,
            },
        );
    }
}

impl Bucket for Store {
    fn put_new(&mut self, key: &str, bytes: &[u8], sha256: Sha256, md5: Md5) -> Result<Put, BucketError> {
        self.puts.push(key.to_owned());
        if self.failures > 0 {
            self.failures -= 1;
            return Err(BucketError::Status(503));
        }
        // Every store checks Content-MD5.
        assert_eq!(md5, <[u8; 16]>::from(md5::Md5::digest(bytes)));
        if self.checksums && sha256 != self::sha256(bytes) {
            return Err(BucketError::Status(400));
        }
        if self.objects.contains_key(key) {
            return Ok(Put::Exists);
        }
        let stated = self.keeps_metadata.then(|| sha256.to_string());
        self.put_in(key, bytes, stated, self.now);
        if self.lost_answers > 0 {
            self.lost_answers -= 1;
            return Err(BucketError::Status(503));
        }
        Ok(Put::Created)
    }

    fn head(&mut self, key: &str) -> Result<Head, BucketError> {
        self.heads += 1;
        if self.failures > 0 {
            self.failures -= 1;
            return Err(BucketError::Status(503));
        }
        let object = self.objects.get(key).ok_or(BucketError::Status(404))?;
        let md5: [u8; 16] = md5::Md5::digest(&object.bytes).into();
        Ok(Head {
            length: Some(u64::try_from(object.bytes.len()).unwrap()),
            etag: Some(format!(
                "\"{}\"",
                md5.iter().map(|b| format!("{b:02x}")).collect::<String>()
            )),
            checksum_sha256: self
                .checksums
                .then(|| STANDARD.encode(sha256(&object.bytes).as_bytes())),
            stated_sha256: object.stated.iter().cloned().collect(),
            last_modified: Some(UtcNanos::from_nanos(object.modified)),
        })
    }
}

fn key(file: &str) -> String {
    format!("originals/{FEED}/{DAY}/{file}")
}

/// What the store records of `id`'s upload: (put, uploaded, key, landing day).
fn recorded(
    admin: &mut Client,
    id: FileVersionId,
) -> (Option<i64>, Option<i64>, Option<String>, Option<String>) {
    let row = admin
        .query_one(
            "SELECT put_ns, uploaded_ns, object_key, landed_on::text
               FROM ingestion.original_uploads WHERE file_version_id = $1",
            &[&id.get()],
        )
        .unwrap();
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

fn round(client: &mut Client, landing: &Landing, store: &mut Store) -> market_originals::Round {
    upload_pending(client, landing, store, || UtcNanos::from_nanos(NOW), || false).unwrap()
}

#[test]
fn originals_are_uploaded_verified_and_recorded() {
    let _serial = SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(scratch) = Scratch::create() else {
        return;
    };
    let (mut admin, mut writer) = (scratch.admin(), scratch.writer());
    let feed = FeedId::parse(FEED).unwrap();

    each_store_keeps_a_verified_copy(&mut writer, &mut admin, &feed);
    a_lost_answer_is_verified_by_the_next_round(&mut writer, &mut admin);
    an_object_without_metadata_counts_only_if_older_than_our_writes(&mut writer, &mut admin);
    a_bad_original_or_object_does_not_hold_up_the_rest(&mut writer, &mut admin);
    a_version_without_a_landing_day_is_found_and_its_day_recorded(&mut writer, &mut admin);
    a_bucket_that_does_not_answer_ends_the_round(&mut writer);
    a_stop_ends_the_round(&mut writer);
}

fn clean(admin: &mut Client) {
    // Each case starts from every earlier version uploaded, so its rounds see its own only.
    admin
        .batch_execute(
            "UPDATE ingestion.original_uploads
                SET landed_on = coalesce(landed_on, '2026-01-05'), put_ns = coalesce(put_ns, 0)
              WHERE uploaded_ns IS NULL;
             UPDATE ingestion.original_uploads SET uploaded_ns = 0, object_key = 'done'
              WHERE uploaded_ns IS NULL;",
        )
        .unwrap();
}

/// A store with SHA-256 checksums and one without, keeping the metadata: each version gets one
/// object at the key of its landing path (an alternate version under `<name>.<sha256>`), the
/// upload is recorded, the landing area keeps its copy, and a second round sends nothing.
fn each_store_keeps_a_verified_copy(writer: &mut Client, admin: &mut Client, feed: &FeedId) {
    for checksums in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let landing = Landing::new(dir.path());
        let name = if checksums {
            NAME
        } else {
            "XLON-pre-2026-01-05T10_01.csv"
        };
        let first = commit(writer, &landing, name, CONTENT, true);
        let changed = b"original, changed\r\n";
        let second = commit(writer, &landing, name, changed, true);
        let backlog = market_store::originals::backlog(writer, feed).unwrap();
        assert_eq!(backlog.pending, 2);
        assert_eq!(backlog.oldest_received, Some(UtcNanos::from_nanos(NOW - HOUR)));

        let mut store = Store::new(checksums);
        let done = round(writer, &landing, &mut store);
        assert!(done.failures.is_empty(), "{:?}", done.failures);
        assert_eq!((done.uploaded, done.cut_short), (2, false));
        let alternate = format!("{name}.{}", sha256(changed));
        assert_eq!(store.puts, vec![key(name), key(&alternate)]);
        assert_eq!(store.objects[&key(name)].bytes, CONTENT);
        assert_eq!(store.objects[&key(&alternate)].bytes, changed);
        assert_eq!(
            recorded(admin, first),
            (Some(NOW), Some(NOW), Some(key(name)), Some(DAY.to_owned()))
        );
        assert_eq!(recorded(admin, second).2, Some(key(&alternate)));
        assert_eq!(market_store::originals::backlog(writer, feed).unwrap().pending, 0);
        // Nothing in the landing area changed.
        assert_eq!(
            std::fs::read(dir.path().join(FEED).join(DAY).join(name)).unwrap(),
            CONTENT
        );
        let again = round(writer, &landing, &mut store);
        assert_eq!((again.uploaded, again.failures.len()), (0, 0));
        assert_eq!(store.puts.len(), 2);
    }
}

/// The PUT stored the object but its answer was lost: the claim stays, and the next round's PUT
/// finds the object (412) and verifies it as ours, by its metadata.
fn a_lost_answer_is_verified_by_the_next_round(writer: &mut Client, admin: &mut Client) {
    clean(admin);
    for checksums in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let landing = Landing::new(dir.path());
        let name = format!("XLON-pre-2026-01-05T11_0{}.csv", u8::from(checksums));
        let id = commit(writer, &landing, &name, CONTENT, true);
        let mut store = Store::new(checksums);
        store.lost_answers = 1;
        let first = round(writer, &landing, &mut store);
        assert_eq!(first.uploaded, 0);
        assert!(matches!(
            first.failures[..],
            [(_, Failure::Bucket(BucketError::Status(503)))]
        ));
        assert_eq!(recorded(admin, id), (Some(NOW), None, None, Some(DAY.to_owned())));
        // The store's clock is past the claim, as it is for a PUT sent after it.
        store.now = NOW + 1;
        let second = upload_pending(
            writer,
            &landing,
            &mut store,
            || UtcNanos::from_nanos(NOW + HOUR),
            || false,
        )
        .unwrap();
        assert!(second.failures.is_empty(), "{:?}", second.failures);
        assert_eq!(second.uploaded, 1);
        // The claim of the first round stays: it is when the first PUT was sent.
        assert_eq!(recorded(admin, id).0, Some(NOW));
        assert_eq!(recorded(admin, id).1, Some(NOW + HOUR));
    }
}

/// A store that keeps neither a SHA-256 nor the metadata: an object our PUT wrote cannot be
/// verified and stays pending; one found under the key that is older than the claim of our
/// first PUT, by more than the margin, is verified by its length and ETag.
fn an_object_without_metadata_counts_only_if_older_than_our_writes(writer: &mut Client, admin: &mut Client) {
    clean(admin);
    let dir = tempfile::tempdir().unwrap();
    let landing = Landing::new(dir.path());
    let ours = commit(writer, &landing, "XLON-pre-2026-01-05T12_00.csv", CONTENT, true);
    let older = commit(writer, &landing, "XLON-pre-2026-01-05T12_01.csv", CONTENT, true);
    let newer = commit(writer, &landing, "XLON-pre-2026-01-05T12_02.csv", CONTENT, true);
    let mut store = Store::new(false);
    store.keeps_metadata = false;
    store.put_in(
        &key("XLON-pre-2026-01-05T12_01.csv"),
        CONTENT,
        None,
        NOW - 2 * HOUR,
    );
    store.put_in(
        &key("XLON-pre-2026-01-05T12_02.csv"),
        CONTENT,
        None,
        NOW - HOUR / 2,
    );
    let done = round(writer, &landing, &mut store);
    assert_eq!(done.uploaded, 1);
    let refusals: Vec<(FileVersionId, Refusal)> = done
        .failures
        .iter()
        .map(|(pending, failure)| match failure {
            Failure::Refused { refusal, .. } => (pending.id, *refusal),
            other @ (Failure::NotKept | Failure::Landing(_) | Failure::Bucket(_)) => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        refusals,
        vec![
            (ours, Refusal::NoMetadataAfterPut),
            (newer, Refusal::NoMetadataAfterPut)
        ]
    );
    assert!(recorded(admin, older).1.is_some());
    assert_eq!(recorded(admin, ours).1, None);
    assert_eq!(recorded(admin, newer).1, None);
}

/// An original missing from the landing area, one whose bytes no longer match, and an object
/// of other bytes under a key are each reported and stay pending; the versions after them are
/// uploaded in the same round.
fn a_bad_original_or_object_does_not_hold_up_the_rest(writer: &mut Client, admin: &mut Client) {
    clean(admin);
    let dir = tempfile::tempdir().unwrap();
    let landing = Landing::new(dir.path());
    let folder = dir.path().join(FEED).join(DAY);
    let missing = commit(writer, &landing, "XLON-pre-2026-01-05T13_00.csv", CONTENT, true);
    std::fs::remove_file(folder.join("XLON-pre-2026-01-05T13_00.csv")).unwrap();
    let damaged = commit(writer, &landing, "XLON-pre-2026-01-05T13_01.csv", CONTENT, true);
    std::fs::write(folder.join("XLON-pre-2026-01-05T13_01.csv"), b"damaged\r\n!").unwrap();
    let other = commit(writer, &landing, "XLON-pre-2026-01-05T13_02.csv", CONTENT, true);
    let fine = commit(writer, &landing, "XLON-pre-2026-01-05T13_03.csv", CONTENT, true);
    let mut store = Store::new(true);
    store.put_in(
        &key("XLON-pre-2026-01-05T13_02.csv"),
        b"other bytes",
        None,
        NOW - 2 * HOUR,
    );
    let done = round(writer, &landing, &mut store);
    assert_eq!((done.uploaded, done.cut_short), (1, false));
    let failed: Vec<(FileVersionId, String)> = done
        .failures
        .iter()
        .map(|(pending, failure)| (pending.id, format!("{failure:?}")))
        .collect();
    assert_eq!(failed.len(), 3, "{failed:?}");
    assert_eq!(failed[0].0, missing);
    assert!(failed[0].1.starts_with("NotKept"), "{failed:?}");
    assert_eq!(failed[1].0, damaged);
    assert!(failed[1].1.starts_with("Landing(Mismatch"), "{failed:?}");
    assert_eq!(failed[2].0, other);
    assert!(failed[2].1.contains("Size"), "{failed:?}");
    // Nothing was sent for an original that could not be read, and the other object stays.
    assert_eq!(
        store.puts,
        vec![
            key("XLON-pre-2026-01-05T13_02.csv"),
            key("XLON-pre-2026-01-05T13_03.csv")
        ]
    );
    assert_eq!(
        store.objects[&key("XLON-pre-2026-01-05T13_02.csv")].bytes,
        b"other bytes"
    );
    assert_eq!(
        recorded(admin, missing).0,
        None,
        "no PUT claimed for a file not read"
    );
    for id in [missing, damaged, other] {
        assert_eq!(recorded(admin, id).1, None);
    }
    assert!(recorded(admin, fine).1.is_some());
}

/// A version committed before the store recorded landing days is looked for under every day
/// of its feed; the day that holds its bytes is recorded, and the key is its path there.
fn a_version_without_a_landing_day_is_found_and_its_day_recorded(writer: &mut Client, admin: &mut Client) {
    clean(admin);
    let dir = tempfile::tempdir().unwrap();
    let landing = Landing::new(dir.path());
    let name = "XLON-pre-2026-01-05T14_00.csv";
    let id = commit(writer, &landing, name, CONTENT, false);
    // The same name under an earlier day, with other bytes, is passed over.
    let feed = FeedId::parse(FEED).unwrap();
    landing
        .keep(
            &feed,
            FileDate::parse("2026-01-04").unwrap(),
            &FileName::parse(name).unwrap(),
            b"another file\r\n",
        )
        .unwrap();
    assert_eq!(recorded(admin, id).3, None);
    let mut store = Store::new(true);
    let done = round(writer, &landing, &mut store);
    assert!(done.failures.is_empty(), "{:?}", done.failures);
    assert_eq!(done.uploaded, 1);
    assert_eq!(
        recorded(admin, id),
        (Some(NOW), Some(NOW), Some(key(name)), Some(DAY.to_owned()))
    );

    // Nowhere in the landing area: reported, and its day stays unknown.
    let gone = commit(writer, &landing, "XLON-pre-2026-01-05T14_01.csv", CONTENT, false);
    std::fs::remove_file(
        dir.path()
            .join(FEED)
            .join(DAY)
            .join("XLON-pre-2026-01-05T14_01.csv"),
    )
    .unwrap();
    let done = round(writer, &landing, &mut store);
    assert!(
        matches!(done.failures[..], [(_, Failure::NotKept)]),
        "{:?}",
        done.failures
    );
    assert_eq!(recorded(admin, gone), (None, None, None, None));
    clean(admin);
}

/// Requests that fail in a row end the round after [`FAILED_REQUESTS_ENDING_A_ROUND`], without
/// waiting on every pending original; a later round takes them up.
fn a_bucket_that_does_not_answer_ends_the_round(writer: &mut Client) {
    let dir = tempfile::tempdir().unwrap();
    let landing = Landing::new(dir.path());
    for minute in 0..5 {
        commit(
            writer,
            &landing,
            &format!("XLON-pre-2026-01-05T15_0{minute}.csv"),
            CONTENT,
            true,
        );
    }
    let mut store = Store::new(true);
    store.failures = 100;
    let done = round(writer, &landing, &mut store);
    let limit = market_originals::FAILED_REQUESTS_ENDING_A_ROUND;
    assert!(done.cut_short);
    assert_eq!(done.failures.len(), usize::try_from(limit).unwrap());
    assert_eq!(store.puts.len(), usize::try_from(limit).unwrap());
    store.failures = 0;
    let done = round(writer, &landing, &mut store);
    assert_eq!((done.uploaded, done.cut_short), (5, false));
}

/// A stop asked for ends the round before the next original.
fn a_stop_ends_the_round(writer: &mut Client) {
    let dir = tempfile::tempdir().unwrap();
    let landing = Landing::new(dir.path());
    for minute in 0..3 {
        commit(
            writer,
            &landing,
            &format!("XLON-pre-2026-01-05T16_0{minute}.csv"),
            CONTENT,
            true,
        );
    }
    let mut store = Store::new(true);
    let asked = Cell::new(0);
    let done = upload_pending(
        writer,
        &landing,
        &mut store,
        || UtcNanos::from_nanos(NOW),
        || {
            asked.set(asked.get() + 1);
            asked.get() > 1
        },
    )
    .unwrap();
    assert_eq!((done.uploaded, done.cut_short), (1, true));
    let done = round(writer, &landing, &mut store);
    assert_eq!((done.uploaded, done.cut_short), (2, false));
}
