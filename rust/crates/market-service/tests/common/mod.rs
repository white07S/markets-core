//! What the engine's tests and drills share: a stand-in DMD feed on the loopback interface, a
//! database of their own on the test server, the engine's settings, and HTTP and polling helpers.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test helpers, each test binary uses some of them; a failure is a failed test"
)]

use std::env;
use std::net::TcpListener;
use std::path::Path;
use std::sync::Mutex;
use std::thread;
use std::time::Duration;

use market_collector::Stop;
use market_service::Settings;
use postgres::{Client, NoTls};

/// The stand-in feed's files: the Compose smoke test's.
pub(crate) const PRE: (&str, &str) = (
    "XLON-pre-2026-01-05T10_00.csv",
    include_str!("../../../../../ci/smoke/feed/XLON-pre-2026-01-05T10_00.csv"),
);
pub(crate) const POST: (&str, &str) = (
    "XLON-post-2026-01-05T10_01.csv",
    include_str!("../../../../../ci/smoke/feed/XLON-post-2026-01-05T10_01.csv"),
);

/// The day the stand-in feed's files are for.
pub(crate) const DAY: &str = "2026-01-05";

/// The pre-trade file of the minute `10:<minute>`: [`PRE`]'s rows moved to that minute, so
/// every such file has the same length.
pub(crate) fn pre_minute(minute: u32) -> (String, String) {
    assert!((1..60).contains(&minute), "a minute after 10:00");
    let name = PRE.0.replace("T10_00", &format!("T10_{minute:02}"));
    let text = PRE.1.replace("T10:00:", &format!("T10:{minute:02}:"));
    (name, text)
}

/// Data rows of a file (its lines but the header).
pub(crate) fn rows(text: &str) -> i64 {
    i64::try_from(text.lines().count() - 1).unwrap()
}

/// The roles the store's migration creates, cluster-wide.
pub(crate) const ROLES: [&str; 4] = [
    "markets_ingest",
    "markets_read",
    "markets_publish",
    "markets_evict",
];

/// A port nothing listens on (just now).
pub(crate) fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The engine's settings for the feed at `feed`: both LSE feeds, a round a second.
pub(crate) fn settings(feed: &str, originals: &Path, port: u16, database: postgres::Config) -> Settings {
    let text = format!(
        "[database]\nurl = \"postgresql://127.0.0.1/markets\"\n\
         [collector]\nfeeds = [\"lse-pre\", \"lse-post\"]\nround_seconds = 1\ndmd_url = \"{feed}\"\n\
         [originals]\ndir = \"{}\"\n\
         [names]\nopenfigi_url = \"http://127.0.0.1:9/v3/mapping\"\n\
         [engine]\nport = {port}\n",
        originals.display()
    );
    let mut settings = Settings::parse(&text, Path::new("/"), None, |_| None).unwrap();
    settings.database = database;
    settings
}

/// `GET` on the engine: the status and the body.
pub(crate) fn get(port: u16, path: &str) -> Option<(u16, String)> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_global(Some(Duration::from_secs(10)))
        .build()
        .into();
    let mut response = agent.get(format!("http://127.0.0.1:{port}{path}")).call().ok()?;
    let status = response.status().as_u16();
    Some((status, response.body_mut().read_to_string().ok()?))
}

/// Polls `check` every 100 ms for up to `seconds`.
pub(crate) fn eventually<T>(seconds: u64, what: &str, mut check: impl FnMut() -> Option<T>) -> T {
    for _ in 0..seconds * 10 {
        if let Some(value) = check() {
            return value;
        }
        thread::sleep(Duration::from_millis(100));
    }
    panic!("{what}: not within {seconds} s");
}

/// A stand-in for the DMD API, as `ci/smoke/feed_server.py`: the catalogue, a download link per
/// file, and the files. A test publishes files while it runs.
#[derive(Default)]
pub(crate) struct Feed {
    files: Mutex<Vec<(String, Vec<u8>)>>,
}

