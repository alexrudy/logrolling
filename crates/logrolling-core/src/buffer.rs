//! The ring buffer shared by replay and follow.
//!
//! Producers [`push`](RingBuffer::push) records. Each reader holds only a [`Cursor`],
//! so replayed and live records come from one queue, and a slow reader loses records
//! instead of slowing anyone else down.

use std::collections::VecDeque;
use std::fmt;
use std::mem::size_of;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;

use crate::record::{FieldValue, Fields, Record, SpanData};

/// How long records are kept.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(10);

/// The default cap on the estimated size of buffered records.
pub const DEFAULT_MAX_BYTES: usize = 16 * 1024 * 1024;

/// A monotonic time source, replaceable in tests.
pub trait Clock: Send + Sync + 'static {
    fn now(&self) -> Instant;
}

/// [`Instant::now`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MonotonicClock;

impl Clock for MonotonicClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A reader's position.
#[derive(Debug, Clone, Copy)]
pub struct Cursor {
    next: u64,
    /// The first sequence number which is live rather than replayed.
    live_from: u64,
}

impl Cursor {
    /// Whether everything buffered when the cursor was made has been passed.
    pub fn replay_complete(&self) -> bool {
        self.next >= self.live_from
    }
}

/// The result of a [`RingBuffer::read`].
#[derive(Debug, Default)]
pub struct Batch {
    /// Records evicted before this reader got to them. They precede `records`.
    pub dropped: u64,
    pub records: Vec<Arc<Record>>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.dropped == 0 && self.records.is_empty()
    }
}

struct Entry {
    at: Instant,
    size: usize,
    record: Arc<Record>,
}

#[derive(Default)]
struct Inner {
    /// Sequence numbers are contiguous, ending at `next_seq - 1`.
    entries: VecDeque<Entry>,
    next_seq: u64,
    bytes: usize,
    /// When the newest record evicted for size was pushed.
    capped_at: Option<Instant>,
}

impl Inner {
    fn first_seq(&self) -> u64 {
        self.next_seq - self.entries.len() as u64
    }

    fn pop(&mut self) -> Option<Entry> {
        let entry = self.entries.pop_front()?;
        self.bytes -= entry.size;
        Some(entry)
    }

    fn expire(&mut self, now: Instant, window: Duration) {
        while self
            .entries
            .front()
            .is_some_and(|e| now.saturating_duration_since(e.at) > window)
        {
            self.pop();
        }
    }
}

/// A time and size bounded queue of records.
pub struct RingBuffer {
    inner: Mutex<Inner>,
    pushed: watch::Sender<()>,
    clock: Box<dyn Clock>,
    window: Duration,
    max_bytes: usize,
}

impl Default for RingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_WINDOW, DEFAULT_MAX_BYTES)
    }
}

impl fmt::Debug for RingBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RingBuffer")
            .field("window", &self.window)
            .field("max_bytes", &self.max_bytes)
            .finish_non_exhaustive()
    }
}

impl RingBuffer {
    pub fn new(window: Duration, max_bytes: usize) -> Self {
        Self::with_clock(window, max_bytes, MonotonicClock)
    }

    pub fn with_clock(window: Duration, max_bytes: usize, clock: impl Clock) -> Self {
        Self {
            inner: Mutex::default(),
            pushed: watch::Sender::new(()),
            clock: Box::new(clock),
            window,
            max_bytes,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // Never take the host service down because of an earlier panic.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Append a record, replacing its `seq`, and return the assigned number.
    ///
    /// Never blocks on readers. A record larger than the size cap is evicted at once,
    /// and readers see it as dropped.
    pub fn push(&self, mut record: Record) -> u64 {
        let size = estimated_size(&record);
        let seq = {
            let mut inner = self.lock();
            // Read the clock under the lock so ages are ordered like sequence numbers.
            let now = self.clock.now();
            inner.expire(now, self.window);
            let seq = inner.next_seq;
            record.seq = seq;
            inner.next_seq += 1;
            inner.bytes += size;
            inner.entries.push_back(Entry {
                at: now,
                size,
                record: Arc::new(record),
            });
            while inner.bytes > self.max_bytes {
                let Some(evicted) = inner.pop() else { break };
                inner.capped_at = Some(evicted.at);
            }
            seq
        };
        self.pushed.send_replace(());
        seq
    }

    /// A cursor starting `replay` ago, limited to the buffer's window.
    pub fn cursor(&self, replay: Duration) -> Cursor {
        let mut inner = self.lock();
        let now = self.clock.now();
        inner.expire(now, self.window);
        let skip = if replay.is_zero() {
            inner.entries.len()
        } else {
            inner
                .entries
                .partition_point(|e| now.saturating_duration_since(e.at) > replay)
        };
        Cursor {
            next: inner.first_seq() + skip as u64,
            live_from: inner.next_seq,
        }
    }

    /// Take up to `max` records and advance the cursor.
    ///
    /// A batch never mixes replayed and live records.
    pub fn read(&self, cursor: &mut Cursor, max: usize) -> Batch {
        let mut inner = self.lock();
        inner.expire(self.clock.now(), self.window);
        let first = inner.first_seq();
        let dropped = first.saturating_sub(cursor.next);
        cursor.next = cursor.next.max(first);
        let end = if cursor.replay_complete() {
            inner.next_seq
        } else {
            cursor.live_from
        };
        let count = usize::try_from(end - cursor.next).map_or(max, |n| n.min(max));
        let start = (cursor.next - first) as usize;
        let records: Vec<_> = inner
            .entries
            .range(start..start + count)
            .map(|e| Arc::clone(&e.record))
            .collect();
        cursor.next += count as u64;
        Batch { dropped, records }
    }

    /// Notified after each push. Mark it seen before reading to avoid missing one.
    pub fn subscribe(&self) -> watch::Receiver<()> {
        self.pushed.subscribe()
    }

    /// Whether the size cap has evicted records still inside the time window.
    pub fn window_truncated(&self) -> bool {
        let inner = self.lock();
        let now = self.clock.now();
        inner
            .capped_at
            .is_some_and(|at| now.saturating_duration_since(at) <= self.window)
    }
}

/// Approximate memory held by a record. Shared spans are counted for every record.
pub fn estimated_size(record: &Record) -> usize {
    fn text(s: &Option<String>) -> usize {
        s.as_ref().map_or(0, String::len)
    }
    fn fields(fields: &Fields) -> usize {
        fields
            .iter()
            .map(|(name, value)| {
                let heap = match value {
                    FieldValue::Str(s) | FieldValue::Debug(s) => s.len(),
                    FieldValue::Error { message, sources } => {
                        let sources = sources.iter().map(|s| size_of::<String>() + s.len());
                        message.len() + sources.sum::<usize>()
                    }
                    _ => 0,
                };
                size_of::<(String, FieldValue)>() + name.len() + heap
            })
            .sum()
    }

    let spans: usize = record
        .spans
        .iter()
        .map(|s| {
            let unrecorded = s.unrecorded.iter().map(|n| size_of::<String>() + n.len());
            let own = size_of::<SpanData>() + s.name.len() + s.target.len();
            own + fields(&s.fields) + unrecorded.sum::<usize>()
        })
        .sum();
    size_of::<Record>()
        + record.target.len()
        + text(&record.module_path)
        + text(&record.file)
        + text(&record.thread)
        + fields(&record.fields)
        + spans
}
