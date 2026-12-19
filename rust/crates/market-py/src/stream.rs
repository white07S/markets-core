//! `replay`: one request read a chunk of time at a time, as a stream of record batches. The
//! first chunk is read when the replay starts and names the revision; every later chunk pins
//! it, so the stream is the answer of one revision however long it takes to read. Chunks are
//! disjoint and in time order, and each is answered with the rules over the whole of every
//! trade chain it touches, so the stream holds the same rows as one request over the range.

use std::sync::{Arc, Mutex};

use arrow_array::RecordBatch;
use arrow_pyarrow::ToPyArrow;
use arrow_schema::SchemaRef;
use market_core::UtcNanos;
use market_query::{Request, TimeRange, Version};
use postgres::Client;
use pyo3::prelude::*;

use crate::{Answered, Ask, Failure, ask};

/// A replay under way.
pub(crate) struct Replay {
    client: Arc<Mutex<Client>>,
    request: Request,
    what: Ask,
    chunk: i64,
    /// The start of the next chunk to read; at or after the range's end when done.
    next: UtcNanos,
    /// The first chunk, read when the replay started.
    first: Option<RecordBatch>,
    schema: SchemaRef,
}

impl Replay {
    /// Reads the first chunk of `request`, which names the revision the rest is read as of.
    /// When no batch is visible and none is pinned, the replay is empty.
    pub(crate) fn start(
        client: Arc<Mutex<Client>>,
        request: Request,
        what: Ask,
        chunk: i64,
    ) -> Result<Self, Failure> {
        let mut replay = Self {
            schema: Arc::new(arrow_schema::Schema::empty()),
            client,
            request,
            what,
            chunk,
            next: UtcNanos::from_nanos(0),
            first: None,
        };
        replay.next = replay.request.range.start();
        let Answered { revision, batch } = replay.read()?;
        replay.schema = batch.schema();
        match revision {
            Some(revision) => replay.request.version = Version::Pinned(revision),
            None => replay.next = replay.request.range.end(),
        }
        replay.first = Some(batch);
        Ok(replay)
    }

    /// Reads the chunk at `next`, and moves `next` past it.
    fn read(&mut self) -> Result<Answered, Failure> {
        let end = self.request.range.end();
        let stop = self
            .next
            .nanos()
            .checked_add(self.chunk)
            .map_or(end, |stop| UtcNanos::from_nanos(stop.min(end.nanos())));
        let range = TimeRange::new(self.next, stop)?;
        let request = Request {
            range,
            ..self.request.clone()
        };
        let answered = ask(&self.client, &request, self.what)?;
        self.next = stop;
        Ok(answered)
    }
}

impl Replay {
    /// The next chunk that has rows, `None` once the range is read.
    fn next_batch(&mut self) -> Result<Option<RecordBatch>, Failure> {
        if let Some(first) = self.first.take().filter(|batch| batch.num_rows() > 0) {
            return Ok(Some(first));
        }
        while self.next < self.request.range.end() {
            let answered = self
                .read()
                .inspect_err(|_| self.next = self.request.range.end())?;
            if answered.batch.num_rows() > 0 {
                // The batch's schema differs from the first's only in the revision the
                // metadata names, which is the same: it is pinned.
                return Ok(Some(answered.batch.with_schema(Arc::clone(&self.schema))?));
            }
        }
        Ok(None)
    }

    /// The schema every chunk has.
    pub(crate) fn schema(&self) -> SchemaRef {
        Arc::clone(&self.schema)
    }
}

/// The chunks of a replay, as a Python iterator of `pyarrow.RecordBatch`. `replay` wraps it
/// in a `pyarrow.RecordBatchReader`; a chunk that fails raises the same exceptions as the other
/// functions (`MarketError` and its subclasses), which pyarrow passes on as they are.
#[pyclass(module = "market_py")]
pub(crate) struct Chunks {
    replay: Replay,
}

impl Chunks {
    pub(crate) const fn new(replay: Replay) -> Self {
        Self { replay }
    }
}

#[pymethods]
impl Chunks {
    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__<'py>(&mut self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let replay = &mut self.replay;
        match py.detach(|| replay.next_batch())? {
            Some(batch) => Ok(Some(batch.to_pyarrow(py)?)),
            None => Ok(None),
        }
    }
}