impl Feed {
    /// A feed listing `files`, by name and text.
    pub(crate) fn new<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let feed = Self::default();
        for (name, text) in files {
            feed.publish(name, text.as_bytes());
        }
        feed
    }

    /// Lists one more file.
    pub(crate) fn publish(&self, name: &str, bytes: &[u8]) {
        self.files.lock().unwrap().push((name.to_owned(), bytes.to_vec()));
    }

    /// The bytes of a listed file.
    pub(crate) fn bytes(&self, name: &str) -> Vec<u8> {
        let files = self.files.lock().unwrap();
        files.iter().find(|(file, _)| file == name).unwrap().1.clone()
    }

    /// Answers on `server` until `stop`.
    pub(crate) fn serve(&self, server: &tiny_http::Server, stop: &Stop) {
        let address = server.server_addr().to_ip().unwrap();
        while !stop.wait(Duration::ZERO) {
            let Ok(Some(request)) = server.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            let url = request.url().to_owned();
            let files = self.files.lock().unwrap().clone();
            let body = if url == "/api/web/files" {
                let entries = |prefix: &str| {
                    files
                        .iter()
                        .filter(|(name, _)| name.starts_with(prefix))
                        .map(|(name, _)| {
                            format!(r#"{{"fileName":"{name}","fileKey":"{name}","fileDate":"{DAY}"}}"#)
                        })
                        .collect::<Vec<_>>()
                        .join(",")
                };
                format!(
                    r#"{{"result":{{"initialPayloadResponse":{{"fileDetails":{{"LSE Pre-Trade Documents":[{}],"LSE Post-Trade Documents":[{}]}}}}}}}}"#,
                    entries("XLON-pre-"),
                    entries("XLON-post-")
                )
                .into_bytes()
            } else if let Some(name) = url.strip_prefix("/api/web/download?fileName=") {
                format!(r#"{{"result":{{"preSignedUrl":"http://{address}/blob/{name}"}}}}"#).into_bytes()
            } else if let Some(name) = url.strip_prefix("/blob/") {
                files
                    .iter()
                    .find(|(file, _)| file == name)
                    .map(|(_, bytes)| bytes.clone())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let status = if body.is_empty() { 404 } else { 200 };
            let _ = request.respond(tiny_http::Response::from_data(body).with_status_code(status));
        }
    }
}

/// A stand-in for an S3-compatible bucket, `example-originals`, as a store that keeps no SHA-256
/// of its own: a PUT whose `Content-MD5` matches its body is stored, unless `If-None-Match: *`
/// finds an object there (412); a HEAD answers the length, the MD5 as ETag, the metadata and
/// Last-Modified. Signatures are not checked (`market-originals`' `tests/s3.rs` checks them).
#[derive(Default)]
pub(crate) struct ObjectStore {
    objects: Mutex<std::collections::BTreeMap<String, Stored>>,
}

/// An object's bytes and its `x-amz-meta-sha256`.
type Stored = (Vec<u8>, Option<String>);

impl ObjectStore {
    /// The bucket's name.
    pub(crate) const BUCKET: &'static str = "example-originals";

    /// The bytes of the object at `key`.
    pub(crate) fn object(&self, key: &str) -> Option<Vec<u8>> {
        self.objects
            .lock()
            .unwrap()
            .get(key)
            .map(|(bytes, _)| bytes.clone())
    }

    /// Every key, in order.
    pub(crate) fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().keys().cloned().collect()
    }

    /// Answers on `server` until `stop`.
    pub(crate) fn serve(&self, server: &tiny_http::Server, stop: &Stop) {
        use base64::Engine;
        use md5::Digest;
        while !stop.wait(Duration::ZERO) {
            let Ok(Some(mut request)) = server.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            let header = |request: &tiny_http::Request, name: &str| {
                request
                    .headers()
                    .iter()
                    .find(|header| header.field.as_str().as_str().eq_ignore_ascii_case(name))
                    .map(|header| header.value.as_str().to_owned())
            };
            let path = request.url().split('?').next().unwrap_or_default().to_owned();
            let Some(key) = path
                .strip_prefix(&format!("/{}/", Self::BUCKET))
                .map(str::to_owned)
            else {
                let _ = request.respond(tiny_http::Response::empty(404));
                continue;
            };
            let method = request.method().clone();
            let response = if method == tiny_http::Method::Put {
                let mut body = Vec::new();
                request.as_reader().read_to_end(&mut body).unwrap();
                let md5 = base64::engine::general_purpose::STANDARD.encode(md5::Md5::digest(&body));
                let mut objects = self.objects.lock().unwrap();
                if header(&request, "content-md5") != Some(md5) {
                    tiny_http::Response::from_data(Vec::new()).with_status_code(400)
                } else if header(&request, "if-none-match").as_deref() == Some("*")
                    && objects.contains_key(&key)
                {
                    tiny_http::Response::from_data(Vec::new()).with_status_code(412)
                } else {
                    objects.insert(key, (body, header(&request, "x-amz-meta-sha256")));
                    tiny_http::Response::from_data(Vec::new())
                }
            } else if method == tiny_http::Method::Head {
                match self.objects.lock().unwrap().get(&key) {
                    Some((bytes, stated)) => {
                        let etag = md5::Md5::digest(bytes)
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<String>();
                        let mut response = tiny_http::Response::from_data(bytes.clone())
                            .with_header(
                                tiny_http::Header::from_bytes("ETag", format!("\"{etag}\"")).unwrap(),
                            )
                            .with_header(
                                tiny_http::Header::from_bytes(
                                    "Last-Modified",
                                    "Tue, 06 Jan 2026 12:00:00 GMT",
                                )
                                .unwrap(),
                            );
                        if let Some(stated) = stated {
                            response = response.with_header(
                                tiny_http::Header::from_bytes("x-amz-meta-sha256", stated.as_str()).unwrap(),
                            );
                        }
                        response
                    }
                    None => tiny_http::Response::from_data(Vec::new()).with_status_code(404),
                }
            } else {
                tiny_http::Response::from_data(Vec::new()).with_status_code(405)
            };
            let _ = request.respond(response);
        }
    }

    /// `[s3]` for this bucket at `server`.
    pub(crate) fn settings(server: &tiny_http::Server) -> market_service::S3Settings {
        market_service::S3Settings {
            endpoint: format!("http://{}", server.server_addr().to_ip().unwrap()),
            bucket: Self::BUCKET.to_owned(),
            region: "us-east-1".to_owned(),
            access_key_id: "example-access".to_owned(),
            secret_access_key: "example-secret".to_owned(),
        }
    }
}

/// A stand-in for OpenFIGI's mapping API: every ISIN is an equity named `EXAMPLE <isin>`. It
/// keeps each request's jobs and API key header.
#[derive(Default)]
pub(crate) struct OpenFigi {
    pub(crate) requests: Mutex<Vec<(Vec<String>, Option<String>)>>,
}

impl OpenFigi {
    /// Answers on `server` until `stop`.
    pub(crate) fn serve(&self, server: &tiny_http::Server, stop: &Stop) {
        while !stop.wait(Duration::ZERO) {
            let Ok(Some(mut request)) = server.recv_timeout(Duration::from_millis(100)) else {
                continue;
            };
            let mut body = String::new();
            request.as_reader().read_to_string(&mut body).unwrap();
            let jobs: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
            let isins: Vec<String> = jobs
                .iter()
                .map(|job| job["idValue"].as_str().unwrap().to_owned())
                .collect();
            let key = request
                .headers()
                .iter()
                .find(|header| header.field.equiv("X-OPENFIGI-APIKEY"))
                .map(|header| header.value.as_str().to_owned());
            let answers: Vec<serde_json::Value> = isins
                .iter()
                .map(|isin| {
                    serde_json::json!({"data": [{"name": format!("EXAMPLE {isin}"),
                        "marketSector": "Equity", "securityType2": "Common Stock"}]})
                })
                .collect();
            self.requests.lock().unwrap().push((isins, key));
            let _ = request.respond(tiny_http::Response::from_data(
                serde_json::Value::Array(answers).to_string().into_bytes(),
            ));
        }
    }
}

/// A database of its own on the test server. It drops, at the end, only what it created: the
/// database, the store's roles (which it checked were absent before migrating), and the logins
/// it created.
pub(crate) struct Scratch {
    pub(crate) server: Client,
    /// The test server's administrator, in the scratch database.
    pub(crate) config: postgres::Config,
    logins: Vec<String>,
}

pub(crate) const SCRATCH: &str = "markets_engine_test";
/// The engine's login: it holds `markets_ingest` and nothing else, as the store's README says.
pub(crate) const LOGIN: &str = "markets_engine_test_login";
/// A reader's login, holding `markets_read`.
pub(crate) const READER: &str = "markets_engine_test_reader";

/// The test server's URL; `None` when unset (the test is skipped).
pub(crate) fn test_server() -> Option<postgres::Config> {
    match env::var("MARKETS_TEST_DATABASE_URL") {
        Ok(url) => {
            assert!(!url.trim().is_empty(), "MARKETS_TEST_DATABASE_URL is empty");
            Some(url.parse().unwrap())
        }
        Err(env::VarError::NotPresent) => {
            eprintln!("Skipping the TimescaleDB test: MARKETS_TEST_DATABASE_URL is unset");
            None
        }
        Err(error) => panic!("MARKETS_TEST_DATABASE_URL: {error}"),
    }
}

impl Scratch {
    /// Refuses a cluster where any role it would create exists, before creating anything.
    pub(crate) fn create(server_config: postgres::Config) -> Result<Self, String> {
        let mut server = server_config.connect(NoTls).map_err(|error| error.to_string())?;
        let ours: Vec<&str> = ROLES.iter().copied().chain([LOGIN, READER]).collect();
        let taken: i64 = server
            .query_one(
                "SELECT count(*) FROM pg_roles WHERE rolname = ANY($1)",
                &[&ours.as_slice()],
            )
            .map_err(|error| error.to_string())?
            .get(0);
        if taken > 0 {
            return Err(format!(
                "the test creates the roles {}; run it on a cluster without them",
                ours.join(", ")
            ));
        }
        server
            .batch_execute(&format!("CREATE DATABASE {SCRATCH}"))
            .map_err(|error| error.to_string())?;
        let mut config = server_config;
        config.dbname(SCRATCH);
        Ok(Self {
            server,
            config,
            logins: Vec::new(),
        })
    }

    /// Creates `login` with `password`, holding only `role`.
    pub(crate) fn create_login(&mut self, login: &str, password: &str, role: &str) {
        self.server
            .batch_execute(&format!(
                "CREATE ROLE {login} LOGIN PASSWORD '{password}' IN ROLE {role}"
            ))
            .unwrap();
        self.logins.push(login.to_owned());
    }

    /// The administrator's session in the scratch database.
    pub(crate) fn admin(&self) -> Client {
        self.config.connect(NoTls).unwrap()
    }

    /// The scratch database as `login`.
    pub(crate) fn as_login(&self, login: &str, password: &str) -> postgres::Config {
        let mut config = self.config.clone();
        config
            .user(login)
            .password(password)
            .ssl_mode(postgres::config::SslMode::Disable)
            .application_name("markets-engine")
            .connect_timeout(Duration::from_secs(2));
        config
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let mut cleanups = vec![format!("DROP DATABASE IF EXISTS {SCRATCH} WITH (FORCE)")];
        for login in &self.logins {
            cleanups.push(format!("DROP ROLE IF EXISTS {login}"));
        }
        cleanups.push(format!("DROP ROLE IF EXISTS {}", ROLES.join(", ")));
        for cleanup in cleanups {
            if let Err(error) = self.server.batch_execute(&cleanup) {
                eprintln!("could not clean up: {cleanup}: {error}");
            }
        }
    }
}

/// The ingestion head I and the visible head Q.
pub(crate) fn heads(client: &mut Client) -> (Option<i64>, Option<i64>) {
    let row = client
        .query_one("SELECT ingested, projected FROM ingestion.heads", &[])
        .unwrap();
    (row.get(0), row.get(1))
}
