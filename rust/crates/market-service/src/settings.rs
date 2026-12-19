//! The engine's part of `markets.toml`, the file the Python programs read.
//!
//! The schema is `python/src/markets_core/settings.py` (and the README's Configuration table).
//! `[collector]` and `[originals]` are read by `market_collector::Settings`, which also refuses an
//! unknown section; this module reads `[database]`, `[names]` and `[engine]` with the same types,
//! bounds and defaults as that schema, and refuses what it refuses there, naming the key.

use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::str::FromStr;

use market_collector::SettingsError;
use market_collector::document::{Document, Section};
use postgres::config::{SslMode, SslNegotiation};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;

/// The port `engine.port` defaults to.
pub const DEFAULT_PORT: u16 = 8100;

/// What the engine uses, validated, with the database password read from the environment.
#[derive(Clone)]
pub struct Settings {
    /// `[collector]` and `[originals]`.
    pub collector: market_collector::Settings,
    /// The database to connect to, password included.
    pub database: postgres::Config,
    /// The certificates of `database.ca_file`, the only ones the server's may chain to; `None`
    /// for the Mozilla roots.
    pub database_ca: Option<rustls::RootCertStore>,
    /// Where the health and metrics endpoints listen (`engine.host`, `engine.port`).
    pub listen: SocketAddr,
    /// The bucket originals are uploaded to (`[s3]`), with its keys read from the environment;
    /// `None` without that section: then no original is uploaded.
    pub s3: Option<S3Settings>,
    /// Where instrument names are looked up (`[names]`).
    pub names: Names,
}

/// `[s3]`: the bucket, and the keys read from the variables the file names.
#[derive(Clone)]
pub struct S3Settings {
    /// `s3.endpoint`: an http or https URL with a host, without credentials, query or fragment.
    pub endpoint: String,
    /// `s3.bucket`.
    pub bucket: String,
    /// `s3.region`, for signing.
    pub region: String,
    /// The value of the variable `s3.access_key_id_env` names.
    pub access_key_id: String,
    /// The value of the variable `s3.secret_access_key_env` names.
    pub secret_access_key: String,
}

impl std::fmt::Debug for S3Settings {
    /// Never the keys.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Settings")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

/// The naming source: OpenFIGI's mapping API at `url`, with the API key read from the
/// environment variable `names.openfigi_key_env` names, if it names one.
#[derive(Clone, PartialEq, Eq)]
pub struct Names {
    /// `names.openfigi_url`.
    pub url: String,
    /// The key, sent as `X-OPENFIGI-APIKEY`.
    pub key: Option<String>,
}

impl std::fmt::Debug for Names {
    /// Never the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Names")
            .field("url", &self.url)
            .field("key", &self.key.as_ref().map(|_| "<set>"))
            .finish()
    }
}

