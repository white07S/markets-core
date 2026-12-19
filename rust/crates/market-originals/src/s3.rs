//! The bucket originals are uploaded to: the port the uploader writes through, and its
//! implementation for an S3-compatible store.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use market_core::{Sha256, UtcNanos};
use rusty_s3::{Bucket as S3Bucket, Credentials, S3Action, UrlStyle};

use crate::verify::{Head, Md5};

/// What a conditional PUT did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    /// It wrote the object.
    Created,
    /// An object was under the key already, and was left as it is (412 Precondition Failed).
    Exists,
}

/// Why a request to the bucket failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BucketError {
    /// The endpoint is not an http or https URL with a host, and without credentials, a query
    /// or a fragment.
    Endpoint(String),
    /// The store answered with this error status.
    Status(u16),
    /// The request failed: how, never with its URL (a signed URL carries a signature).
    Request(String),
}

impl BucketError {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ureq's error is non-exhaustive; any other failure is described without its details"
    )]
    fn of(error: &ureq::Error) -> Self {
        match error {
            ureq::Error::StatusCode(status) => Self::Status(*status),
            ureq::Error::Timeout(_) => Self::Request("timed out".to_owned()),
            ureq::Error::Io(error) => Self::Request(format!("input/output: {}", error.kind())),
            ureq::Error::HostNotFound => Self::Request("host not found".to_owned()),
            ureq::Error::ConnectionFailed => Self::Request("connection failed".to_owned()),
            _ => Self::Request("the request failed".to_owned()),
        }
    }
}

impl fmt::Display for BucketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Endpoint(what) => write!(f, "S3 endpoint: {what}"),
            Self::Status(status) => write!(f, "S3 answered with status {status}"),
            Self::Request(what) => write!(f, "S3 request: {what}"),
        }
    }
}

impl std::error::Error for BucketError {}

/// The bucket originals go to, written only by conditional PUTs: an object, once there, is
/// never replaced.
pub trait Bucket {
    /// Writes `bytes` to `key` unless an object is there. The store is given the bytes'
    /// SHA-256 to check (`x-amz-checksum-sha256`) and their MD5 (`Content-MD5`), so bytes that
    /// changed on the way are refused, and the object carries the SHA-256 as metadata
    /// (`x-amz-meta-sha256`, lower-case hexadecimal).
    ///
    /// # Errors
    /// The store refused the PUT (other than for an object already there), or did not answer.
    fn put_new(&mut self, key: &str, bytes: &[u8], sha256: Sha256, md5: Md5) -> Result<Put, BucketError>;

    /// What the store says of the object at `key`, with the SHA-256 it keeps, if any.
    ///
    /// # Errors
    /// No object, or the store did not answer.
    fn head(&mut self, key: &str) -> Result<Head, BucketError>;
}

/// How long a signed request stays valid: long enough for one upload to start.
const SIGNED_FOR: Duration = Duration::from_secs(300);

/// An S3-compatible bucket, addressed by path (`<endpoint>/<bucket>/<key>`), with requests
/// signed by AWS Signature Version 4 in the query string. Every header the request depends on
/// (the checksums, the metadata, the condition) is among the signed ones.
pub struct S3 {
    bucket: S3Bucket,
    credentials: Credentials,
    agent: ureq::Agent,
}

impl fmt::Debug for S3 {
    /// Never the credentials.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3")
            .field("bucket", &self.bucket.name())
            .finish_non_exhaustive()
    }
}

impl S3 {
    /// The bucket `bucket` at `endpoint` in `region`, written with the given keys (access key
    /// id, secret); each request gives up after `timeout`.
    ///
    /// # Errors
    /// [`BucketError::Endpoint`] when `endpoint` is not an http or https URL with a host, or has
    /// credentials, a query or a fragment.
    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        credentials: (String, String),
        timeout: Duration,
    ) -> Result<Self, BucketError> {
        let url = endpoint
            .parse::<url::Url>()
            .map_err(|_| BucketError::Endpoint("not a URL".to_owned()))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(BucketError::Endpoint(
                "use a URL without credentials, query or fragment".to_owned(),
            ));
        }
        let bucket = S3Bucket::new(url, UrlStyle::Path, bucket.to_owned(), region.to_owned())
            .map_err(|_| BucketError::Endpoint("needs an http or https scheme and a host".to_owned()))?;
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .build()
            .new_agent();
        Ok(Self {
            bucket,
            credentials: Credentials::new(credentials.0, credentials.1),
            agent,
        })
    }
}

impl Bucket for S3 {
    fn put_new(&mut self, key: &str, bytes: &[u8], sha256: Sha256, md5: Md5) -> Result<Put, BucketError> {
        let headers = [
            ("content-md5", STANDARD.encode(md5)),
            ("if-none-match", "*".to_owned()),
            ("x-amz-checksum-sha256", STANDARD.encode(sha256.as_bytes())),
            ("x-amz-meta-sha256", sha256.to_string()),
        ];
        let mut action = self.bucket.put_object(Some(&self.credentials), key);
        for (name, value) in &headers {
            action.headers_mut().insert(*name, value.as_str());
        }
        let url = action.sign(SIGNED_FOR);
        let mut request = self.agent.put(url.as_str());
        for (name, value) in &headers {
            request = request.header(*name, value.as_str());
        }
        match request.send(bytes) {
            Ok(_) => Ok(Put::Created),
            Err(ureq::Error::StatusCode(412)) => Ok(Put::Exists),
            Err(error) => Err(BucketError::of(&error)),
        }
    }

    fn head(&mut self, key: &str) -> Result<Head, BucketError> {
        let mut action = self.bucket.head_object(Some(&self.credentials), key);
        action.headers_mut().insert("x-amz-checksum-mode", "ENABLED");
        let url = action.sign(SIGNED_FOR);
        let response = self
            .agent
            .head(url.as_str())
            .header("x-amz-checksum-mode", "ENABLED")
            .call()
            .map_err(|error| BucketError::of(&error))?;
        let headers = response.headers();
        let text = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        Ok(Head {
            length: text("content-length").and_then(|length| length.parse().ok()),
            etag: text("etag"),
            checksum_sha256: text("x-amz-checksum-sha256"),
            stated_sha256: headers
                .get_all("x-amz-meta-sha256")
                .iter()
                .map(|value| value.to_str().map_or_else(|_| String::new(), str::to_owned))
                .collect(),
            last_modified: text("last-modified").and_then(|date| http_date(&date)),
        })
    }
}

/// An HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`), if `text` is one.
fn http_date(text: &str) -> Option<UtcNanos> {
    let at = jiff::fmt::rfc2822::DateTimeParser::new()
        .parse_timestamp(text)
        .ok()?;
    i64::try_from(at.as_nanosecond()).ok().map(UtcNanos::from_nanos)
}

#[cfg(test)]
mod tests {
    use super::http_date;

    #[test]
    fn last_modified_is_read_as_an_http_date() {
        assert_eq!(
            http_date("Tue, 06 Jan 2026 12:00:00 GMT").map(|at| at.nanos()),
            Some(1_767_700_800_000_000_000)
        );
        assert_eq!(http_date("2026-01-06T12:00:00Z"), None);
        assert_eq!(http_date(""), None);
    }
}
