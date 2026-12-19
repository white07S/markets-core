//! The engine's part of `markets.toml`, the file the Python programs read.
//!
//! The schema is `python/src/markets_core/settings.py` (and the README's Configuration table).
//! `[collector]` and `[originals]` are read by `market_collector::Settings`, which also refuses an
//! unknown section; this module reads `[database]` and `[engine]` with the same types, bounds and
//! defaults as that schema, and refuses what it refuses there, naming the key.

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
        Some(name) => {
            let valid = name
                .bytes()
                .enumerate()
                .all(|(at, b)| b == b'_' || b.is_ascii_alphabetic() || (at > 0 && b.is_ascii_digit()));
            if name.is_empty() || !valid {
                return Err(refuse(
                    "password_env",
                    "must be the name of an environment variable (letters, digits and _)",
                ));
            }
            // Never quote the name: a secret pasted in its place would be shown.
            let value = env(name)
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    refuse(
                        "password_env",
                        "the environment variable it names is not set, or blank",
                    )
                })?;
            Some(value)
        }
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
}
