//! The landing area: the layout and atomicity of `python/src/markets_core/originals.py`, checked
//! on a temporary directory.
#![allow(
    clippy::unwrap_used,
    reason = "test helpers outside #[test] functions; a failed unwrap is a failed test"
)]

use std::fs;
use std::path::Path;

use market_core::{FeedId, FileName, Sha256, UtcNanos};
use market_ingest::{FileDate, Landing, LandingError};

const NAME: &str = "XLON-pre-2026-01-05T10_00.csv";
// SHA-256 of "abc", from FIPS 180-2.
const ABC: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

fn feed() -> FeedId {
    FeedId::parse("lse-pre").unwrap()
}

fn date() -> FileDate {
    FileDate::parse("2026-01-05").unwrap()
}

fn name() -> FileName {
    FileName::parse(NAME).unwrap()
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn a_file_lands_at_feed_date_name_with_its_digest_and_no_temporary_left() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path().join("originals"));
    let kept = landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let folder = root.path().join("originals/lse-pre/2026-01-05");
    assert_eq!(kept.path, folder.join(NAME));
    assert_eq!(kept.sha256.to_string(), ABC);
    assert_eq!(fs::read(&kept.path).unwrap(), b"abc");
    assert_eq!(listing(&folder), [NAME]);
    assert!(landing.contains(&feed(), date(), &name()).unwrap());
}

#[test]
fn a_resent_identical_file_is_a_no_op_and_a_changed_one_lands_beside_it() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let first = landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    assert_eq!(landing.keep(&feed(), date(), &name(), b"abc").unwrap(), first);

    let changed = landing.keep(&feed(), date(), &name(), b"abd").unwrap();
    let folder = root.path().join("lse-pre/2026-01-05");
    assert_eq!(changed.path, folder.join(format!("{NAME}.{}", changed.sha256)));
    assert_eq!(
        fs::read(&first.path).unwrap(),
        b"abc",
        "the first version is never replaced"
    );
    assert_eq!(landing.keep(&feed(), date(), &name(), b"abd").unwrap(), changed);
    assert_eq!(listing(&folder).len(), 2);

    assert_eq!(
        landing.locate(&feed(), date(), &name(), first.sha256).unwrap(),
        first.path
    );
    assert_eq!(
        landing.locate(&feed(), date(), &name(), changed.sha256).unwrap(),
        changed.path
    );
    let unknown = Sha256::from_bytes([7; 32]);
    assert!(matches!(
        landing.locate(&feed(), date(), &name(), unknown),
        Err(LandingError::Mismatch(_))
    ));
}

#[test]
fn a_name_that_is_not_one_plain_component_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    for bad in ["../escape.csv", "a/b.csv", ".hidden", "a..b"] {
        let name = FileName::parse(bad).unwrap();
        assert!(
            matches!(
                landing.keep(&feed(), date(), &name, b"x"),
                Err(LandingError::Unsafe(_))
            ),
            "{bad}"
        );
    }
    assert!(
        fs::read_dir(root.path()).unwrap().next().is_none(),
        "nothing written"
    );
}

#[cfg(unix)]
#[test]
fn a_folder_linked_outside_the_root_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("lse-pre")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("lse-pre/2026-01-05")).unwrap();
    let landing = Landing::new(root.path());
    assert!(matches!(
        landing.keep(&feed(), date(), &name(), b"abc"),
        Err(LandingError::Unsafe(_))
    ));
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
}

#[cfg(unix)]
#[test]
fn a_link_where_a_kept_file_should_be_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("lse-pre/2026-01-05");
    fs::create_dir_all(&folder).unwrap();
    fs::write(root.path().join("target"), b"abc").unwrap();
    std::os::unix::fs::symlink(root.path().join("target"), folder.join(NAME)).unwrap();
    let landing = Landing::new(root.path());
    assert!(matches!(
        landing.keep(&feed(), date(), &name(), b"abc"),
        Err(LandingError::Mismatch(_))
    ));
}

#[test]
fn an_alternate_whose_bytes_do_not_match_its_name_is_refused() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let changed = landing.keep(&feed(), date(), &name(), b"abd").unwrap();
    fs::write(&changed.path, b"tampered").unwrap();
    assert!(matches!(
        landing.keep(&feed(), date(), &name(), b"abd"),
        Err(LandingError::Mismatch(_))
    ));
}

