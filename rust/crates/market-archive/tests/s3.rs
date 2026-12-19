//! The S3 adapter against a fake store on 127.0.0.1: a signed GET by path, of one version when
//! asked, the body returned whole, an error status or an object over the limit refused, and no
//! signature in an error.
#![allow(
    clippy::unwrap_used,
    reason = "fixtures outside #[test] functions; a failed unwrap is a failed test"
)]

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::thread;
use std::time::Duration;

use market_archive::{Objects, S3, S3Error};

/// Serves one request with `status` and `body`, and returns the request's head.
fn serve(status: &'static str, body: &'static [u8]) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let handle = thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut head = String::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
            head.push_str(&line);
        }
        let mut stream = stream;
        write!(
            stream,
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
        head
    });
    (endpoint, handle)
}

fn store(endpoint: &str) -> S3 {
    S3::new(
        endpoint,
        "example-archive",
        "us-east-1",
        ("example-access".to_owned(), "example-secret".to_owned()),
        Duration::from_secs(5),
    )
    .unwrap()
}

#[test]
fn an_object_is_read_with_a_signed_get_by_path() {
    let (endpoint, server) = serve("200 OK", b"parquet bytes");
    let bytes = store(&endpoint).get("archive/data/x.parquet", None, 13).unwrap();
    assert_eq!(bytes, b"parquet bytes");
    let head = server.join().unwrap();
    let request = head.lines().next().unwrap();
    assert!(
        request.starts_with("GET /example-archive/archive/data/x.parquet?"),
        "{request}"
    );
    assert!(request.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"), "{request}");
    assert!(request.contains("X-Amz-Credential=example-access"), "{request}");
    assert!(request.contains("X-Amz-Signature="), "{request}");
}

#[test]
fn a_version_is_read_by_its_id_in_the_signed_query() {
    let (endpoint, server) = serve("200 OK", b"parquet bytes");
    let bytes = store(&endpoint)
        .get(
            "archive/data/x.parquet",
            Some("3HL4kqtJlcpXroDTDmJ+rmSpXd3dIbrHY"),
            13,
        )
        .unwrap();
    assert_eq!(bytes, b"parquet bytes");
    let head = server.join().unwrap();
    let request = head.lines().next().unwrap();
    assert!(
        request.starts_with("GET /example-archive/archive/data/x.parquet?"),
        "{request}"
    );
    // Signed with the rest of the query, and escaped.
    assert!(
        request.contains("versionId=3HL4kqtJlcpXroDTDmJ%2BrmSpXd3dIbrHY"),
        "{request}"
    );
    assert!(request.contains("X-Amz-Signature="), "{request}");
}

#[test]
fn an_error_status_is_refused_without_the_signed_url() {
    let (endpoint, server) = serve("404 Not Found", b"");
    let error = store(&endpoint)
        .get("archive/data/missing.parquet", None, 10)
        .unwrap_err();
    server.join().unwrap();
    assert_eq!(error, S3Error::Status(404));
    assert!(!error.to_string().contains("Signature"));
}

#[test]
fn an_object_over_the_limit_is_refused() {
    let (endpoint, server) = serve("200 OK", b"longer than expected");
    let error = store(&endpoint)
        .get("archive/data/x.parquet", None, 4)
        .unwrap_err();
    server.join().unwrap();
    assert!(
        matches!(&error, S3Error::Request(what) if what.contains("longer than 4 bytes")),
        "{error}"
    );
}

#[test]
fn an_endpoint_that_is_not_a_url_is_refused() {
    let refused = S3::new(
        "example.com",
        "example-archive",
        "us-east-1",
        ("a".to_owned(), "b".to_owned()),
        Duration::from_secs(1),
    );
    assert!(matches!(refused, Err(S3Error::Endpoint(_))));
}
