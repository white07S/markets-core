//! The queue between landing and parsing, bounded in files and in bytes.
//!
//! A file counts against both bounds from the moment it is pushed until its consumer calls
//! [`ByteQueue::release`] after handling it, so the bounds cover the bytes waiting and the bytes
//! being parsed. A producer that would exceed a bound waits: the producers are this process's
//! own downloads, and making them wait is the back-pressure that slows downloading to the speed
//! of parsing and committing. One file larger than the byte bound is admitted when nothing else
//! is held, so it cannot block the queue for ever.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// The two bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bounds {
    pub(crate) files: usize,
    pub(crate) bytes: u64,
}

/// What the queue holds now and held at most, and how often a producer had to wait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueUsage {
    /// Files queued or being handled now.
    pub files: usize,
    /// Their bytes.
    pub bytes: u64,
    /// The most files held at once.
    pub peak_files: usize,
    /// The most bytes held at once.
    pub peak_bytes: u64,
    /// Pushes that had to wait for room.
    pub waits: u64,
}

struct State<T> {
    items: VecDeque<(T, u64)>,
    closed: bool,
    usage: QueueUsage,
    bytes_by_source: BTreeMap<usize, u64>,
}

pub(crate) struct ByteQueue<T> {
    bounds: Bounds,
    state: Mutex<State<T>>,
    changed: Condvar,
}

impl<T> ByteQueue<T> {
    pub(crate) fn new(bounds: Bounds) -> Self {
        Self {
            bounds,
            state: Mutex::new(State {
                items: VecDeque::new(),
                closed: false,
                usage: QueueUsage::default(),
                bytes_by_source: BTreeMap::new(),
            }),
            changed: Condvar::new(),
        }
    }

    // No code panics while holding the lock, so a poisoned lock cannot hold a broken state; and
    // a panic elsewhere already ends the run through the thread scope.
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, guard: MutexGuard<'a, State<T>>) -> MutexGuard<'a, State<T>> {
        self.changed.wait(guard).unwrap_or_else(PoisonError::into_inner)
    }

    /// Adds `item` of `bytes`, waiting while it would exceed a bound. Gives the item back if the
    /// queue is closed.
    pub(crate) fn push(&self, source: usize, item: T, bytes: u64) -> Result<(), T> {
        let mut state = self.lock();
        let mut waited = false;
        loop {
            if state.closed {
                return Err(item);
            }
            let held = state.usage;
            let fits = held.files == 0
                || (held.files < self.bounds.files && held.bytes.saturating_add(bytes) <= self.bounds.bytes);
            if fits {
                break;
            }
            if !waited {
                waited = true;
                state.usage.waits = state.usage.waits.saturating_add(1);
            }
            state = self.wait(state);
        }
        let usage = &mut state.usage;
        usage.files = usage.files.saturating_add(1);
        usage.bytes = usage.bytes.saturating_add(bytes);
        usage.peak_files = usage.peak_files.max(usage.files);
        usage.peak_bytes = usage.peak_bytes.max(usage.bytes);
        let held = state.bytes_by_source.entry(source).or_default();
        *held = held.saturating_add(bytes);
        state.items.push_back((item, bytes));
        drop(state);
        self.changed.notify_all();
        Ok(())
    }

    /// The next item and its size, waiting for one; `None` once the queue is closed and empty.
    /// Call [`Self::release`] with the item's source and size when done with it.
    pub(crate) fn pop(&self) -> Option<(T, u64)> {
        let mut state = self.lock();
        loop {
            if let Some(item) = state.items.pop_front() {
                return Some(item);
            }
            if state.closed {
                return None;
            }
            state = self.wait(state);
        }
    }

    /// Frees the room of a popped item.
    pub(crate) fn release(&self, source: usize, bytes: u64) {
        let mut state = self.lock();
        let held = state.bytes_by_source.entry(source).or_default();
        *held = held.saturating_sub(bytes);
        state.usage.files = state.usage.files.saturating_sub(1);
        state.usage.bytes = state.usage.bytes.saturating_sub(bytes);
        drop(state);
        self.changed.notify_all();
    }

    /// Refuses further pushes; consumers take what is queued, then get `None`.
    pub(crate) fn close(&self) {
        self.lock().closed = true;
        self.changed.notify_all();
    }

    /// Empties the queue and accepts pushes again, for the next run. Nothing of an earlier run is
    /// held any more (its workers are joined), but one that panicked never released its file's
    /// room, and a closed queue may still hold files nobody took: every queued file is also
    /// kept, so the next run's recovery queues it again.
    pub(crate) fn reopen(&self) {
        let mut state = self.lock();
        state.items.clear();
        state.bytes_by_source.clear();
        state.usage.files = 0;
        state.usage.bytes = 0;
        state.closed = false;
    }

    /// Whether the queue was closed (at the end of a run, or by a worker that panicked).
    pub(crate) fn is_closed(&self) -> bool {
        self.lock().closed
    }

    pub(crate) fn bytes_by_source(&self) -> BTreeMap<usize, u64> {
        self.lock().bytes_by_source.clone()
    }

    pub(crate) fn usage(&self) -> QueueUsage {
        self.lock().usage
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{Bounds, ByteQueue};

    #[test]
    fn a_file_larger_than_the_byte_bound_passes_alone() {
        let queue = ByteQueue::new(Bounds { files: 4, bytes: 10 });
        queue.push(0, "big", 100).unwrap();
        assert_eq!(queue.pop(), Some(("big", 100)));
        queue.release(0, 100);
        queue.push(0, "small", 5).unwrap();
        assert_eq!(queue.usage().peak_bytes, 100);
    }

    #[test]
    fn a_full_queue_makes_the_producer_wait_until_release() {
        let queue = ByteQueue::new(Bounds {
            files: 2,
            bytes: 1_000,
        });
        queue.push(0, 1, 10).unwrap();
        queue.push(1, 2, 10).unwrap();
        let pushed = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                queue.push(0, 3, 10).unwrap();
                pushed.store(1, Ordering::SeqCst);
            });
            // The producer cannot finish before a release: two files are held.
            let (first, bytes) = queue.pop().unwrap();
            assert_eq!(first, 1);
            assert_eq!(pushed.load(Ordering::SeqCst), 0);
            let held = queue.bytes_by_source();
            queue.release(0, bytes);
            assert_eq!(held[&0], 10);
            assert_eq!(held[&1], 10);
        });
        assert_eq!(pushed.load(Ordering::SeqCst), 1);
        assert_eq!(queue.usage().peak_files, 2);
    }

    #[test]
    fn reopening_frees_the_room_a_lost_consumer_never_released() {
        let queue = ByteQueue::new(Bounds { files: 1, bytes: 100 });
        queue.push(0, 'a', 1).unwrap();
        queue.pop().unwrap(); // its consumer panicked: no release
        queue.close();
        queue.reopen();
        assert_eq!((queue.usage().files, queue.usage().bytes), (0, 0));
        assert!(queue.bytes_by_source().is_empty());
        queue.push(0, 'b', 1).unwrap();
        assert_eq!(queue.pop(), Some(('b', 1)));
    }

    #[test]
    fn close_drains_then_ends_and_refuses_pushes() {
        let queue = ByteQueue::new(Bounds { files: 4, bytes: 100 });
        queue.push(0, 'a', 1).unwrap();
        queue.close();
        assert_eq!(queue.push(0, 'b', 1), Err('b'));
        assert_eq!(queue.pop(), Some(('a', 1)));
        assert_eq!(queue.pop(), None);
    }
}
