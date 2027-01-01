//! Nasdaq's stock screener: one row per US-listed symbol, as its download gives it.

use serde::Deserialize;

/// What kind of security a symbol is, read from its name: the screener has no field for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Kind {
    /// Common or ordinary shares.
    Common,
    /// Depositary shares of a foreign company.
    Depositary,
    /// Preferred shares, depositary shares of preferred stock included.
    Preferred,
    /// A warrant.
    Warrant,
    /// A subscription or other right.
    Right,
    /// A unit of several securities.
    Unit,
    /// An exchange-listed note or debenture.
    Note,
}

impl Kind {
    /// As `fundamentals.universe_member.kind` has it.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::Common => "common",
            Self::Depositary => "depositary",
            Self::Preferred => "preferred",
            Self::Warrant => "warrant",
            Self::Right => "right",
            Self::Unit => "unit",
            Self::Note => "note",
        }
    }

    /// The `ref.instrument_class` of such a security.
    #[must_use]
    pub fn class(self) -> &'static str {
        match self {
            Self::Common | Self::Depositary | Self::Preferred => "share_class",
            Self::Note => "debt",
            Self::Warrant | Self::Right | Self::Unit => "other",
        }
    }

    fn of(name: &str) -> Self {
        let name = name.to_ascii_lowercase();
        let has = |words: &[&str]| {
            name.split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| words.contains(&word))
        };
        if has(&["warrant", "warrants"]) {
            Self::Warrant
        } else if has(&["right", "rights"]) {
            Self::Right
        } else if has(&["unit", "units"]) && !has(&["common", "partnership", "partner", "partners", "lp"]) {
            Self::Unit
        } else if has(&["preferred", "preference"]) {
            Self::Preferred
        } else if has(&["note", "notes", "debenture", "debentures"]) {
            Self::Note
        } else if has(&["depositary", "ads", "adr"]) {
            Self::Depositary
        } else {
            Self::Common
        }
    }
}

/// One symbol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The symbol as Nasdaq writes it (`BRK/B`, `ABR^D`), without padding.
    pub symbol: String,
    /// The security's name.
    pub name: String,
    /// What it is, from its name.
    pub kind: Kind,
    /// The company's country, as worded there.
    pub country: Option<String>,
    /// Nasdaq's sector.
    pub sector: Option<String>,
    /// Nasdaq's industry.
    pub industry: Option<String>,
    /// The year it was first offered.
    pub ipo_year: Option<i16>,
}

#[derive(Deserialize)]
struct Answer {
    data: Data,
}
#[derive(Deserialize)]
struct Data {
    rows: Vec<Raw>,
}
#[derive(Deserialize)]
struct Raw {
    symbol: String,
    name: String,
    country: Option<String>,
    sector: Option<String>,
    industry: Option<String>,
    ipoyear: Option<String>,
}

fn given(text: Option<String>) -> Option<String> {
    text.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty())
}

/// Reads the answer of a screener download.
///
/// # Errors
/// The bytes are not that JSON.
pub fn parse(bytes: &[u8]) -> Result<Vec<Row>, serde_json::Error> {
    let answer: Answer = serde_json::from_slice(bytes)?;
    Ok(answer
        .data
        .rows
        .into_iter()
        .map(|raw| {
            let name = raw.name.trim().to_owned();
            Row {
                symbol: raw.symbol.trim().to_owned(),
                kind: Kind::of(&name),
                name,
                country: given(raw.country),
                sector: given(raw.sector),
                industry: given(raw.industry),
                ipo_year: given(raw.ipoyear).and_then(|year| year.parse().ok()),
            }
        })
        .collect())
}

/// How the SEC's ticker map may write the same symbol, likeliest first: `BRK-B` for `BRK/B`,
/// `ABR-PD` for the preferred `ABR^D`, `AAC-UN` for the unit `AAC.U`, `-WT` for warrants.
#[must_use]
pub fn sec_tickers(symbol: &str) -> Vec<String> {
    let mut forms = vec![symbol.replace(['/', '.'], "-")];
    if let Some((stem, series)) = symbol.split_once('^') {
        forms.push(format!("{stem}-P{series}"));
    }
    if let Some(stem) = symbol.strip_suffix(".U") {
        forms.push(format!("{stem}-UN"));
    }
    if let Some(stem) = symbol.strip_suffix(".WS").or_else(|| symbol.strip_suffix(".W")) {
        forms.push(format!("{stem}-WT"));
    }
    forms
}
