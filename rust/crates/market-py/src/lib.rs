//! Python bindings for research: `latest`, `bars`, `events`, `snapshot` and `replay`, each
//! answered by `market-query` and returned as Arrow (pyarrow). Nothing here decides which rows
//! count or how bars are built; it turns Python arguments into a request, runs it with the
//! interpreter released, and lays the answer out in columns.
//!
//! Every function takes a knowledge cutoff, or `"latest"` said explicitly, so a research result
//! is point in time by default.

mod args;
mod columns;
mod stream;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use arrow_array::RecordBatch;
use arrow_pyarrow::{IntoPyArrow, Table, ToPyArrow};
use market_core::UtcNanos;
use market_query::{
    Answer, Basis, NoArchive, QueryError, Request, Resolution, Revision, Store as QueryStore, StoreError,
    TimeRange,
};
use postgres::{Client, NoTls};
use pyo3::create_exception;
use pyo3::exceptions::{PyException, PyValueError};
use pyo3::prelude::*;

use crate::args::Kind;
use crate::columns::ColumnError;

create_exception!(market_py, MarketError, PyException, "A request was not answered.");
create_exception!(
    market_py,
    RequestError,
    MarketError,
    "The request cannot be answered as asked; nothing was read."
);
create_exception!(
    market_py,
    UnknownSeriesError,
    MarketError,
    "A series the request names does not exist."
);
create_exception!(
    market_py,
    NotVisibleError,
    MarketError,
    "The pinned version is not visible yet."
);
create_exception!(
    market_py,
    SourceError,
    MarketError,
    "The store could not be read; retrying may succeed."
);

/// How long one connection attempt may take, unless the URL says.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The span `replay` reads at a time unless told: an hour.
const HOUR_NS: i64 = 3_600_000_000_000;

/// Why a call failed, before it becomes a Python exception.
#[derive(Debug)]
pub(crate) enum Failure {
    Query(StoreError<NoArchive>),
    Columns(ColumnError),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Query(error) => error.fmt(f),
            Self::Columns(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Failure {}

impl From<StoreError<NoArchive>> for Failure {
    fn from(error: StoreError<NoArchive>) -> Self {
        Self::Query(error)
    }
}

impl From<market_query::RequestError> for Failure {
    fn from(error: market_query::RequestError) -> Self {
        Self::Query(QueryError::Request(error))
    }
}

impl From<arrow_schema::ArrowError> for Failure {
    fn from(error: arrow_schema::ArrowError) -> Self {
        Self::Columns(ColumnError::Arrow(error))
    }
}

impl From<ColumnError> for Failure {
    fn from(error: ColumnError) -> Self {
        Self::Columns(error)
    }
}

impl From<Failure> for PyErr {
    fn from(failure: Failure) -> Self {
        let message = failure.to_string();
        match failure {
            Failure::Query(QueryError::Request(_)) => RequestError::new_err(message),
            Failure::Query(QueryError::UnknownSeries(_)) => UnknownSeriesError::new_err(message),
            Failure::Query(QueryError::NotVisible { .. }) => NotVisibleError::new_err(message),
            Failure::Query(QueryError::Source(_)) => SourceError::new_err(message),
            Failure::Query(QueryError::IncompleteSource(_) | QueryError::Bar(_)) | Failure::Columns(_) => {
                MarketError::new_err(message)
            }
        }
    }
}

/// The recent store, through one database session with read access (the `markets_read` role).
/// Calls from several threads take turns on the session.
#[pyclass(frozen, module = "market_py")]
struct Store {
    client: Arc<Mutex<Client>>,
}

#[pymethods]
impl Store {
    /// Connects to `url` (`postgresql://user@host:5432/dbname`), with the password from the
    /// environment variable `password_env` when given. Without TLS: a server that requires it
    /// refuses the session.
    #[new]
    #[pyo3(signature = (url, *, password_env = None))]
    fn new(py: Python<'_>, url: &str, password_env: Option<&str>) -> PyResult<Self> {
        // The parser's message is not shown: it can quote the URL, which may hold a password.
        let mut config: postgres::Config = url
            .parse()
            .map_err(|_| PyValueError::new_err("url: not a PostgreSQL connection URL"))?;
        if let Some(name) = password_env {
            let password = std::env::var(name).map_err(|_| {
                PyValueError::new_err(format!(
                    "password_env: the environment variable {name} is not set"
                ))
            })?;
            config.password(password);
        }
        if config.get_connect_timeout().is_none() {
            config.connect_timeout(CONNECT_TIMEOUT);
        }
        if config.get_application_name().is_none() {
            config.application_name("market-py");
        }
        let client = py
            .detach(|| config.connect(NoTls))
            .map_err(|error| SourceError::new_err(format!("could not connect: {error}")))?;
        Ok(Self {
            client: Arc::new(Mutex::new(client)),
        })
    }
}

/// What to ask the store for.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Ask {
    Trades,
    Quotes,
    LatestTrades,
    LatestQuotes,
    TradeBars(Resolution),
    QuoteBars,
}

impl Ask {
    fn rows(kind: Kind) -> Self {
        match kind {
            Kind::Trades => Self::Trades,
            Kind::Quotes => Self::Quotes,
        }
    }
}

/// An answer's revision and its columns.
pub(crate) struct Answered {
    revision: Option<Revision>,
    batch: RecordBatch,
}

fn laid_out<T>(
    answer: Answer<Vec<T>>,
    layout: fn(&[T], columns::Metadata) -> Result<RecordBatch, ColumnError>,
) -> Result<Answered, Failure> {
    let batch = layout(&answer.data, columns::metadata(answer.revision, answer.read))?;
    Ok(Answered {
        revision: answer.revision,
        batch,
    })
}

/// Asks the store through `client`, and lays the answer out. Runs without the interpreter.
pub(crate) fn ask(client: &Mutex<Client>, request: &Request, ask: Ask) -> Result<Answered, Failure> {
    let mut client = client.lock().unwrap_or_else(PoisonError::into_inner);
    let mut store = QueryStore::new(&mut client);
    match ask {
        Ask::Trades => laid_out(store.trades(request)?, columns::trades),
        Ask::Quotes => laid_out(store.quotes(request)?, columns::quotes),
        Ask::LatestTrades => laid_out(store.latest_trades(request)?, columns::trades),
        Ask::LatestQuotes => laid_out(store.latest_quotes(request)?, columns::quotes),
        Ask::TradeBars(resolution) => laid_out(store.trade_bars(request, resolution)?, columns::trade_bars),
        Ask::QuoteBars => laid_out(store.quote_bars(request)?, columns::quote_bars),
    }
}

/// Runs `ask` with the interpreter released and returns a `pyarrow.Table`.
fn table<'py>(py: Python<'py>, store: &Store, request: &Request, what: Ask) -> PyResult<Bound<'py, PyAny>> {
    let client = Arc::clone(&store.client);
    let answered = py.detach(|| ask(&client, request, what))?;
    let schema = answered.batch.schema();
    Table::try_new(vec![answered.batch], schema)
        .map_err(|error| MarketError::new_err(error.to_string()))?
        .into_pyarrow(py)
}

