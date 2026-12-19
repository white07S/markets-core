//! The collector's part of `markets.toml`, the file the Python programs read.
//!
//! The file's schema is `python/src/markets_core/settings.py` (and the README's Configuration
//! table). This reader takes the options the collector uses, `[collector]` and `[originals]`,
//! with the same types, bounds and defaults, and refuses what that schema refuses there: an
//! unknown option, a value of the wrong type (TOML's own types; `"4"` is not a number) or out of
//! range. The other sections are known by name and left to the programs that use them.

use std::fs;
use std::num::{NonZeroU64, NonZeroUsize};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::document::Document;
use market_ingest::{DmdFeed, FEEDS, Limits, dmd_feed};

/// The default user agent, as the Python collector's.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "markets-core/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/white07S/markets-core)"
);

/// The DMD API asked when `collector.dmd_url` is not set.
pub const DEFAULT_DMD_URL: &str = "https://dmd.lseg.com/api/web";

/// Why the configuration was refused; the message names the option.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsError(pub String);

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SettingsError {}

/// What the collector uses, validated, with relative paths resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// The feeds to collect.
    pub feeds: Vec<DmdFeed>,
    /// The pause between two rounds.
    pub round: Duration,
    /// Downloads, parse workers and queue bounds.
    pub limits: Limits,
    /// The user agent sent to the feed.
    pub user_agent: String,
    /// The DMD API, without a trailing `/`.
    pub dmd_url: String,
    /// The landing area (`originals.dir`).
    pub originals_dir: PathBuf,
}

impl Settings {
    /// Reads the file at `path`; relative paths in it are taken from its directory.
    ///
    /// # Errors
    /// The file cannot be read, is not TOML, or breaks a rule; the message names the option.
    pub fn load(path: &Path, home: Option<&Path>) -> Result<Self, SettingsError> {
        let text = fs::read_to_string(path).map_err(|error| {
            SettingsError(format!(
                "{}: cannot read the configuration file ({error})",
                path.display()
            ))
        })?;
        let base = path.parent().unwrap_or(Path::new(""));
        Self::parse(&text, base, home)
            .map_err(|SettingsError(message)| SettingsError(format!("{}: {message}", path.display())))
    }

    /// Reads the text of a configuration file; relative paths are taken from `base`, and `~`
    /// from `home`.
    ///
    /// # Errors
    /// Not TOML, or a rule broken; the message names the option.
    pub fn parse(text: &str, base: &Path, home: Option<&Path>) -> Result<Self, SettingsError> {
        let file = Document::parse(text)?;
        // Read by the Python programs; required there, so required here too.
        file.required("database")?;
        let c = file.section("collector");
        c.only(&[
            "feeds",
            "round_seconds",
            "recheck_days",
            "rechecks_per_round",
            "concurrency",
            "parse_workers",
            "queue_files",
            "queue_mib",
            "waiting_mib",
            "user_agent",
            "dmd_url",
        ])?;
        let originals = file.section("originals");
        originals.only(&["dir"])?;
        bounded("collector.recheck_days", c.integer("recheck_days")?, 2, 1, 7)?;
        bounded(
            "collector.rechecks_per_round",
            c.integer("rechecks_per_round")?,
            8,
            1,
            100,
        )?;
        let round = bounded(
            "collector.round_seconds",
            c.integer("round_seconds")?,
            30,
            1,
            3600,
        )?;
        let limits = Limits {
            downloads: count("collector.concurrency", c.integer("concurrency")?, 4, 16)?,
            parse_workers: count("collector.parse_workers", c.integer("parse_workers")?, 2, 16)?,
            queue_files: count("collector.queue_files", c.integer("queue_files")?, 64, 10_000)?,
            queue_bytes: {
                let mib = bounded("collector.queue_mib", c.integer("queue_mib")?, 256, 1, 65_536)?;
                NonZeroU64::new(mib << 20)
                    .ok_or_else(|| SettingsError("collector.queue_mib: out of range".to_owned()))?
            },
            waiting_bytes: {
                let mib = bounded(
                    "collector.waiting_mib",
                    c.integer("waiting_mib")?,
                    4096,
                    1,
                    1_048_576,
                )?;
                NonZeroU64::new(mib << 20)
                    .ok_or_else(|| SettingsError("collector.waiting_mib: out of range".to_owned()))?
            },
        };
        Ok(Self {
            feeds: feeds(c.strings("feeds")?)?,
            round: Duration::from_secs(round),
            limits,
            user_agent: match c.string("user_agent")? {
                Some(agent) => header("collector.user_agent", agent.to_owned())?,
                None => DEFAULT_USER_AGENT.to_owned(),
            },
            dmd_url: http_url(
                "collector.dmd_url",
                c.string("dmd_url")?.unwrap_or(DEFAULT_DMD_URL),
            )?,
            originals_dir: local_path(
                "originals.dir",
                originals.string("dir")?.unwrap_or("originals"),
                base,
                home,
            )?,
        })
    }
}