impl std::fmt::Debug for Settings {
    /// Never the database's configuration: it holds the password.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("collector", &self.collector)
            .field(
                "database_ca",
                &self.database_ca.as_ref().map(rustls::RootCertStore::len),
            )
            .field("listen", &self.listen)
            .field("s3", &self.s3)
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl Settings {
    /// Reads the file at `path`; relative paths in it are taken from its directory, `~` from
    /// `home`, and the password from the variable `env` returns for the name the file gives.
    ///
    /// # Errors
    /// The file cannot be read, is not TOML, or breaks a rule; the message names the option.
    pub fn load(
        path: &Path,
        home: Option<&Path>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, SettingsError> {
        let text = fs::read_to_string(path).map_err(|error| {
            SettingsError(format!(
                "{}: cannot read the configuration file ({error}); MARKETS_CONFIG names its path",
                path.display()
            ))
        })?;
        let base = path.parent().unwrap_or(Path::new(""));
        Self::parse(&text, base, home, env)
            .map_err(|SettingsError(message)| SettingsError(format!("{}: {message}", path.display())))
    }

    /// Reads the text of a configuration file, as [`Settings::load`] does.
    ///
    /// # Errors
    /// Not TOML, or a rule broken; the message names the option.
    pub fn parse(
        text: &str,
        base: &Path,
        home: Option<&Path>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, SettingsError> {
        let collector = market_collector::Settings::parse(text, base, home)?;
        let file = Document::parse(text)?;
        let section = file.required("database")?;
        let mut database = database(section, &env)?;
        let database_ca = database_ca(section, &mut database, base, home)?;
        Ok(Self {
            collector,
            database,
            database_ca,
            listen: listen(file.section("engine"))?,
            s3: file.optional("s3").map(|section| s3(section, &env)).transpose()?,
            names: names(file.section("names"), &env)?,
        })
    }
}

/// The connection from `database.url`, with the password from `database.password_env` or, as
/// libpq does without one, from `PGPASSWORD`.
fn database(
    section: Section<'_>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<postgres::Config, SettingsError> {
    let refuse = |key: &str, why: &str| SettingsError(format!("database.{key}: {why}"));
    section.only(&["url", "password_env", "ca_file"])?;
    let url = section.required_string("url")?;
    if url.trim().is_empty() {
        return Err(refuse("url", "must not be empty"));
    }
    if url.chars().any(char::is_control) {
        return Err(refuse("url", "must be one line, without control characters"));
    }
    // The parser's own message is not shown: it can quote the string, which may hold a password.
    let mut config = postgres::Config::from_str(url).map_err(|_| {
        refuse(
            "url",
            "not a PostgreSQL connection string (a URL or key=value pairs) this program reads",
        )
    })?;
    if config.get_password().is_some() {
        return Err(refuse(
            "url",
            "holds password, a secret; give the password through database.password_env",
        ));
    }
    if config.get_dbname().is_none_or(str::is_empty) {
        return Err(refuse(
            "url",
            "names no database; give one, as in postgresql://user@host:5432/markets",
        ));
    }
    check_addresses(&config).map_err(|why| refuse("url", why))?;
    let password = match section.string("password_env")? {
        Some(name) => Some(secret("database.password_env", name, env)?),
        None => env("PGPASSWORD").filter(|value| !value.is_empty()),
    };
    if let Some(password) = password {
        config.password(password);
    }
    if config.get_application_name().is_none() {
        config.application_name("markets-engine");
    }
    Ok(config)
}

/// The value of the environment variable `name`, which the option `key` gives: `name` must be
/// a variable's name (letters, digits and _, not starting with a digit), and the variable set and
/// not blank. A refusal never quotes the name: a secret pasted in its place would be shown.
fn secret(key: &str, name: &str, env: &impl Fn(&str) -> Option<String>) -> Result<String, SettingsError> {
    let valid = name
        .bytes()
        .enumerate()
        .all(|(at, b)| b == b'_' || b.is_ascii_alphabetic() || (at > 0 && b.is_ascii_digit()));
    if name.is_empty() || !valid {
        return Err(SettingsError(format!(
            "{key}: must be the name of an environment variable (letters, digits and _)"
        )));
    }
    env(name).filter(|value| !value.trim().is_empty()).ok_or_else(|| {
        SettingsError(format!(
            "{key}: the environment variable it names is not set, or blank"
        ))
    })
}

/// `[s3]`, with the rules of the Python schema (`S3` in `settings.py`): every option given, a
/// bucket name of 3 to 63 letters, digits, `.`, `_` and `-`, an endpoint URL without
/// credentials, query or fragment, a region of letters, digits and `-`, and an access key id
/// that can go in a header.
fn s3(section: Section<'_>, env: &impl Fn(&str) -> Option<String>) -> Result<S3Settings, SettingsError> {
    let refuse = |key: &str, why: &str| SettingsError(format!("s3.{key}: {why}"));
    section.only(&[
        "bucket",
        "endpoint",
        "region",
        "access_key_id_env",
        "secret_access_key_env",
    ])?;
    let bucket = section.required_string("bucket")?;
    let named = (3..=63).contains(&bucket.len())
        && bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if !named {
        return Err(refuse(
            "bucket",
            "must be 3 to 63 letters, digits, '.', '_' and '-'",
        ));
    }
    let endpoint = section.required_string("endpoint")?;
    if endpoint.trim().is_empty() || endpoint.chars().any(char::is_control) {
        return Err(refuse(
            "endpoint",
            "must be one line, without control characters, and not empty",
        ));
    }
    let region = section.required_string("region")?;
    if region.is_empty() || !region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
        return Err(refuse("region", "must be letters, digits and '-'"));
    }
    let access_key_id = secret(
        "s3.access_key_id_env",
        section.required_string("access_key_id_env")?,
        env,
    )?;
    if !access_key_id.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return Err(refuse(
            "access_key_id_env",
            "the key it names holds a space or another character a header cannot",
        ));
    }
    let secret_access_key = secret(
        "s3.secret_access_key_env",
        section.required_string("secret_access_key_env")?,
        env,
    )?;
    let settings = S3Settings {
        endpoint: endpoint.to_owned(),
        bucket: bucket.to_owned(),
        region: region.to_owned(),
        access_key_id,
        secret_access_key,
    };
    // The client checks the endpoint as it will use it.
    crate::uploader::bucket(&settings).map_err(|error| match error {
        market_originals::BucketError::Endpoint(why) => refuse("endpoint", &why),
        market_originals::BucketError::Status(_) | market_originals::BucketError::Request(_) => {
            refuse("endpoint", "cannot be used")
        }
    })?;
    Ok(settings)
}

/// The certificate authorities of `database.ca_file`, read and checked at start: a PEM file of
/// one or more certificates. A CA asks for TLS, so `sslmode=prefer` (the default) becomes
/// `require`: a server that declines TLS must not get the login in plain text. `disable` is
/// refused.
fn database_ca(
    section: Section<'_>,
    config: &mut postgres::Config,
    base: &Path,
    home: Option<&Path>,
) -> Result<Option<rustls::RootCertStore>, SettingsError> {
    let refuse = |why: String| SettingsError(format!("database.ca_file: {why}"));
    let Some(value) = section.string("ca_file")? else {
        return Ok(None);
    };
    let path = market_collector::local_path("database.ca_file", value, base, home)?;
    if config.get_ssl_mode() == SslMode::Disable {
        return Err(refuse(
            "needs TLS, which sslmode=disable in database.url turns off".to_owned(),
        ));
    }
    config.ssl_mode(SslMode::Require);
    // The rules of `sslmode=require`, now that it is.
    check_addresses(config).map_err(|why| refuse(format!("asks for TLS, and then database.url {why}")))?;
    let text = fs::read(&path).map_err(|error| refuse(format!("cannot read {}: {error}", path.display())))?;
    let mut roots = rustls::RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&text) {
        let certificate = certificate
            .map_err(|_| refuse(format!("{} is not a file of PEM certificates", path.display())))?;
        roots.add(certificate).map_err(|error| {
            refuse(format!(
                "{}: a certificate is not usable: {error}",
                path.display()
            ))
        })?;
    }
    if roots.is_empty() {
        return Err(refuse(format!("{} holds no PEM certificate", path.display())));
    }
    Ok(Some(roots))
}

