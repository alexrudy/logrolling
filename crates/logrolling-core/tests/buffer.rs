mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::record;
use logrolling_core::buffer::{Batch, Clock, DEFAULT_WINDOW, RingBuffer};

#[derive(Clone)]
struct ManualClock(Arc<Mutex<Instant>>);

impl ManualClock {
    fn advance(&self, by: Duration) {
        *self.0.lock().unwrap() += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Instant {
        *self.0.lock().unwrap()
    }
}

fn buffer(max_bytes: usize) -> (RingBuffer, ManualClock) {
    let clock = ManualClock(Arc::new(Mutex::new(Instant::now())));
    let buffer = RingBuffer::with_clock(DEFAULT_WINDOW, max_bytes, clock.clone());
    (buffer, clock)
}

fn seqs(batch: &Batch) -> Vec<u64> {
    batch.records.iter().map(|r| r.seq).collect()
}

const SECOND: Duration = Duration::from_secs(1);

/// One record per second at t = 0..20, then read at t = 19.
#[test]
fn keeps_exactly_the_window() {
    let (buffer, clock) = buffer(usize::MAX);
    for i in 0..20 {
        if i > 0 {
            clock.advance(SECOND);
        }
        buffer.push(record("x"));
    }
    let mut cursor = buffer.cursor(DEFAULT_WINDOW);
    let batch = buffer.read(&mut cursor, 100);
    assert_eq!(seqs(&batch), (9..20).collect::<Vec<_>>());
    assert_eq!(batch.dropped, 0);
    assert!(!buffer.window_truncated());
}

#[test]
fn idle_records_expire_on_read() {
    let (buffer, clock) = buffer(usize::MAX);
    buffer.push(record("old"));
    clock.advance(DEFAULT_WINDOW + Duration::from_nanos(1));
    let mut cursor = buffer.cursor(DEFAULT_WINDOW);
    assert!(cursor.replay_complete());
    assert!(buffer.read(&mut cursor, 100).is_empty());
}

#[test]
fn shorter_and_longer_replay() {
    let (buffer, clock) = buffer(usize::MAX);
    for _ in 0..5 {
        buffer.push(record("x"));
        clock.advance(SECOND);
    }
    let read = |replay| seqs(&buffer.read(&mut buffer.cursor(replay), 100));
    assert_eq!(read(Duration::ZERO), Vec::<u64>::new());
    assert_eq!(read(2 * SECOND), [3, 4]);
    assert_eq!(read(Duration::MAX), [0, 1, 2, 3, 4]);
}

#[test]
fn batches_separate_replay_from_live() {
    let (buffer, _) = buffer(usize::MAX);
    for _ in 0..3 {
        buffer.push(record("replayed"));
    }
    let mut cursor = buffer.cursor(DEFAULT_WINDOW);
    buffer.push(record("live"));

    assert_eq!(seqs(&buffer.read(&mut cursor, 2)), [0, 1]);
    assert!(!cursor.replay_complete());
    assert_eq!(seqs(&buffer.read(&mut cursor, 100)), [2]);
    assert!(cursor.replay_complete());
    assert_eq!(seqs(&buffer.read(&mut cursor, 100)), [3]);
    assert!(buffer.read(&mut cursor, 100).is_empty());
}

#[test]
fn slow_reader_is_told_what_it_missed() {
    let (buffer, clock) = buffer(usize::MAX);
    buffer.push(record("x"));
    let mut cursor = buffer.cursor(DEFAULT_WINDOW);
    buffer.push(record("x"));
    clock.advance(DEFAULT_WINDOW + SECOND);
    buffer.push(record("x"));

    // The replayed record and the live one behind it have both expired.
    let batch = buffer.read(&mut cursor, 100);
    assert_eq!(batch.dropped, 2);
    assert_eq!(seqs(&batch), [2]);
}

#[test]
fn size_cap_evicts_and_is_reported_until_the_window_passes() {
    let (buffer, clock) = buffer(4096);
    let mut cursor = buffer.cursor(DEFAULT_WINDOW);
    for _ in 0..100 {
        buffer.push(record("x".repeat(100)));
    }
    assert!(buffer.window_truncated());
    let batch = buffer.read(&mut cursor, 1000);
    assert!(batch.dropped > 0 && !batch.records.is_empty());
    assert_eq!(batch.dropped + batch.records.len() as u64, 100);

    clock.advance(DEFAULT_WINDOW + SECOND);
    assert!(!buffer.window_truncated());
}

#[test]
fn oversized_record_is_dropped() {
    let (buffer, _) = buffer(1024);
    let mut cursor = buffer.cursor(DEFAULT_WINDOW);
    buffer.push(record("x".repeat(2000)));
    let batch = buffer.read(&mut cursor, 10);
    assert_eq!((batch.dropped, batch.records.len()), (1, 0));
}