fn bounded(key: &str, value: Option<i64>, default: u64, low: i64, high: i64) -> Result<u64, SettingsError> {
    match value {
        None => Ok(default),
        Some(value) if (low..=high).contains(&value) => {
            u64::try_from(value).map_err(|_| SettingsError(format!("{key}: must be {low} to {high}")))
        }
        Some(_) => Err(SettingsError(format!("{key}: must be {low} to {high}"))),
    }
}

fn count(key: &str, value: Option<i64>, default: u64, high: i64) -> Result<NonZeroUsize, SettingsError> {
    let value = bounded(key, value, default, 1, high)?;
    usize::try_from(value)
        .ok()
        .and_then(NonZeroUsize::new)
        .ok_or_else(|| SettingsError(format!("{key}: must be 1 to {high}")))
}

fn feeds(ids: Option<Vec<&str>>) -> Result<Vec<DmdFeed>, SettingsError> {
    let Some(ids) = ids else {
        return Ok(FEEDS.to_vec());
    };
    if ids.is_empty() {
        return Err(SettingsError(
            "collector.feeds: name at least one feed".to_owned(),
        ));
    }
    let mut feeds: Vec<DmdFeed> = Vec::with_capacity(ids.len());
    for (index, id) in ids.iter().enumerate() {
        // The item by its place, never its text: a secret pasted here would be shown.
        let feed = dmd_feed(id).ok_or_else(|| {
            let known: Vec<&str> = FEEDS.iter().map(|f| f.id).collect();
            SettingsError(format!(
                "collector.feeds: item {} is not a known feed; known: {}",
                index.saturating_add(1),
                known.join(", ")
            ))
        })?;
        if feeds.contains(&feed) {
            return Err(SettingsError("collector.feeds: a feed is named twice".to_owned()));
        }
        feeds.push(feed);
    }
    Ok(feeds)
}

/// Printable ASCII without spaces at either end: it is sent as an HTTP header as it is.
fn header(key: &str, value: String) -> Result<String, SettingsError> {
    let printable = value.bytes().all(|b| (0x20..=0x7e).contains(&b));
    if printable && !value.is_empty() && !value.starts_with(' ') && !value.ends_with(' ') {
        Ok(value)
    } else {
        Err(SettingsError(format!(
            "{key}: must be printable ASCII, without spaces at either end (it is an HTTP header)"
        )))
    }
}