#[test]
fn a_scan_finds_every_kept_version_and_skips_temporaries() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let first = landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let changed = landing.keep(&feed(), date(), &name(), b"abd").unwrap();
    let other = FileName::parse("XLON-pre-2026-01-05T10_01.csv").unwrap();
    landing.keep(&feed(), date(), &other, b"xyz").unwrap();
    let folder = root.path().join("lse-pre/2026-01-05");
    // The remains of a crash while writing, and a folder that is not a date.
    fs::write(folder.join(format!(".{NAME}.1-0.part")), b"ab").unwrap();
    fs::create_dir(root.path().join("lse-pre/not-a-date")).unwrap();

    let scan = landing.scan(&feed()).unwrap();
    let found: Vec<_> = scan
        .found
        .iter()
        .map(|f| (f.name.as_str().to_owned(), f.path.clone(), f.expected))
        .collect();
    assert_eq!(
        found,
        [
            (NAME.to_owned(), first.path.clone(), None),
            (NAME.to_owned(), changed.path.clone(), Some(changed.sha256)),
            (other.as_str().to_owned(), folder.join(other.as_str()), None),
        ]
    );
    assert_eq!(scan.strays, [root.path().join("lse-pre/not-a-date")]);
    for found in &scan.found {
        let (bytes, digest) = Landing::read(found).unwrap();
        assert_eq!(bytes, fs::read(&found.path).unwrap());
        assert_eq!(found.expected.unwrap_or(digest), digest);
    }

    fs::write(&changed.path, b"tampered").unwrap();
    let scan = landing.scan(&feed()).unwrap();
    assert!(matches!(
        Landing::read(&scan.found[1]),
        Err(LandingError::Mismatch(_))
    ));
    assert!(
        landing
            .scan(&FeedId::parse("lse-post").unwrap())
            .unwrap()
            .found
            .is_empty()
    );
}

#[cfg(unix)]
#[test]
fn a_feed_folder_linked_outside_the_root_is_not_scanned() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let elsewhere = Landing::new(outside.path());
    elsewhere.keep(&feed(), date(), &name(), b"abc").unwrap();
    std::os::unix::fs::symlink(outside.path().join("lse-pre"), root.path().join("lse-pre")).unwrap();
    let landing = Landing::new(root.path());
    assert!(matches!(landing.scan(&feed()), Err(LandingError::Unsafe(_))));
}

#[cfg(unix)]
#[test]
fn a_stray_link_or_folder_does_not_stop_the_scan_of_the_others() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let kept = landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let folder = root.path().join("lse-pre/2026-01-05");
    std::os::unix::fs::symlink(&kept.path, folder.join("A-link.csv")).unwrap();
    fs::create_dir(folder.join("B-folder")).unwrap();
    let scan = landing.scan(&feed()).unwrap();
    let found: Vec<_> = scan.found.iter().map(|f| f.path.clone()).collect();
    assert_eq!(found, [kept.path]);
    assert_eq!(scan.strays, [folder.join("A-link.csv"), folder.join("B-folder")]);
}

#[cfg(unix)]
#[test]
fn a_feed_or_day_folder_linked_inside_the_root_is_refused_when_landing() {
    // `lse-pre` pointing at `trq-uk-pre` would file one feed's originals under another's name.
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("trq-uk-pre/2026-01-05")).unwrap();
    std::os::unix::fs::symlink(root.path().join("trq-uk-pre"), root.path().join("lse-pre")).unwrap();
    let landing = Landing::new(root.path());
    assert!(matches!(
        landing.keep(&feed(), date(), &name(), b"abc"),
        Err(LandingError::Unsafe(_))
    ));
    assert!(
        fs::read_dir(root.path().join("trq-uk-pre/2026-01-05"))
            .unwrap()
            .next()
            .is_none()
    );

    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("lse-pre/2026-01-04")).unwrap();
    std::os::unix::fs::symlink(
        root.path().join("lse-pre/2026-01-04"),
        root.path().join("lse-pre/2026-01-05"),
    )
    .unwrap();
    let landing = Landing::new(root.path());
    assert!(matches!(
        landing.keep(&feed(), date(), &name(), b"abc"),
        Err(LandingError::Unsafe(_))
    ));
    assert!(matches!(
        landing.contains(&feed(), date(), &name()),
        Err(LandingError::Unsafe(_))
    ));
}