/// The parts every request has.
struct Common {
    series: market_query::SeriesSet,
    knowledge: market_query::Knowledge,
    version: market_query::Version,
}

fn common(
    series: Vec<i64>,
    knowledge: &Bound<'_, PyAny>,
    estimates: &str,
    version: Option<(i64, u64)>,
) -> PyResult<Common> {
    Ok(Common {
        series: args::series(series)?,
        knowledge: args::knowledge(knowledge, estimates)?,
        version: args::version(version)?,
    })
}

fn request(common: Common, start: UtcNanos, end: UtcNanos, basis: Basis) -> PyResult<Request> {
    let range =
        TimeRange::new(start, end).map_err(|error| RequestError::new_err(format!("range: {error}")))?;
    Ok(Request {
        series: common.series,
        range,
        basis,
        knowledge: common.knowledge,
        version: common.version,
    })
}

/// The trade reports or quotes of `series` in `[start, end)`, one row each.
#[pyfunction]
#[pyo3(signature = (store, series, start, end, *, knowledge, kind, basis = "effective", estimates = "exclude", version = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python signature, keyword-only after `end`"
)]
fn events<'py>(
    py: Python<'py>,
    store: &Store,
    series: Vec<i64>,
    start: &Bound<'py, PyAny>,
    end: &Bound<'py, PyAny>,
    knowledge: &Bound<'py, PyAny>,
    kind: &str,
    basis: &str,
    estimates: &str,
    version: Option<(i64, u64)>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = request(
        common(series, knowledge, estimates, version)?,
        args::instant("start", start)?,
        args::instant("end", end)?,
        args::basis(basis)?,
    )?;
    table(py, store, &request, Ask::rows(args::kind(kind)?))
}

/// Bars of `series` over `[start, end)`: effective trade bars of `minutes` minutes, or quote
/// minute bars.
#[pyfunction]
#[pyo3(signature = (store, series, start, end, *, knowledge, kind, minutes = 1, estimates = "exclude", version = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python signature, keyword-only after `end`"
)]
fn bars<'py>(
    py: Python<'py>,
    store: &Store,
    series: Vec<i64>,
    start: &Bound<'py, PyAny>,
    end: &Bound<'py, PyAny>,
    knowledge: &Bound<'py, PyAny>,
    kind: &str,
    minutes: u32,
    estimates: &str,
    version: Option<(i64, u64)>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = request(
        common(series, knowledge, estimates, version)?,
        args::instant("start", start)?,
        args::instant("end", end)?,
        Basis::Effective,
    )?;
    let what = match args::kind(kind)? {
        Kind::Trades => Ask::TradeBars(
            Resolution::minutes(minutes)
                .map_err(|error| RequestError::new_err(format!("minutes: {error}")))?,
        ),
        Kind::Quotes if minutes == 1 => Ask::QuoteBars,
        Kind::Quotes => {
            return Err(RequestError::new_err("minutes: quote bars are one minute long"));
        }
    };
    table(py, store, &request, what)
}

