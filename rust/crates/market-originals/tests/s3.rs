//! The S3 adapter against a stand-in store on 127.0.0.1: a conditional PUT by path with the
//! checksums, the metadata and the condition among the signed headers and the body as given;
//! 412 read as an object already there; a HEAD that asks for the store's checksum, read into
//! what the verification rule needs; and no signature in an error.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use market_core::{Sha256, UtcNanos};
use market_originals::{Bucket, BucketError, Head, Put, S3};
use md5::Digest;

const CONTENT: &[u8] = b"original\r\n";

/// One request as the store saw it: its request line, its headers (names in lower case) and
/// its body.
#[derive(Debug)]
struct Request {
    line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The value of a parameter of the signed query.
    fn query(&self, name: &str) -> Option<String> {
        let target = self.line.split(' ').nth(1)?;
        let url = url::Url::parse(&format!("http://127.0.0.1{target}")).ok()?;
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    }
}

/// Answers one request with `answer` (status line and headers, without the blank line), and
/// returns what it received.
fn serve(answer: &'static str) -> (String, thread::JoinHandle<Request>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let mut headers = Vec::new();
        loop {
            let mut header = String::new();
            reader.read_line(&mut header).unwrap();
            if header == "\r\n" || header.is_empty() {
                break;
            }
            let (name, value) = header.trim_end().split_once(':').unwrap();
            headers.push((name.to_ascii_lowercase(), value.trim().to_owned()));
        }
        let length = headers
            .iter()
            .find(|(name, _)| name == "content-length")
            .map_or(0, |(_, value)| value.parse::<usize>().unwrap());
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let mut stream = stream;
        write!(stream, "{answer}\r\nconnection: close\r\n\r\n").unwrap();
        Request {
            line: line.trim_end().to_owned(),
            headers,
            body,
        }
    });
    (endpoint, handle)
}

fn store(endpoint: &str) -> S3 {
    S3::new(
        endpoint,
        "example-originals",
        "us-east-1",
        ("example-access".to_owned(), "example-secret".to_owned()),
        Duration::from_secs(5),
    )
    .unwrap()
}

fn sha256() -> Sha256 {
    Sha256::from_bytes(sha2::Sha256::digest(CONTENT).into())
}

fn md5() -> [u8; 16] {
    md5::Md5::digest(CONTENT).into()
}

const KEY: &str = "originals/example-pre/2026-01-05/XLON-pre-2026-01-05T10_00.csv";

#[test]
fn a_put_is_conditional_with_its_checksums_and_metadata_signed() {
    let (endpoint, server) = serve("HTTP/1.1 200 OK\r\ncontent-length: 0");
    let put = store(&endpoint).put_new(KEY, CONTENT, sha256(), md5()).unwrap();
    assert_eq!(put, Put::Created);
    let request = server.join().unwrap();
    assert!(
        request
            .line
            .starts_with(&format!("PUT /example-originals/{KEY}?")),
        "{request:?}"
    );
    assert_eq!(request.body, CONTENT);
    assert_eq!(request.header("if-none-match"), Some("*"));
    // base64 of the MD5 and of the SHA-256 of the bytes, and the SHA-256 in hexadecimal.
    assert_eq!(request.header("content-md5"), Some("4rcuMTJe6uifc9pxjF4B9g=="));
    assert_eq!(
        request.header("x-amz-checksum-sha256"),
        Some("HrpNvZz89ZSpqZw/otqbUPBYmdchqn6CeVeT14wOeQQ=")
    );
    assert_eq!(
        request.header("x-amz-meta-sha256"),
        Some("1eba4dbd9cfcf594a9a99c3fa2da9b50f05899d721aa7e82795793d78c0e7904")
    );
    assert_eq!(
        request.query("X-Amz-SignedHeaders").as_deref(),
        Some("content-md5;host;if-none-match;x-amz-checksum-sha256;x-amz-meta-sha256")
    );
    assert!(
        request
            .query("X-Amz-Credential")
            .unwrap()
            .starts_with("example-access/")
    );
    assert!(request.query("X-Amz-Signature").is_some());
}