/// An `http://` or `https://` URL with a host and no user, password, query or fragment, without
/// a trailing `/`.
///
/// # Errors
/// Anything else; the message names `key`.
pub fn http_url(key: &str, value: &str) -> Result<String, SettingsError> {
    let refuse = |why: &str| SettingsError(format!("{key}: {why}"));
    // `http::Uri` keeps no fragment, so one is refused before parsing.
    if value.contains('#') {
        return Err(refuse("must not hold a user, a password, a query or a fragment"));
    }
    let uri: http::Uri = value.parse().map_err(|_| refuse("not a URL"))?;
    let scheme_ok = matches!(uri.scheme_str(), Some("http" | "https"));
    let host_ok = uri.host().is_some_and(|host| !host.is_empty());
    if !scheme_ok || !host_ok {
        return Err(refuse("must be an http:// or https:// URL with a host"));
    }
    let user = uri
        .authority()
        .is_some_and(|authority| authority.as_str().contains('@'));
    if user || uri.query().is_some() {
        return Err(refuse("must not hold a user, a password, a query or a fragment"));
    }
    Ok(value.trim_end_matches('/').to_owned())
}

/// A path from the file at `key`: `~` is `home`, a relative path is taken from `base` (the
/// file's directory).
///
/// # Errors
/// Empty, `~user`, or `~` without a known home directory; the message names `key`.
pub fn local_path(
    key: &str,
    value: &str,
    base: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, SettingsError> {
    if value.trim().is_empty() {
        return Err(SettingsError(format!("{key}: must not be empty")));
    }
    let path = match value.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home =
                home.ok_or_else(|| SettingsError(format!("{key}: the home directory is not known")))?;
            home.join(rest.trim_start_matches('/'))
        }
        Some(_) => {
            return Err(SettingsError(format!(
                "{key}: only ~ or ~/ is understood, not ~user"
            )));
        }
        None => PathBuf::from(value),
    };
    Ok(base.join(path))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{DEFAULT_USER_AGENT, Settings};

    const DB: &str = "[database]\nurl = \"postgresql:///m\"\n";

    fn parse(text: &str) -> Result<Settings, String> {
        Settings::parse(
            &format!("{DB}{text}"),
            Path::new("/srv/conf"),
            Some(Path::new("/home/u")),
        )
        .map_err(|error| error.0)
    }

    #[test]
    fn the_defaults_are_the_schemas() {
        let settings = parse("").unwrap();
        assert_eq!(settings.feeds.len(), 8);
        assert_eq!(settings.round.as_secs(), 30);
        assert_eq!(settings.limits, market_ingest::Limits::default());
        assert_eq!(settings.user_agent, DEFAULT_USER_AGENT);
        assert_eq!(settings.dmd_url, "https://dmd.lseg.com/api/web");
        assert_eq!(settings.originals_dir, Path::new("/srv/conf/originals"));
    }

    #[test]
    fn paths_are_taken_from_the_file_or_home() {
        let dir = |value: &str| parse(&format!("[originals]\ndir = \"{value}\"\n")).map(|s| s.originals_dir);
        assert_eq!(dir("/srv/o").unwrap(), Path::new("/srv/o"));
        assert_eq!(dir("~/o").unwrap(), Path::new("/home/u/o"));
        assert!(dir("~other/o").unwrap_err().contains("originals.dir"));
    }

    #[test]
    fn a_refusal_never_quotes_a_value() {
        // A secret pasted where a table or a number belongs is not shown, wherever it is.
        for text in [
            "database = \"postgresql://user:hunter2@host/db\"\n",
            "[database]\nurl = \"postgresql:///m\"\n[collector]\nconcurrency = \"hunter2\"\n",
            "[database]\nurl = \"postgresql:///m\"\n[collector]\nfeeds = \"hunter2\"\n",
            "[database]\nurl = \"postgresql:///m\"\n[api]\nhost = [\"hunter2\"]\n[collector]\nfeeds = [1]\n",
            "[database]\nurl = \"postgresql:///m\"\n[originals]\ndir = { hunter2 = 1 }\n",
            // A value of the right type, but not one the option takes.
            "[database]\nurl = \"postgresql:///m\"\n[collector]\nfeeds = [\"lse-pre\", \"postgresql://u:hunter2@h/m\"]\n",
            "[database]\nurl = \"postgresql:///m\"\n[collector]\ndmd_url = \"https://u:hunter2@example.com\"\n",
            "[database]\nurl = \"postgresql:///m\"\n[collector]\nuser_agent = \" hunter2\"\n",
            "[database]\nurl = \"postgresql:///m\"\n[originals]\ndir = \"~hunter2/o\"\n",
        ] {
            let error = Settings::parse(text, Path::new("/srv"), None).unwrap_err().0;
            assert!(!error.contains("hunter2"), "{text}: {error}");
        }
        let error = Settings::parse(
            "database = \"postgresql://u:hunter2@h/m\"\n",
            Path::new("/srv"),
            None,
        )
        .unwrap_err()
        .0;
        assert_eq!(error, "database: must be a table");
        let error = Settings::parse(
            "collector = 1\n[database]\nurl = \"x\"\n",
            Path::new("/srv"),
            None,
        )
        .unwrap_err()
        .0;
        assert_eq!(error, "collector: must be a table");
        // Not TOML: the line, never the text.
        let error = Settings::parse(
            "[database]\nurl = \"postgresql://u:hunter2@h/m\n",
            Path::new("/srv"),
            None,
        )
        .unwrap_err()
        .0;
        assert!(error.starts_with("not valid TOML at line 2"), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    #[test]
    fn each_refusal_names_its_option() {
        for (text, message) in [
            (
                "[collector]\nconcurrency = 0\n",
                "collector.concurrency: must be 1 to 16",
            ),
            (
                "[collector]\nparse_workers = 17\n",
                "collector.parse_workers: must be 1 to 16",
            ),
            (
                "[collector]\nqueue_files = 10001\n",
                "collector.queue_files: must be 1 to 10000",
            ),
            (
                "[collector]\nqueue_mib = 0\n",
                "collector.queue_mib: must be 1 to 65536",
            ),
            (
                "[collector]\nwaiting_mib = 1048577\n",
                "collector.waiting_mib: must be 1 to 1048576",
            ),
            (
                "[collector]\nround_seconds = 3601\n",
                "collector.round_seconds: must be 1 to 3600",
            ),
            (
                "[collector]\nfeeds = [\"nope\"]\n",
                "collector.feeds: item 1 is not a known feed; known: trq-uk-pre",
            ),
            ("[collector]\nfeeds = [\"lse-pre\", \"lse-pre\"]\n", "named twice"),
            ("[collector]\nfeeds = []\n", "collector.feeds: name at least one"),
            ("[collector]\nuser_agent = \" x\"\n", "collector.user_agent"),
            (
                "[collector]\ndmd_url = \"ftp://example.com\"\n",
                "collector.dmd_url: must be an http",
            ),
            (
                "[collector]\ndmd_url = \"https://u:p@example.com\"\n",
                "collector.dmd_url: must not",
            ),
            (
                "[collector]\ndmd_url = \"https://example.com/?k=1\"\n",
                "collector.dmd_url: must not",
            ),
            (
                "[collector]\ndmd_url = \"https://example.com/#f\"\n",
                "collector.dmd_url: must not",
            ),
            (
                "[collector]\nconcurency = 4\n",
                "collector.concurency: unknown option",
            ),
            (
                "[collector]\nconcurrency = \"4\"\n",
                "collector.concurrency: must be an integer",
            ),
            (
                "[collector]\nround_seconds = 5.0\n",
                "collector.round_seconds: must be an integer",
            ),
            (
                "[collector]\nfeeds = \"lse-pre\"\n",
                "collector.feeds: must be a list of strings",
            ),
            (
                "[collector]\ndmd_url = 1\n",
                "collector.dmd_url: must be a string",
            ),
            ("[originals]\ndir = 1\n", "originals.dir: must be a string"),
            ("[cache]\nsize = 1\n", "cache: unknown option"),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.contains(message), "{text}: {error}");
        }
        assert!(
            Settings::parse("", Path::new(""), None)
                .unwrap_err()
                .0
                .contains("database")
        );
    }
}
