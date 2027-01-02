//! The kept files, read without the network.

use std::fs;

use market_fundamentals::fetch::{FetchError, Files};
use market_fundamentals::sec::Page;

#[test]
fn offline_tells_no_such_file_from_never_asked() {
    let dir = std::env::temp_dir().join(format!("market-fundamentals-files-{}", std::process::id()));
    fs::create_dir_all(dir.join("facts")).unwrap();
    fs::write(dir.join("facts/a.json.gz"), b"{}").unwrap();
    fs::write(dir.join("facts/b.json.404"), b"").unwrap();
    let files = Files::new("http://127.0.0.1:1", "http://127.0.0.1:2", &dir, "test", 1, true);
    let (a, b, c) = (
        files.get("facts/a.json"),
        files.once("facts/b.json"),
        files.once("facts/c.json"),
    );
    fs::remove_dir_all(&dir).unwrap();
    assert_eq!(a.unwrap(), Some(b"{}".to_vec()));
    assert_eq!(b.unwrap(), None);
    assert!(matches!(c, Err(FetchError::NotKept(path)) if path == "facts/c.json"));
}

#[test]
fn an_older_page_is_asked_for_only_under_the_companys_own_name() {
    let page = |name: &str| Page {
        name: name.to_owned(),
        to: jiff::civil::date(2020, 1, 1),
    };
    assert!(page("CIK0099990001-submissions-001.json").is_of("0099990001"));
    for name in [
        "CIK0099990002-submissions-001.json",
        "../CIK0099990001-submissions-001.json",
        "CIK0099990001-submissions-../../x.json",
        "CIK0099990001-submissions-.json",
    ] {
        assert!(!page(name).is_of("0099990001"), "{name}");
    }
}