/// The last trade or quote of each series among those in `[start, end)`: for trades, the
/// effective report published last.
#[pyfunction]
#[pyo3(signature = (store, series, start, end, *, knowledge, kind, basis = "effective", estimates = "exclude", version = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python signature, keyword-only after `end`"
)]
fn latest<'py>(
    py: Python<'py>,
    store: &Store,
    series: Vec<i64>,
    start: &Bound<'py, PyAny>,
    end: &Bound<'py, PyAny>,
    knowledge: &Bound<'py, PyAny>,
    kind: &str,
    basis: &str,
    estimates: &str,
    version: Option<(i64, u64)>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = request(
        common(series, knowledge, estimates, version)?,
        args::instant("start", start)?,
        args::instant("end", end)?,
        args::basis(basis)?,
    )?;
    let what = match args::kind(kind)? {
        Kind::Trades => Ask::LatestTrades,
        Kind::Quotes => Ask::LatestQuotes,
    };
    table(py, store, &request, what)
}

/// The book of each series at the instant `at`: its last quote distributed in
/// `(at - lookback, at]`.
#[pyfunction]
#[pyo3(signature = (store, series, at, *, knowledge, lookback, estimates = "exclude", version = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python signature, keyword-only after `at`"
)]
fn snapshot<'py>(
    py: Python<'py>,
    store: &Store,
    series: Vec<i64>,
    at: &Bound<'py, PyAny>,
    knowledge: &Bound<'py, PyAny>,
    lookback: &Bound<'py, PyAny>,
    estimates: &str,
    version: Option<(i64, u64)>,
) -> PyResult<Bound<'py, PyAny>> {
    let at = args::instant("at", at)?;
    let lookback = args::span("lookback", lookback)?;
    // The range is half-open: it ends just after `at`, so a quote at `at` is in it.
    let after = at.nanos().checked_add(1);
    let start = after.and_then(|after| after.checked_sub(lookback));
    let (Some(start), Some(end)) = (start, after) else {
        return Err(RequestError::new_err("at: outside the nanosecond range"));
    };
    let request = request(
        common(series, knowledge, estimates, version)?,
        UtcNanos::from_nanos(start),
        UtcNanos::from_nanos(end),
        Basis::Effective,
    )?;
    table(py, store, &request, Ask::LatestQuotes)
}

/// The trade reports or quotes of `series` in `[start, end)` as a `pyarrow.RecordBatchReader`,
/// read one `chunk` of time at a time (an hour unless given), every chunk as of the revision of the first.
#[pyfunction]
#[pyo3(signature = (store, series, start, end, *, knowledge, kind, basis = "effective", chunk = None, estimates = "exclude", version = None))]
#[expect(
    clippy::too_many_arguments,
    reason = "the Python signature, keyword-only after `end`"
)]
fn replay<'py>(
    py: Python<'py>,
    store: &Store,
    series: Vec<i64>,
    start: &Bound<'py, PyAny>,
    end: &Bound<'py, PyAny>,
    knowledge: &Bound<'py, PyAny>,
    kind: &str,
    basis: &str,
    chunk: Option<&Bound<'py, PyAny>>,
    estimates: &str,
    version: Option<(i64, u64)>,
) -> PyResult<Bound<'py, PyAny>> {
    let request = request(
        common(series, knowledge, estimates, version)?,
        args::instant("start", start)?,
        args::instant("end", end)?,
        args::basis(basis)?,
    )?;
    let chunk = chunk.map_or(Ok(HOUR_NS), |chunk| args::span("chunk", chunk))?;
    let what = Ask::rows(args::kind(kind)?);
    let client = Arc::clone(&store.client);
    let replay = py.detach(|| stream::Replay::start(client, request, what, chunk))?;
    let schema = replay.schema().to_pyarrow(py)?;
    let chunks = Bound::new(py, stream::Chunks::new(replay))?;
    py.import("pyarrow")?
        .getattr("RecordBatchReader")?
        .call_method1("from_batches", (schema, chunks))
}

#[pymodule]
fn market_py(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    module.add_class::<Store>()?;
    module.add_class::<stream::Chunks>()?;
    module.add_function(wrap_pyfunction!(latest, module)?)?;
    module.add_function(wrap_pyfunction!(bars, module)?)?;
    module.add_function(wrap_pyfunction!(events, module)?)?;
    module.add_function(wrap_pyfunction!(snapshot, module)?)?;
    module.add_function(wrap_pyfunction!(replay, module)?)?;
    module.add("MarketError", py.get_type::<MarketError>())?;
    module.add("RequestError", py.get_type::<RequestError>())?;
    module.add("UnknownSeriesError", py.get_type::<UnknownSeriesError>())?;
    module.add("NotVisibleError", py.get_type::<NotVisibleError>())?;
    module.add("SourceError", py.get_type::<SourceError>())?;
    module.add("DECIMAL_SCALE", columns::SCALE)?;
    Ok(())
}
