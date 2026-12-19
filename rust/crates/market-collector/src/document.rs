//! `markets.toml` read as TOML tables, each option taken by its key.
//!
//! The TOML library parses the file; this module only takes values out of the tables it gives,
//! and checks their TOML types. Every refusal names the key (`collector.concurrency: must be an
//! integer`) and never quotes a value: a value may be a secret pasted in the wrong place, and a
//! deserializer's own message would show it.

use toml::{Table, Value};

use crate::SettingsError;

/// The sections of `markets.toml`, as `python/src/markets_core/settings.py` knows them.
pub const SECTIONS: [&str; 10] = [
    "database",
    "collector",
    "originals",
    "s3",
    "archive",
    "evict",
    "retention",
    "api",
    "names",
    "engine",
];

/// A parsed `markets.toml`: its sections are known by name; their options are checked by the
/// program that uses them.
#[derive(Debug, Clone)]
pub struct Document {
    root: Table,
}

/// One section of a [`Document`] (empty when the file leaves it out).
#[derive(Debug, Clone, Copy)]
pub struct Section<'a> {
    name: &'static str,
    table: Option<&'a Table>,
}

fn refuse(key: &str, why: &str) -> SettingsError {
    SettingsError(format!("{key}: {why}"))
}

impl Document {
    /// Parses `text` and refuses an unknown section.
    ///
    /// # Errors
    /// Not TOML (with the line, never the text), or a top-level key that is not a section.
    pub fn parse(text: &str) -> Result<Self, SettingsError> {
        let root: Table = text.parse().map_err(|error: toml::de::Error| {
            let line = error.span().map_or(String::new(), |span| {
                let before = text.get(..span.start).unwrap_or_default();
                format!(" at line {}", before.matches('\n').count().saturating_add(1))
            });
            SettingsError(format!("not valid TOML{line}: {}", error.message().trim_end()))
        })?;
        if let Some(key) = root.keys().find(|key| !SECTIONS.contains(&key.as_str())) {
            return Err(refuse(key, "unknown option"));
        }
        for name in SECTIONS {
            if root.get(name).is_some_and(|value| !value.is_table()) {
                return Err(refuse(name, "must be a table"));
            }
        }
        Ok(Self { root })
    }

    /// The section `name`; empty when absent.
    #[must_use]
    pub fn section(&self, name: &'static str) -> Section<'_> {
        Section {
            name,
            table: self.root.get(name).and_then(Value::as_table),
        }
    }

    /// The section `name`, if the file gives it.
    #[must_use]
    pub fn optional(&self, name: &'static str) -> Option<Section<'_>> {
        let section = self.section(name);
        section.table.map(|_| section)
    }

    /// The section `name`, which the file must give.
    ///
    /// # Errors
    /// `<name>: required` when it is absent.
    pub fn required(&self, name: &'static str) -> Result<Section<'_>, SettingsError> {
        let section = self.section(name);
        section
            .table
            .map(|_| section)
            .ok_or_else(|| refuse(name, "required"))
    }
}

impl<'a> Section<'a> {
    fn key(&self, key: &str) -> String {
        format!("{}.{key}", self.name)
    }

    fn get(&self, key: &str) -> Option<&'a Value> {
        self.table.and_then(|table| table.get(key))
    }

    /// Refuses any option of the section not in `known`.
    ///
    /// # Errors
    /// `<section>.<key>: unknown option`.
    pub fn only(&self, known: &[&str]) -> Result<(), SettingsError> {
        match self
            .table
            .and_then(|table| table.keys().find(|key| !known.contains(&key.as_str())))
        {
            Some(key) => Err(refuse(&self.key(key), "unknown option")),
            None => Ok(()),
        }
    }

    /// A string option.
    ///
    /// # Errors
    /// `<key>: must be a string`.
    pub fn string(&self, key: &str) -> Result<Option<&'a str>, SettingsError> {
        self.get(key)
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| refuse(&self.key(key), "must be a string"))
            })
            .transpose()
    }

    /// A string option the section must give.
    ///
    /// # Errors
    /// `<key>: required`, or `<key>: must be a string`.
    pub fn required_string(&self, key: &str) -> Result<&'a str, SettingsError> {
        self.string(key)?
            .ok_or_else(|| refuse(&self.key(key), "required"))
    }

    /// An integer option (TOML's integers: `"4"` and `4.0` are not).
    ///
    /// # Errors
    /// `<key>: must be an integer`.
    pub fn integer(&self, key: &str) -> Result<Option<i64>, SettingsError> {
        self.get(key)
            .map(|value| {
                value
                    .as_integer()
                    .ok_or_else(|| refuse(&self.key(key), "must be an integer"))
            })
            .transpose()
    }

    /// A list of strings.
    ///
    /// # Errors
    /// `<key>: must be a list of strings`.
    pub fn strings(&self, key: &str) -> Result<Option<Vec<&'a str>>, SettingsError> {
        self.get(key)
            .map(|value| {
                value
                    .as_array()
                    .and_then(|items| items.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
                    .ok_or_else(|| refuse(&self.key(key), "must be a list of strings"))
            })
            .transpose()
    }
}
