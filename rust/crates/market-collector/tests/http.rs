//! The HTTP client against a scripted server on the loopback interface (127.0.0.1, a port the
//! system picks); nothing leaves the machine.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    reason = "test helpers outside #[test] functions; a failed unwrap or index is a failed test"
)]

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use market_collector::{Http, HttpLimits};
use market_ingest::HttpGet;

/// Serves one scripted reply per connection, in order, and sends back each request's head.
fn serve(replies: Vec<Vec<u8>>) -> (String, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (heads, received) = mpsc::channel();
    // Detached on purpose: it ends when its replies are sent, or with the test process.
    thread::spawn(move || {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            heads.send(read_head(&stream)).ok();
            if !reply.is_empty() {
                stream.write_all(&reply).ok();
            }
            if reply.is_empty() {
                // Say nothing until the client gives up.
                thread::sleep(Duration::from_secs(5));
            }
        }
    });
    (base, received)
}

fn read_head(stream: &TcpStream) -> String {
    let mut reader = BufReader::new(stream);
    let mut head = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
            return head;
        }
        head.push_str(&line);
    }
}

fn reply(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for header in headers {
        reply.push_str(header);
        reply.push_str("\r\n");
    }
    reply.push_str("\r\n");
    let mut reply = reply.into_bytes();
    reply.extend_from_slice(body);
    reply
}

fn http(read: Duration) -> Http {
    Http::new(
        "example-collector/1.0 (+https://example.com/contact)",
        HttpLimits {
            read,
            total: read.saturating_mul(4),
            ..HttpLimits::default()
        },
    )
}

#[test]
fn a_body_is_returned_as_sent_after_a_redirect_with_the_user_agent() {
    let (base, heads) = serve(vec![
        reply("302 Found", &["Location: /file.csv.gz", "Content-Length: 0"], b""),
        reply(
            "200 OK",
            &["Content-Length: 4", "Content-Encoding: gzip"],
            b"\x1f\x8b\x08\x00",
        ),
    ]);
    let body = http(Duration::from_secs(10))
        .get(&format!("{base}/start?sig=secret"))
        .unwrap();
    assert_eq!(body, b"\x1f\x8b\x08\x00", "kept as sent, not decompressed");
    let first = heads.recv().unwrap();
    assert!(first.starts_with("GET /start?sig=secret HTTP/1.1\r\n"), "{first}");
    assert!(
        first
            .to_ascii_lowercase()
            .contains("user-agent: example-collector/1.0 (+https://example.com/contact)\r\n"),
        "{first}"
    );
    assert!(heads.recv().unwrap().starts_with("GET /file.csv.gz "));
}

#[test]
fn an_error_status_is_an_error_without_the_query() {
    let (base, _heads) = serve(vec![reply("403 Forbidden", &["Content-Length: 0"], b"")]);
    let error = http(Duration::from_secs(10))
        .get(&format!("{base}/f?sig=secret"))
        .unwrap_err();
    assert!(error.0.contains("HTTP status 403"), "{error}");
    assert!(error.0.ends_with("/f: HTTP status 403"), "{error}");
    assert!(!error.0.contains("secret"), "{error}");
}

#[test]
fn a_body_shorter_than_announced_is_refused() {
    let (base, _heads) = serve(vec![reply("200 OK", &["Content-Length: 10"], b"12345")]);
    let error = http(Duration::from_secs(10))
        .get(&format!("{base}/f?sig=secret"))
        .unwrap_err();
    // ureq notices the connection closing early; the client's own length check is the
    // second guard, for a reader that would not.
    assert!(
        error.0.contains("unexpected end of file") || error.0.contains("announced"),
        "{error}"
    );
    assert!(error.0.starts_with(&format!("GET {base}/f: ")), "{error}");
    assert!(!error.0.contains("secret"), "{error}");
}

#[test]
fn a_silent_server_times_out() {
    // The one test that waits on the wall clock: a real socket's read time-out.
    let (base, _heads) = serve(vec![Vec::new()]);
    let error = http(Duration::from_millis(200))
        .get(&format!("{base}/f?sig=secret"))
        .unwrap_err();
    assert!(error.0.contains("timed out"), "{error}");
    assert!(!error.0.contains("secret"), "{error}");
}