/// The address rules the PostgreSQL client applies only when it connects, checked here so a
/// connection it can never make is refused at start, naming the option: a host or an address,
/// as many addresses as hosts when both are given, one port for all or one per host, direct TLS
/// negotiation only with `sslmode=require`, and a host name for a required TLS handshake.
fn check_addresses(config: &postgres::Config) -> Result<(), &'static str> {
    let (hosts, addresses, ports) = (
        config.get_hosts().len(),
        config.get_hostaddrs().len(),
        config.get_ports().len(),
    );
    if hosts == 0 && addresses == 0 {
        return Err("names no host; give one, as in postgresql://user@host:5432/markets");
    }
    if hosts > 0 && addresses > 0 && hosts != addresses {
        return Err("gives a different number of hosts and hostaddrs");
    }
    if ports > 1 && ports != hosts.max(addresses) {
        return Err("gives more than one port, but not one per host");
    }
    let tls = config.get_ssl_mode();
    if tls == SslMode::Prefer && config.get_ssl_negotiation() == SslNegotiation::Direct {
        return Err("sslnegotiation=direct needs sslmode=require");
    }
    let named = config
        .get_hosts()
        .iter()
        .any(|host| matches!(host, postgres::config::Host::Tcp(_)));
    if tls == SslMode::Require && !named {
        return Err(
            "sslmode=require needs a host name to check the certificate against; give host as well as hostaddr",
        );
    }
    Ok(())
}

