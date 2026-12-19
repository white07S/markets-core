//! Where a release's files are fetched from: the bucket `markets-archive` uploads them to.

use std::fmt;
use std::time::Duration;

use rusty_s3::{Bucket, Credentials, S3Action, UrlStyle};

/// The objects of a bucket, read by key and version.
pub trait Objects {
    /// Why an object could not be read.
    type Error: std::error::Error + Send + Sync + 'static;

    /// The bytes of version `version` of the object `key`, or of its current version when
    /// `version` is `None`. A version is what the release recorded as retained: a newer
    /// version or a delete marker above it must not change what is read.
    ///
    /// # Errors
    /// The object or that version does not exist, is longer than `limit` bytes, or could not
    /// be read.
    fn get(&mut self, key: &str, version: Option<&str>, limit: u64) -> Result<Vec<u8>, Self::Error>;
}

/// How long a signed request stays valid: long enough for one object's download to start.
const SIGNED_FOR: Duration = Duration::from_secs(300);

/// An S3-compatible bucket, addressed by path (`<endpoint>/<bucket>/<key>`), read with signed
/// GET requests (AWS Signature Version 4), of one version (`?versionId=`) when asked.
pub struct S3 {
    bucket: Bucket,
    credentials: Credentials,
    agent: ureq::Agent,
}

/// Why an S3 request failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S3Error {
    /// The endpoint is not an http or https URL with a host.
    Endpoint(String),
    /// The store answered with this error status.
    Status(u16),
    /// The request failed: how, never with its URL (a signed URL carries a signature).
    Request(String),
}

impl S3Error {
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "ureq's error is non-exhaustive; any other failure is described without its details"
    )]
    fn of(error: &ureq::Error) -> Self {
        match error {
            ureq::Error::StatusCode(status) => Self::Status(*status),
            ureq::Error::Timeout(_) => Self::Request("timed out".to_owned()),
            ureq::Error::Io(error) => Self::Request(format!("input/output: {}", error.kind())),
            ureq::Error::BodyExceedsLimit(limit) => {
                Self::Request(format!("the object is longer than {limit} bytes"))
            }
            ureq::Error::HostNotFound => Self::Request("host not found".to_owned()),
            ureq::Error::ConnectionFailed => Self::Request("connection failed".to_owned()),
            _ => Self::Request("the request failed".to_owned()),
        }
    }
}

impl fmt::Display for S3Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Endpoint(what) => write!(f, "S3 endpoint: {what}"),
            Self::Status(status) => write!(f, "S3 answered with status {status}"),
            Self::Request(what) => write!(f, "S3 request: {what}"),
        }
    }
}

impl std::error::Error for S3Error {}

impl S3 {
    /// The bucket `bucket` at `endpoint` in `region`, read with the given keys; each request
    /// gives up after `timeout`.
    ///
    /// # Errors
    /// [`S3Error::Endpoint`] when `endpoint` is not an http or https URL with a host.
    pub fn new(
        endpoint: &str,
        bucket: &str,
        region: &str,
        credentials: (String, String),
        timeout: Duration,
    ) -> Result<Self, S3Error> {
        let url = endpoint
            .parse::<url::Url>()
            .map_err(|_| S3Error::Endpoint("not a URL".to_owned()))?;
        let bucket = Bucket::new(url, UrlStyle::Path, bucket.to_owned(), region.to_owned())
            .map_err(|_| S3Error::Endpoint("needs an http or https scheme and a host".to_owned()))?;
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

impl Objects for S3 {
    type Error = S3Error;

    fn get(&mut self, key: &str, version: Option<&str>, limit: u64) -> Result<Vec<u8>, S3Error> {
        let mut action = self.bucket.get_object(Some(&self.credentials), key);
        if let Some(version) = version {
            action.query_mut().insert("versionId", version);
        }
        let url = action.sign(SIGNED_FOR);
        let mut response = self
            .agent
            .get(url.as_str())
            .call()
            .map_err(|error| S3Error::of(&error))?;
        response
            .body_mut()
            .with_config()
            .limit(limit)
            .read_to_vec()
            .map_err(|error| S3Error::of(&error))
    }
}