#[test]
fn a_put_refused_because_an_object_is_there_is_not_an_error() {
    let (endpoint, server) = serve("HTTP/1.1 412 Precondition Failed\r\ncontent-length: 0");
    let put = store(&endpoint).put_new(KEY, CONTENT, sha256(), md5()).unwrap();
    assert_eq!(put, Put::Exists);
    server.join().unwrap();
}

#[test]
fn a_head_asks_for_the_stores_checksum_and_reads_what_verifies() {
    let (endpoint, server) = serve(
        "HTTP/1.1 200 OK\r\ncontent-length: 10\r\netag: \"e2b72e31325eeae89f73da718c5e01f6\"\r\n\
         x-amz-checksum-sha256: HrpNvZz89ZSpqZw/otqbUPBYmdchqn6CeVeT14wOeQQ=\r\n\
         x-amz-meta-sha256: abc\r\nX-Amz-Meta-Sha256: def\r\n\
         last-modified: Tue, 06 Jan 2026 12:00:00 GMT",
    );
    let head = store(&endpoint).head(KEY).unwrap();
    assert_eq!(
        head,
        Head {
            length: Some(10),
            etag: Some("\"e2b72e31325eeae89f73da718c5e01f6\"".to_owned()),
            checksum_sha256: Some("HrpNvZz89ZSpqZw/otqbUPBYmdchqn6CeVeT14wOeQQ=".to_owned()),
            stated_sha256: vec!["abc".to_owned(), "def".to_owned()],
            last_modified: Some(UtcNanos::from_nanos(1_767_700_800_000_000_000)),
        }
    );
    let request = server.join().unwrap();
    assert!(
        request
            .line
            .starts_with(&format!("HEAD /example-originals/{KEY}?")),
        "{request:?}"
    );
    assert_eq!(request.header("x-amz-checksum-mode"), Some("ENABLED"));
    assert_eq!(
        request.query("X-Amz-SignedHeaders").as_deref(),
        Some("host;x-amz-checksum-mode")
    );
}

#[test]
fn a_head_without_a_checksum_or_metadata_reads_as_none() {
    let (endpoint, server) = serve("HTTP/1.1 200 OK\r\ncontent-length: 10\r\nlast-modified: yesterday");
    let head = store(&endpoint).head(KEY).unwrap();
    assert_eq!(
        head,
        Head {
            length: Some(10),
            ..Head::default()
        }
    );
    server.join().unwrap();
}

#[test]
fn an_error_status_is_an_error_without_the_signed_url() {
    for answer in [
        "HTTP/1.1 403 Forbidden\r\ncontent-length: 0",
        "HTTP/1.1 503 Slow Down\r\ncontent-length: 0",
    ] {
        let (endpoint, server) = serve(answer);
        let error = store(&endpoint)
            .put_new(KEY, CONTENT, sha256(), md5())
            .unwrap_err();
        server.join().unwrap();
        assert!(matches!(error, BucketError::Status(403 | 503)), "{error:?}");
        assert!(!error.to_string().contains("Signature"), "{error}");
    }
    let (endpoint, server) = serve("HTTP/1.1 404 Not Found\r\ncontent-length: 0");
    assert_eq!(store(&endpoint).head(KEY), Err(BucketError::Status(404)));
    server.join().unwrap();
}

#[test]
fn a_store_that_does_not_answer_is_an_error_without_the_signed_url() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let error = store(&endpoint).head(KEY).unwrap_err();
    assert!(matches!(error, BucketError::Request(_)), "{error:?}");
    assert!(!error.to_string().contains("Signature"), "{error}");
}

#[test]
fn an_endpoint_with_credentials_a_query_or_no_host_is_refused() {
    for endpoint in [
        "https://user:secret@storage.example.com",
        "https://storage.example.com/?token=1",
        "https://storage.example.com/#x",
        "ftp://storage.example.com",
        "storage.example.com",
    ] {
        let error = S3::new(
            endpoint,
            "example-originals",
            "us-east-1",
            ("a".to_owned(), "b".to_owned()),
            Duration::from_secs(1),
        )
        .unwrap_err();
        assert!(matches!(error, BucketError::Endpoint(_)), "{endpoint}: {error:?}");
        assert!(!error.to_string().contains("secret"), "{error}");
    }
}