#[test]
fn a_first_version_whose_bytes_changed_after_it_was_kept_is_refused_when_read() {
    // Nothing else holds its digest yet (the database was away): the landing area must.
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let kept = landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    fs::write(&kept.path, b"abd").unwrap();
    for found in [
        landing.scan(&feed()).unwrap().found.remove(0),
        landing.first_version(&feed(), date(), &name()).unwrap().unwrap(),
    ] {
        assert!(
            matches!(Landing::read(&found), Err(LandingError::Mismatch(_))),
            "{found:?}"
        );
    }
    // The digest is kept apart from the day folders, which hold only the files.
    assert_eq!(listing(&root.path().join("lse-pre/2026-01-05")), [NAME]);
    assert_eq!(listing(root.path()), [".sha256", "lse-pre"]);
}

#[test]
fn a_damaged_digest_record_refuses_its_file() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let record = root.path().join(".sha256/lse-pre/2026-01-05").join(NAME);
    fs::write(&record, "not a digest\n").unwrap();
    let found = landing.first_version(&feed(), date(), &name()).unwrap().unwrap();
    assert!(matches!(Landing::read(&found), Err(LandingError::Mismatch(_))));
}

#[test]
fn a_first_version_without_a_digest_record_is_read_as_it_is() {
    // Kept by another writer (the Python collector), or by an older version of this one.
    let root = tempfile::tempdir().unwrap();
    let folder = root.path().join("lse-pre/2026-01-05");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join(NAME), b"abc").unwrap();
    let landing = Landing::new(root.path());
    let found = landing.first_version(&feed(), date(), &name()).unwrap().unwrap();
    assert_eq!(Landing::read(&found).unwrap().1.to_string(), ABC);
}

#[test]
fn a_digest_record_that_cannot_be_written_leaves_no_file_behind() {
    // Where the records go is not a folder: no record can be written. No first version may be
    // left without one, as it would be read back as it is, whatever happened to it.
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(".sha256"), b"").unwrap();
    let landing = Landing::new(root.path());
    assert!(landing.keep(&feed(), date(), &name(), b"abc").is_err());
    assert!(!landing.contains(&feed(), date(), &name()).unwrap());
}

#[test]
fn a_record_left_by_a_keep_cut_short_before_its_link_does_no_harm() {
    // A crash after the record, before the file's link: the record waits for a file that never
    // came. The next keep of the name, with other bytes, replaces it.
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let records = root.path().join(".sha256/lse-pre/2026-01-05");
    fs::create_dir_all(&records).unwrap();
    fs::write(records.join(NAME), format!("{ABC}\n")).unwrap();
    let kept = landing.keep(&feed(), date(), &name(), b"abd").unwrap();
    assert_eq!(kept.path, root.path().join("lse-pre/2026-01-05").join(NAME));
    let found = landing.first_version(&feed(), date(), &name()).unwrap().unwrap();
    assert_eq!(Landing::read(&found).unwrap().1, kept.sha256);
}

#[cfg(unix)]
#[test]
fn a_record_that_cannot_be_read_now_is_an_error_to_retry_not_damage() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let record = root.path().join(".sha256/lse-pre/2026-01-05").join(NAME);
    fs::set_permissions(&record, fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read(&record).is_ok() {
        return; // run as a user every file is readable to; nothing to show
    }
    let found = landing.first_version(&feed(), date(), &name()).unwrap().unwrap();
    let error = Landing::read(&found).unwrap_err();
    assert!(matches!(error, LandingError::Io { .. }), "{error:?}");
    fs::set_permissions(&record, fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(Landing::read(&found).unwrap().1.to_string(), ABC);
}

#[test]
fn the_first_listing_recorded_stays_and_is_found_again_for_the_first_version() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let (first, later) = (UtcNanos::from_nanos(1_000), UtcNanos::from_nanos(2_000));
    assert_eq!(
        landing.first_listed(&feed(), date(), &name(), first).unwrap(),
        first
    );
    assert_eq!(
        landing.first_listed(&feed(), date(), &name(), later).unwrap(),
        first
    );
    let record = root.path().join(".listed/lse-pre/2026-01-05").join(NAME);
    assert_eq!(fs::read_to_string(&record).unwrap(), "1000\n");
    assert!(
        listing(record.parent().unwrap())
            .iter()
            .all(|entry| entry == NAME),
        "no temporary left"
    );

    // The kept first version finds it; an alternate version, published later, does not.
    landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    landing.keep(&feed(), date(), &name(), b"abd").unwrap();
    let scan = landing.scan(&feed()).unwrap();
    let found: Vec<_> = scan
        .found
        .iter()
        .map(|found| landing.listed(&feed(), found).unwrap())
        .collect();
    assert_eq!(found, vec![Some(first), None]);
    // Not listed: no record.
    let other = FileName::parse("XLON-pre-2026-01-05T10_01.csv").unwrap();
    let unlisted = market_ingest::Found {
        date: date(),
        name: other,
        path: root
            .path()
            .join("lse-pre/2026-01-05/XLON-pre-2026-01-05T10_01.csv"),
        expected: None,
    };
    assert_eq!(landing.listed(&feed(), &unlisted).unwrap(), None);
}