/// `[names]`: the mapping API's URL, and the key from the variable `openfigi_key_env` names,
/// printable ASCII without spaces (it is an HTTP header).
fn names(section: Section<'_>, env: &impl Fn(&str) -> Option<String>) -> Result<Names, SettingsError> {
    let refuse = |key: &str, why: &str| SettingsError(format!("names.{key}: {why}"));
    section.only(&["openfigi_key_env", "openfigi_url"])?;
    let url = market_collector::http_url(
        "names.openfigi_url",
        section
            .string("openfigi_url")?
            .unwrap_or(market_ingest::OPENFIGI_URL),
    )?;
    let key = match section.string("openfigi_key_env")? {
        None => None,
        // Never quote the name or the value: a secret pasted in its place would be shown.
        Some(name) => {
            let value = secret("names.openfigi_key_env", name, env)?;
            if !value.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
                return Err(refuse(
                    "openfigi_key_env",
                    "the key it names holds a space or another character a header cannot",
                ));
            }
            Some(value)
        }
    };
    if key.is_some() && !private_channel(&url) {
        return Err(refuse(
            "openfigi_url",
            "would send the key of names.openfigi_key_env in clear text; use an https:// URL (http:// only to this host)",
        ));
    }
    Ok(Names { url, key })
}

/// Whether a request to `url` keeps its headers private: HTTPS, or plain HTTP to this host.
fn private_channel(url: &str) -> bool {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return false;
    };
    match uri.scheme_str() {
        Some("https") => true,
        Some("http") => match uri.host() {
            Some("localhost") => true,
            Some(host) => host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()),
            None => false,
        },
        Some(_) | None => false,
    }
}

