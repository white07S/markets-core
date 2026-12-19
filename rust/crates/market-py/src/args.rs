//! The Python arguments, turned into market-query's request: instants, spans, series, the
//! knowledge cutoff, the version and the names of kinds and bases. Every refusal is a
//! [`RequestError`](crate::RequestError) naming the argument.

use market_core::{BatchId, SeriesId, UtcNanos};
use market_query::{Basis, Cutoff, Estimates, Knowledge, Revision, SeriesSet, Version};
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyDateTime, PyDelta, PyTzInfo, PyTzInfoAccess};

use crate::RequestError;

const NANOS_PER_MICRO: i64 = 1_000;
const MICROS_PER_SECOND: i64 = 1_000_000;
const SECONDS_PER_DAY: i64 = 86_400;

fn refuse(argument: &str, why: &str) -> PyErr {
    RequestError::new_err(format!("{argument}: {why}"))
}

/// A `datetime.timedelta` in nanoseconds, exactly; `None` beyond the range. A subclass that
/// holds nanoseconds below the microsecond (pandas' `Timedelta`, also what subtracting from a
/// pandas `Timestamp` gives) has them in `nanoseconds`, which is added: they are never dropped.
fn delta_nanos(delta: &Bound<'_, PyDelta>) -> PyResult<Option<i64>> {
    // The limited API has no accessors: the attributes are read.
    let part = |name: &str| -> PyResult<i64> { delta.getattr(name)?.extract() };
    let (days, seconds, micros) = (part("days")?, part("seconds")?, part("microseconds")?);
    let nanos = if delta.hasattr("nanoseconds")? {
        part("nanoseconds")?
    } else {
        0
    };
    if !(0..NANOS_PER_MICRO).contains(&nanos) {
        return Err(RequestError::new_err(
            "a timedelta's nanoseconds are below a microsecond",
        ));
    }
    Ok(days
        .checked_mul(SECONDS_PER_DAY)
        .and_then(|total| total.checked_add(seconds))
        .and_then(|total| total.checked_mul(MICROS_PER_SECOND))
        .and_then(|total| total.checked_add(micros))
        .and_then(|total| total.checked_mul(NANOS_PER_MICRO))
        .and_then(|total| total.checked_add(nanos)))
}

/// An instant: a `datetime` with a time zone (a pandas `Timestamp` keeps its nanoseconds), or an
/// integer of nanoseconds since the Unix epoch in UTC. A naive `datetime` is refused: it names
/// no instant.
pub(crate) fn instant(argument: &str, value: &Bound<'_, PyAny>) -> PyResult<UtcNanos> {
    if let Ok(datetime) = value.cast::<PyDateTime>() {
        if datetime.get_tzinfo().is_none() {
            return Err(refuse(
                argument,
                "a datetime without a time zone names no instant",
            ));
        }
        let py = value.py();
        let epoch = PyDateTime::new(py, 1970, 1, 1, 0, 0, 0, 0, Some(&PyTzInfo::utc(py)?.to_owned()))?;
        let since = datetime.sub(epoch)?;
        let since = since
            .cast::<PyDelta>()
            .map_err(|_| refuse(argument, "not a datetime that subtracts to a timedelta"))?;
        return delta_nanos(since)?
            .map(UtcNanos::from_nanos)
            .ok_or_else(|| refuse(argument, "outside the nanosecond range"));
    }
    match value.extract::<i64>() {
        Ok(nanos) => Ok(UtcNanos::from_nanos(nanos)),
        Err(_) => Err(PyTypeError::new_err(format!(
            "{argument}: a datetime with a time zone, or nanoseconds since the epoch as an int"
        ))),
    }
}

/// A span of time, above zero: a `datetime.timedelta`, or an integer of nanoseconds.
pub(crate) fn span(argument: &str, value: &Bound<'_, PyAny>) -> PyResult<i64> {
    let nanos = if let Ok(delta) = value.cast::<PyDelta>() {
        delta_nanos(delta)?.ok_or_else(|| refuse(argument, "outside the nanosecond range"))?
    } else {
        value
            .extract::<i64>()
            .map_err(|_| PyTypeError::new_err(format!("{argument}: a timedelta, or nanoseconds as an int")))?
    };
    if nanos > 0 {
        Ok(nanos)
    } else {
        Err(refuse(argument, "must be longer than zero"))
    }
}

/// The series ids.
pub(crate) fn series(ids: Vec<i64>) -> PyResult<SeriesSet> {
    let ids = ids
        .into_iter()
        .map(|id| SeriesId::new(id).map_err(|error| refuse("series", &error.to_string())))
        .collect::<PyResult<Vec<_>>>()?;
    SeriesSet::new(ids).map_err(|error| refuse("series", &error.to_string()))
}

/// What may be known: `"latest"`, or a cutoff instant with how estimated availabilities count.
/// `estimates` is checked either way; with `"latest"` every row counts, its availability
/// observed or estimated, so it has nothing to decide.
pub(crate) fn knowledge(value: &Bound<'_, PyAny>, estimates: &str) -> PyResult<Knowledge> {
    let estimates = match estimates {
        "exclude" => Estimates::Exclude,
        "admit" => Estimates::Admit,
        _ => return Err(refuse("estimates", "\"exclude\" or \"admit\"")),
    };
    if let Ok(text) = value.extract::<String>() {
        return if text == "latest" {
            Ok(Knowledge::Latest)
        } else {
            Err(refuse(
                "knowledge",
                "\"latest\", or a cutoff as a datetime with a time zone or nanoseconds",
            ))
        };
    }
    Ok(Knowledge::Cutoff(Cutoff {
        at: instant("knowledge", value)?,
        estimates,
    }))
}

/// The revision to answer as of: `None` for the visible one, or `(batch, reviews)` as an
/// answer named it.
pub(crate) fn version(value: Option<(i64, u64)>) -> PyResult<Version> {
    match value {
        None => Ok(Version::Visible),
        Some((batch, reviews)) => Ok(Version::Pinned(Revision {
            batch: BatchId::new(batch).map_err(|error| refuse("version", &error.to_string()))?,
            reviews,
        })),
    }
}

/// The view of the trades.
pub(crate) fn basis(value: &str) -> PyResult<Basis> {
    match value {
        "effective" => Ok(Basis::Effective),
        "as_published" => Ok(Basis::AsPublished),
        _ => Err(refuse("basis", "\"effective\" or \"as_published\"")),
    }
}

/// Trades or quotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Trades,
    Quotes,
}

pub(crate) fn kind(value: &str) -> PyResult<Kind> {
    match value {
        "trades" => Ok(Kind::Trades),
        "quotes" => Ok(Kind::Quotes),
        _ => Err(refuse("kind", "\"trades\" or \"quotes\"")),
    }
}