#[test]
fn a_damaged_listing_record_is_an_error_and_left_in_place() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let folder = root.path().join(".listed/lse-pre/2026-01-05");
    fs::create_dir_all(&folder).unwrap();
    // `1797678000000000000\n` cut short is never a time: a record is whole only with its newline.
    for damaged in [
        "",
        "-5\n",
        "soon\n",
        "12 34\n",
        "1797678000",
        "1797678000000000000",
    ] {
        fs::write(folder.join(NAME), damaged).unwrap();
        let error = landing
            .first_listed(&feed(), date(), &name(), UtcNanos::from_nanos(1))
            .unwrap_err();
        assert!(matches!(error, LandingError::Damaged(_)), "{damaged:?}: {error}");
        assert_eq!(fs::read_to_string(folder.join(NAME)).unwrap(), damaged);
    }
}

/// For an upload: the kept file of a version by its digest (the alternate if there is one),
/// read and checked; and the days a name is kept under, for a version whose day is unknown.
#[test]
fn a_version_is_found_by_its_digest_and_a_name_by_its_days() {
    let root = tempfile::tempdir().unwrap();
    let landing = Landing::new(root.path());
    let first = landing.keep(&feed(), date(), &name(), b"abc").unwrap();
    let changed = landing.keep(&feed(), date(), &name(), b"abd").unwrap();
    let digest = Sha256::parse_hex(ABC).unwrap();

    let found = landing
        .version(&feed(), date(), &name(), digest)
        .unwrap()
        .unwrap();
    assert_eq!((found.path.clone(), found.expected), (first.path, Some(digest)));
    assert_eq!(Landing::read(&found).unwrap().0, b"abc");
    let found = landing
        .version(&feed(), date(), &name(), changed.sha256)
        .unwrap()
        .unwrap();
    assert_eq!(found.path, changed.path);
    assert_eq!(Landing::read(&found).unwrap().0, b"abd");
    // A digest never kept points at the first version, which reading then refuses.
    let other = Sha256::from_bytes([7; 32]);
    let found = landing.version(&feed(), date(), &name(), other).unwrap().unwrap();
    assert!(matches!(Landing::read(&found), Err(LandingError::Mismatch(_))));
    // Nothing under another day, or for another name.
    let later = FileDate::parse("2026-01-06").unwrap();
    assert!(
        landing
            .version(&feed(), later, &name(), digest)
            .unwrap()
            .is_none()
    );

    landing.keep(&feed(), later, &name(), b"abc").unwrap();
    let elsewhere = FileName::parse("XLON-pre-2026-01-05T10_01.csv").unwrap();
    landing.keep(&feed(), later, &elsewhere, b"abc").unwrap();
    fs::create_dir_all(root.path().join("lse-pre/not-a-day")).unwrap();
    fs::write(root.path().join("lse-pre/2026-01-07"), b"a file, not a day").unwrap();
    assert_eq!(landing.days_with(&feed(), &name()).unwrap(), [date(), later]);
    assert_eq!(landing.days_with(&feed(), &elsewhere).unwrap(), [later]);
    assert!(
        landing
            .days_with(&FeedId::parse("lse-post").unwrap(), &name())
            .unwrap()
            .is_empty()
    );
}

/// A feed folder that is a link is refused for a lookup by name too, as for recovery.
#[cfg(unix)]
#[test]
fn days_are_not_looked_for_through_a_linked_feed_folder() {
    let root = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    fs::create_dir_all(elsewhere.path().join("2026-01-05")).unwrap();
    fs::write(elsewhere.path().join("2026-01-05").join(NAME), b"abc").unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), root.path().join("lse-pre")).unwrap();
    let landing = Landing::new(root.path());
    assert!(matches!(
        landing.days_with(&feed(), &name()),
        Err(LandingError::Unsafe(_))
    ));
}
