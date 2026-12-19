//! The HTTP client behind the DMD adapter's [`HttpGet`] port.

use std::time::Duration;

use market_ingest::{HttpError, HttpGet};

/// The time-outs and the size limit of every request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpLimits {
    /// To resolve the host and open the connection.
    pub connect: Duration,
    /// Between two reads of the response; a server that stalls longer is given up on.
    pub read: Duration,
    /// For the whole request, redirects and body included.
    pub total: Duration,
    /// The largest body accepted.
    pub max_body: u64,
}

impl Default for HttpLimits {
    /// 30 s to connect, 120 s between reads (as the Python collector), 10 minutes in all, and
    /// 1 GiB, far above a feed's largest daily archive.
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(30),
            read: Duration::from_secs(120),
            total: Duration::from_secs(600),
            max_body: 1 << 30,
        }
    }
}

/// A blocking HTTP client: follows redirects, sends its user agent, accepts only `200 OK`, keeps a
/// response's bytes as sent (no decompression), and refuses a body shorter than its
/// `Content-Length` (bytes sent beyond it are not read).
/// Cloning shares the connection pool.
#[derive(Debug, Clone)]
pub struct Http {
    agent: ureq::Agent,
    no_redirects: ureq::Agent,
    max_body: u64,
}

impl Http {
    /// A client sending `user_agent`, within `limits`.
    #[must_use]
    pub fn new(user_agent: &str, limits: HttpLimits) -> Self {
        let config = |redirects: u32| {
            ureq::Agent::config_builder()
                .user_agent(user_agent)
                .timeout_connect(Some(limits.connect))
                // `read` bounds each silence, not a phase: a long download that keeps receiving
                // is limited only by `total`.
                .timeout_per_read(Some(limits.read))
                .timeout_global(Some(limits.total))
                .http_status_as_error(true)
                .max_redirects(redirects)
                .build()
        };
        Self {
            agent: config(10).into(),
            // A redirect keeps every header but a few standard ones: a POST's credential, in a
            // header of its own, would go to wherever the server points.
            no_redirects: config(0).into(),
            max_body: limits.max_body,
        }
    }
}

/// A URL without its query string or fragment, which for a signed link are a credential.
fn shown(url: &str) -> String {
    match url.parse::<http::Uri>() {
        // Host and port, never the whole authority, which may hold a user and password.
        Ok(uri) => format!(
            "{}://{}{}{}",
            uri.scheme_str().unwrap_or("?"),
            uri.host().unwrap_or("?"),
            uri.port_u16().map(|port| format!(":{port}")).unwrap_or_default(),
            uri.path()
        ),
        Err(_) => "an invalid URL".to_owned(),
    }
}

/// What went wrong, in words that never quote the URL.
fn describe(error: &ureq::Error) -> String {
    match error {
        ureq::Error::StatusCode(code) => format!("HTTP status {code}"),
        ureq::Error::Timeout(which) => format!("timed out ({which})"),
        ureq::Error::BadUri(_) => "invalid URL".to_owned(),
        ureq::Error::Io(io) => format!("I/O: {}", io.kind()),
        ureq::Error::HostNotFound => "host not found".to_owned(),
        ureq::Error::ConnectionFailed => "connection failed".to_owned(),
        ureq::Error::TooManyRedirects => "too many redirects".to_owned(),
        ureq::Error::BodyExceedsLimit(limit) => format!("body larger than {limit} bytes"),
        // A protocol error can quote what the server sent, a redirect's `Location` with a
        // signed query included; only its kind is shown.
        ureq::Error::Protocol(_) => "protocol error (malformed response or redirect)".to_owned(),
        ureq::Error::Tls(error) => format!("TLS: {error}"),
        ureq::Error::Rustls(error) => format!("TLS: {error}"),
        // The rest concern this client's configuration or a proxy, not the feed; they are
        // described by kind only, since some quote a URL.
        ureq::Error::Http(_)
        | ureq::Error::RedirectFailed
        | ureq::Error::InvalidProxyUrl
        | ureq::Error::Pem(_)
        | ureq::Error::RequireHttpsOnly(_)
        | ureq::Error::LargeResponseHeader(..)
        | ureq::Error::ConnectProxyFailed(_)
        | ureq::Error::TlsRequired
        | ureq::Error::Other(_) => "request refused by the client".to_owned(),
        // `ureq::Error` is non-exhaustive: a variant added in a later version.
        _ => "request failed".to_owned(),
    }
}

impl Http {
    /// Posts `body` as JSON to `url` with the extra `headers` (a credential among them, never
    /// shown in an error) and returns the body of a `200 OK`, within the client's limits. A
    /// redirect is not followed: it is an error, so the headers go to `url`'s host only.
    ///
    /// # Errors
    /// The request failed or the answer is not a `200 OK`; the message never quotes a header,
    /// a query or a credential.
    pub fn post_json(&self, url: &str, body: &[u8], headers: &[(&str, &str)]) -> Result<Vec<u8>, HttpError> {
        let fail = |what: String| HttpError(format!("POST {}: {what}", shown(url)));
        let mut request = self
            .no_redirects
            .post(url)
            .header("Content-Type", "application/json");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let mut response = request.send(body).map_err(|error| fail(describe(&error)))?;
        let status = response.status().as_u16();
        if status != 200 {
            return Err(fail(format!("HTTP status {status}, not 200")));
        }
        response
            .body_mut()
            .with_config()
            .limit(self.max_body)
            .read_to_vec()
            .map_err(|error| fail(describe(&error)))
    }
}

impl HttpGet for Http {
    fn get(&self, url: &str) -> Result<Vec<u8>, HttpError> {
        let fail = |what: String| HttpError(format!("GET {}: {what}", shown(url)));
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|error| fail(describe(&error)))?;
        // Only a whole file will do: any other success (206 Partial Content above all, whose
        // length matches its range) would be kept as an original that is not the file.
        let status = response.status().as_u16();
        if status != 200 {
            return Err(fail(format!("HTTP status {status}, not 200")));
        }
        let announced = response.body().content_length();
        let body = response
            .body_mut()
            .with_config()
            .limit(self.max_body)
            .read_to_vec()
            .map_err(|error| fail(describe(&error)))?;
        let received = u64::try_from(body.len()).unwrap_or(u64::MAX);
        match announced {
            Some(length) if length != received => Err(fail(format!(
                "body of {received} bytes where {length} were announced"
            ))),
            Some(_) | None => Ok(body),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::shown;

    #[test]
    fn a_shown_url_has_no_query_or_fragment() {
        assert_eq!(
            shown("https://bucket.example.com/a/f.csv?X-Sig=secret#frag"),
            "https://bucket.example.com/a/f.csv"
        );
        assert_eq!(
            shown("http://user:pw@127.0.0.1:8080/f?k=v"),
            "http://127.0.0.1:8080/f"
        );
        assert_eq!(shown("not a url ?sig=secret"), "an invalid URL");
    }
}