fn listen(section: Section<'_>) -> Result<SocketAddr, SettingsError> {
    section.only(&["host", "port"])?;
    let host: IpAddr = section
        .string("host")?
        .unwrap_or("127.0.0.1")
        .parse()
        .map_err(|_| {
            SettingsError("engine.host: must be an IP address, such as 127.0.0.1, ::1 or 0.0.0.0".to_owned())
        })?;
    let port = match section.integer("port")? {
        None => DEFAULT_PORT,
        Some(port) => u16::try_from(port)
            .ok()
            .filter(|&port| port > 0)
            .ok_or_else(|| SettingsError("engine.port: must be 1 to 65535".to_owned()))?,
    };
    Ok(SocketAddr::new(host, port))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;

    use postgres::config::SslMode;

    use super::Settings;

    fn parse_with(text: &str, env: &[(&str, &str)]) -> Result<Settings, String> {
        let env: BTreeMap<String, String> = env
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        Settings::parse(text, Path::new("/srv/conf"), None, |name| env.get(name).cloned())
            .map_err(|error| error.0)
    }

    fn parse(text: &str) -> Result<Settings, String> {
        parse_with(text, &[])
    }

    const DB: &str = "[database]\nurl = \"postgresql://markets@db.example.com:5432/markets\"\n";

    /// `database.ca_file` asks for TLS: `prefer` becomes `require`, and its rules apply.
    #[test]
    fn a_ca_file_requires_tls() {
        let dir = tempfile::tempdir().unwrap();
        let ca = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../examples/database-ca.pem");
        std::fs::copy(ca, dir.path().join("ca.pem")).unwrap();
        let parse = |url: &str| {
            let text = format!("[database]\nurl = \"{url}\"\nca_file = \"ca.pem\"\n");
            Settings::parse(&text, dir.path(), None, |_| None).map_err(|error| error.0)
        };
        for url in [
            "postgresql://markets@db.example.com/markets",
            "postgresql://markets@db.example.com/markets?sslmode=prefer",
        ] {
            let settings = parse(url).unwrap();
            assert_eq!(settings.database.get_ssl_mode(), SslMode::Require, "{url}");
        }
        let error = parse("postgresql://markets@/markets?hostaddr=10.0.0.5").unwrap_err();
        assert!(
            error.starts_with(
                "database.ca_file: asks for TLS, and then database.url sslmode=require needs a host name"
            ),
            "{error}"
        );
    }

    #[test]
    fn the_defaults_are_the_schemas() {
        let settings = parse(DB).unwrap();
        assert_eq!(settings.listen.to_string(), "127.0.0.1:8100");
        assert_eq!(settings.database.get_dbname(), Some("markets"));
        assert_eq!(settings.database.get_user(), Some("markets"));
        assert_eq!(settings.database.get_password(), None);
        assert_eq!(settings.database.get_application_name(), Some("markets-engine"));
        assert_eq!(settings.collector.round.as_secs(), 30);
    }

    #[test]
    fn the_password_comes_from_the_variable_named_or_pgpassword() {
        let named = format!("{DB}password_env = \"EXAMPLE_PASSWORD\"\n");
        let settings =
            parse_with(&named, &[("EXAMPLE_PASSWORD", "s3cret"), ("PGPASSWORD", "other")]).unwrap();
        assert_eq!(settings.database.get_password(), Some(&b"s3cret"[..]));
        let settings = parse_with(DB, &[("PGPASSWORD", "other")]).unwrap();
        assert_eq!(settings.database.get_password(), Some(&b"other"[..]));
        let error = parse_with(&named, &[("EXAMPLE_PASSWORD", " ")]).unwrap_err();
        assert!(
            error.starts_with("database.password_env: the environment variable"),
            "{error}"
        );
        assert!(
            !error.contains("EXAMPLE_PASSWORD"),
            "the name is not quoted: {error}"
        );
    }

    #[test]
    fn each_refusal_names_its_option() {
        for (text, message) in [
            (
                "[database]\nurl = \"postgresql://u:pw@h/m\"\n",
                "database.url: holds password",
            ),
            (
                "[database]\nurl = \"host=h user=u password=pw dbname=m\"\n",
                "database.url: holds password",
            ),
            (
                "[database]\nurl = \"postgresql://u@h:5432\"\n",
                "database.url: names no database",
            ),
            (
                "[database]\nurl = \"postgresql://u@h/m?nonsense=1\"\n",
                "database.url: not a PostgreSQL",
            ),
            ("[database]\nurl = \" \"\n", "database.url: must not be empty"),
            (
                "[database]\nurl = \"postgresql:///m\"\n",
                "database.url: names no host",
            ),
            (
                "[database]\nurl = \"postgresql://h/m\"\npassword_env = \"1X\"\n",
                "database.password_env: must be",
            ),
            (
                "[database]\nurl = \"postgresql://h/m\"\nport = 1\n",
                "database.port: unknown option",
            ),
            ("[database]\n", "database.url: required"),
            ("", "database: required"),
            ("[database]\nurl = 1\n", "database.url: must be a string"),
            (
                "[database]\nurl = \"postgresql://h/m\"\npassword_env = 1\n",
                "database.password_env: must be a string",
            ),
            ("[engine]\nport = 0\n", "engine.port: must be 1 to 65535"),
            ("[engine]\nport = 65536\n", "engine.port: must be 1 to 65535"),
            ("[engine]\nport = \"8100\"\n", "engine.port: must be an integer"),
            ("[engine]\nhost = 1\n", "engine.host: must be a string"),
            (
                "[engine]\nhost = \"localhost\"\n",
                "engine.host: must be an IP address",
            ),
            (
                "[engine]\nlisten = \"0.0.0.0\"\n",
                "engine.listen: unknown option",
            ),
            (
                "[collector]\nconcurrency = 0\n",
                "collector.concurrency: must be 1 to 16",
            ),
            ("[engines]\n", "engines: unknown option"),
        ] {
            let text = if text.starts_with("[database]") || text.is_empty() {
                text.to_owned()
            } else {
                format!("{DB}{text}")
            };
            let error = parse(&text).unwrap_err();
            assert!(error.contains(message), "{text}: {error}");
            assert!(!error.contains("pw"), "{text}: a secret is never shown: {error}");
        }
    }

    #[test]
    fn a_refusal_never_quotes_a_value() {
        for text in [
            "database = \"postgresql://user:hunter2@host/db\"\n",
            "[database]\nurl = [\"postgresql://user:hunter2@host/db\"]\n",
            "[database]\nurl = \"postgresql://h/m\"\npassword_env = { hunter2 = 1 }\n",
            "[database]\nurl = \"postgresql://h/m\"\n[engine]\nport = \"hunter2\"\n",
            "[database]\nurl = \"postgresql://h/m\"\n[engine]\nhost = 7\n",
        ] {
            let error = parse(text).unwrap_err();
            assert!(!error.contains("hunter2"), "{text}: {error}");
        }
    }

    #[test]
    fn a_connection_the_driver_would_refuse_is_refused_naming_the_url() {
        for url in [
            // One host, two ports.
            "host=db.example.com port=5432,5433 dbname=m",
            "postgresql://db.example.com:5432,db.example.org:5432,db.example.net/m?port=1,2",
            // Two hosts, one address.
            "host=a.example.com,b.example.com hostaddr=127.0.0.1 dbname=m",
            // Direct TLS needs sslmode=require; the client refuses it with prefer, the default.
            "postgresql://db.example.com/m?sslnegotiation=direct",
            "postgresql://db.example.com/m?sslnegotiation=direct&sslmode=prefer",
            // TLS required but no host name to check the certificate against.
            "hostaddr=127.0.0.1 dbname=m sslmode=require",
        ] {
            let error = parse(&format!("[database]\nurl = \"{url}\"\n")).unwrap_err();
            assert!(error.starts_with("database.url: "), "{url}: {error}");
        }
        parse("[database]\nurl = \"postgresql://db.example.com/m?sslnegotiation=direct&sslmode=require\"\n")
            .unwrap();
        parse("[database]\nurl = \"hostaddr=127.0.0.1 dbname=m\"\n").unwrap();
        // As many ports as hosts, or one for all, is fine.
        parse("[database]\nurl = \"host=a.example.com,b.example.com port=5432,5433 dbname=m\"\n").unwrap();
        parse("[database]\nurl = \"host=a.example.com,b.example.com port=5432 dbname=m\"\n").unwrap();
    }

    const S3: &str = "[s3]\nbucket = \"example-originals\"\nendpoint = \"https://storage.example.com\"\n\
        region = \"us-east-1\"\naccess_key_id_env = \"EXAMPLE_KEY_ID\"\nsecret_access_key_env = \"EXAMPLE_SECRET\"\n";
    const KEYS: [(&str, &str); 2] = [("EXAMPLE_KEY_ID", "AKEXAMPLE"), ("EXAMPLE_SECRET", "hunter2")];

    #[test]
    fn s3_is_read_with_its_keys_from_the_environment() {
        assert!(parse(DB).unwrap().s3.is_none(), "no [s3], no uploads");
        let settings = parse_with(&format!("{DB}{S3}"), &KEYS).unwrap();
        let s3 = settings.s3.as_ref().unwrap();
        assert_eq!(s3.endpoint, "https://storage.example.com");
        assert_eq!(
            (s3.bucket.as_str(), s3.region.as_str()),
            ("example-originals", "us-east-1")
        );
        assert_eq!(
            (s3.access_key_id.as_str(), s3.secret_access_key.as_str()),
            ("AKEXAMPLE", "hunter2")
        );
        let debug = format!("{settings:?}");
        assert!(
            !debug.contains("hunter2") && !debug.contains("AKEXAMPLE"),
            "{debug}"
        );
    }

    #[test]
    fn each_s3_refusal_names_its_option_and_quotes_no_value() {
        let with = |key: &str, value: &str| {
            S3.lines()
                .map(|line| {
                    if line.starts_with(&format!("{key} ")) {
                        format!("{key} = {value}")
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        for (text, message) in [
            (with("bucket", "\"ab\""), "s3.bucket: must be 3 to 63"),
            (with("bucket", "\"a/b/c\""), "s3.bucket: must be 3 to 63"),
            (
                with("bucket", &format!("\"{}\"", "b".repeat(64))),
                "s3.bucket: must be 3 to 63",
            ),
            (with("bucket", "1"), "s3.bucket: must be a string"),
            (
                with("endpoint", "\"https://user:hunter2@storage.example.com\""),
                "s3.endpoint: use a URL without credentials",
            ),
            (
                with("endpoint", "\"https://storage.example.com/?hunter2=1\""),
                "s3.endpoint: use a URL without credentials",
            ),
            (with("endpoint", "\"hunter2\""), "s3.endpoint: not a URL"),
            (
                with("endpoint", "\"ftp://storage.example.com\""),
                "s3.endpoint: needs an http or https scheme",
            ),
            (
                with("endpoint", "\"https://storage.example.com\\n\""),
                "s3.endpoint: must be one line",
            ),
            (with("region", "\"us east\""), "s3.region: must be letters"),
            (
                with("access_key_id_env", "\"1X\""),
                "s3.access_key_id_env: must be the name",
            ),
            (
                with("secret_access_key_env", "\"UNSET_EXAMPLE\""),
                "s3.secret_access_key_env: the environment variable it names is not set",
            ),
            (S3.replace("region = \"us-east-1\"\n", ""), "s3.region: required"),
            (
                format!("{S3}path_style = true\n"),
                "s3.path_style: unknown option",
            ),
        ] {
            let error = parse_with(&format!("{DB}{text}\n"), &KEYS).unwrap_err();
            assert!(error.starts_with(message), "{text}: {error}");
            assert!(
                !error.contains("hunter2"),
                "{text}: a secret is never shown: {error}"
            );
        }
        // An access key a header cannot carry.
        let error = parse_with(
            &format!("{DB}{S3}"),
            &[("EXAMPLE_KEY_ID", "AK EXAMPLE"), ("EXAMPLE_SECRET", "hunter2")],
        )
        .unwrap_err();
        assert!(
            error.starts_with("s3.access_key_id_env: the key it names holds a space"),
            "{error}"
        );
        assert!(!error.contains("AK EXAMPLE"), "{error}");
    }

    #[test]
    fn the_password_is_not_in_the_debug_text() {
        let settings = parse_with(DB, &[("PGPASSWORD", "hunter2")]).unwrap();
        assert!(!format!("{settings:?}").contains("hunter2"));
    }

    #[test]
    fn the_engine_listens_where_it_is_told() {
        let settings = parse(&format!("{DB}[engine]\nhost = \"::\"\nport = 9000\n")).unwrap();
        assert_eq!(settings.listen.to_string(), "[::]:9000");
    }

    /// `[names]`: OpenFIGI's own API without a key by default; a key from the variable named,
    /// refused when unset or not a header value, never quoted.
    #[test]
    fn names_take_a_url_and_a_key_from_the_environment() {
        let settings = parse(DB).unwrap();
        assert_eq!(settings.names.url, "https://api.openfigi.com/v3/mapping");
        assert_eq!(settings.names.key, None);
        let text = format!(
            "{DB}[names]\nopenfigi_key_env = \"FIGI_KEY\"\nopenfigi_url = \"https://openfigi.example.com/v3/mapping/\"\n"
        );
        let settings = parse_with(&text, &[("FIGI_KEY", "example-key")]).unwrap();
        assert_eq!(settings.names.url, "https://openfigi.example.com/v3/mapping");
        assert_eq!(settings.names.key.as_deref(), Some("example-key"));
        assert!(!format!("{settings:?}").contains("example-key"));
        for (env, expected) in [
            (
                &[][..],
                "names.openfigi_key_env: the environment variable it names is not set, or blank",
            ),
            (
                &[("FIGI_KEY", "  ")][..],
                "names.openfigi_key_env: the environment variable it names is not set, or blank",
            ),
            (
                &[("FIGI_KEY", "a secret")][..],
                "names.openfigi_key_env: the key it names holds a space",
            ),
        ] {
            let error = parse_with(&text, env).unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert!(!error.contains("secret"), "{error}");
        }
        for (names, expected) in [
            (
                "openfigi_key_env = \"1KEY\"",
                "names.openfigi_key_env: must be the name of an environment variable",
            ),
            (
                "openfigi_url = \"ftp://example.com\"",
                "names.openfigi_url: must be an http",
            ),
            (
                "openfigi_url = \"https://u:p@example.com\"",
                "names.openfigi_url: must not",
            ),
            ("openfigi_key = \"x\"", "names.openfigi_key"),
        ] {
            let error = parse(&format!("{DB}[names]\n{names}\n")).unwrap_err();
            assert!(error.contains(expected), "{names}: {error}");
        }
    }

    /// The key never travels in clear text: with a key, plain HTTP only to this host.
    #[test]
    fn a_key_is_refused_for_plain_http_to_another_host() {
        let key = &[("FIGI_KEY", "example-key")][..];
        let with = |url: &str| {
            parse_with(
                &format!("{DB}[names]\nopenfigi_key_env = \"FIGI_KEY\"\nopenfigi_url = \"{url}\"\n"),
                key,
            )
        };
        for url in [
            "http://openfigi.example.com/v3/mapping",
            "http://10.0.0.5:8080/v3/mapping",
        ] {
            let error = with(url).unwrap_err();
            assert!(
                error.contains("names.openfigi_url: would send the key"),
                "{url}: {error}"
            );
            assert!(!error.contains("example-key"), "{error}");
        }
        for url in [
            "https://openfigi.example.com/v3/mapping",
            "http://127.0.0.1:8080/v3/mapping",
            "http://[::1]:8080/v3/mapping",
            "http://localhost:8080/v3/mapping",
        ] {
            assert!(with(url).is_ok(), "{url}");
        }
        // Without a key, any http(s) URL: nothing secret is sent.
        assert!(
            parse(&format!(
                "{DB}[names]\nopenfigi_url = \"http://openfigi.example.com/v3/mapping\"\n"
            ))
            .is_ok()
        );
    }
}
