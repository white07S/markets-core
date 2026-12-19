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
use serde::Deserialize;

/// The port `engine.port` defaults to.
pub const DEFAULT_PORT: u16 = 8100;

/// What the engine uses, validated, with the database password read from the environment.
#[derive(Debug, Clone)]
pub struct Settings {
    /// `[collector]` and `[originals]`.
    pub collector: market_collector::Settings,
    /// The database to connect to, password included.
    pub database: postgres::Config,
    /// Where the health and metrics endpoints listen (`engine.host`, `engine.port`).
    pub listen: SocketAddr,
}

#[derive(Deserialize)]
struct File {
    database: Database,
    #[serde(default)]
    engine: Engine,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Database {
    url: String,
    password_env: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Engine {
    host: Option<String>,
    port: Option<i64>,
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
        let file: File = toml::from_str(text).map_err(|error| SettingsError(error.message().to_owned()))?;
        Ok(Self {
            collector,
            database: database(&file.database, &env)?,
            listen: listen(&file.engine)?,
        })
    }
}

/// The connection from `database.url`, with the password from `database.password_env` or, as
/// libpq does without one, from `PGPASSWORD`.
fn database(
    section: &Database,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<postgres::Config, SettingsError> {
    let refuse = |key: &str, why: &str| SettingsError(format!("database.{key}: {why}"));
    if section.url.trim().is_empty() {
        return Err(refuse("url", "must not be empty"));
    }
    if section.url.chars().any(char::is_control) {
        return Err(refuse("url", "must be one line, without control characters"));
    }
    // The parser's own message is not shown: it can quote the string, which may hold a password.
    let mut config = postgres::Config::from_str(&section.url).map_err(|_| {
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
    if config.get_hosts().is_empty() && config.get_hostaddrs().is_empty() {
        return Err(refuse(
            "url",
            "names no host; give one, as in postgresql://user@host:5432/markets",
        ));
    }
    let password = match &section.password_env {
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

fn listen(section: &Engine) -> Result<SocketAddr, SettingsError> {
    let host: IpAddr = section
        .host
        .as_deref()
        .unwrap_or("127.0.0.1")
        .parse()
        .map_err(|_| {
            SettingsError("engine.host: must be an IP address, such as 127.0.0.1, ::1 or 0.0.0.0".to_owned())
        })?;
    let port = match section.port {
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
                "unknown field `port`",
            ),
            ("[database]\n", "missing field `url`"),
            ("", "missing field `database`"),
            ("[engine]\nport = 0\n", "engine.port: must be 1 to 65535"),
            ("[engine]\nport = 65536\n", "engine.port: must be 1 to 65535"),
            ("[engine]\nport = \"8100\"\n", "invalid type"),
            (
                "[engine]\nhost = \"localhost\"\n",
                "engine.host: must be an IP address",
            ),
            ("[engine]\nlisten = \"0.0.0.0\"\n", "unknown field `listen`"),
            (
                "[collector]\nconcurrency = 0\n",
                "collector.concurrency: must be 1 to 16",
            ),
            ("[engines]\n", "unknown field `engines`"),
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
    fn the_engine_listens_where_it_is_told() {
        let settings = parse(&format!("{DB}[engine]\nhost = \"::\"\nport = 9000\n")).unwrap();
        assert_eq!(settings.listen.to_string(), "[::]:9000");
    }
}
