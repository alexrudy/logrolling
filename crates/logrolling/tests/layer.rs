use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use logrolling::{Builder, Guard, SpanEvents};
use logrolling_core::{FieldValue, Level, Record, RecordKind};
use tracing::{Dispatch, dispatcher};
use tracing_subscriber::prelude::*;

struct Capture {
    dispatch: Dispatch,
    guard: Guard,
    _dir: tempfile::TempDir,
}

impl Capture {
    fn new(configure: impl FnOnce(Builder) -> Builder) -> Self {
        let dir = tempfile::Builder::new()
            .prefix("lr")
            .tempdir_in("/tmp")
            .unwrap();
        let builder = logrolling::builder("test").socket_path(dir.path().join("t.sock"));
        let (layer, guard) = configure(builder).build().unwrap();
        Self {
            dispatch: Dispatch::new(tracing_subscriber::registry().with(layer)),
            guard,
            _dir: dir,
        }
    }

    fn run(&self, f: impl FnOnce()) -> Vec<Arc<Record>> {
        let buffer = self.guard.buffer();
        let mut cursor = buffer.cursor(Duration::MAX);
        dispatcher::with_default(&self.dispatch, f);
        let mut records = Vec::new();
        loop {
            let batch = buffer.read(&mut cursor, 1000);
            if batch.is_empty() {
                return records;
            }
            records.extend(batch.records);
        }
    }
}

fn with_span_events(events: SpanEvents) -> Capture {
    Capture::new(|b| b.span_events(events))
}

fn message(record: &Record) -> String {
    match record.fields.get("message") {
        Some(FieldValue::Debug(text) | FieldValue::Str(text)) => text.clone(),
        other => panic!("no message: {other:?}"),
    }
}

fn span_names(record: &Record) -> Vec<&str> {
    record.spans.iter().map(|s| s.name.as_str()).collect()
}

fn exits(records: &[Arc<Record>], name: &str) -> Vec<Duration> {
    records
        .iter()
        .filter(|r| r.spans.last().is_some_and(|s| s.name == name))
        .filter_map(|r| match r.kind {
            RecordKind::SpanExit { busy } => Some(busy.unwrap()),
            _ => None,
        })
        .collect()
}

fn close(records: &[Arc<Record>], name: &str) -> (Duration, Duration) {
    records
        .iter()
        .filter(|r| r.spans.last().is_some_and(|s| s.name == name))
        .find_map(|r| match r.kind {
            RecordKind::SpanClose { busy, idle } => Some((busy.unwrap(), idle.unwrap())),
            _ => None,
        })
        .expect("no close record")
}

const TICK: Duration = Duration::from_millis(20);

#[test]
fn events_keep_types_metadata_and_span_context() {
    let capture = Capture::new(|b| b);
    let records = capture.run(|| {
        let outer = tracing::info_span!("outer", user = "ann", r#type = 3u64);
        let _outer = outer.enter();
        let _inner = tracing::debug_span!("inner").entered();
        tracing::warn!(ok = true, delta = -1i64, ratio = 0.5, name = "x", dbg = ?Some(1), "hi {}", 5);
    });

    // Span events are off by default.
    let [record] = records.as_slice() else {
        panic!("expected one record: {records:?}");
    };
    assert_eq!(record.kind, RecordKind::Event);
    assert_eq!(record.level, Level::Warn);
    assert_eq!(record.target, "layer");
    assert!(record.line.is_some() && record.file.is_some() && record.thread.is_some());
    assert_eq!(message(record), "hi 5");
    let field = |name| record.fields.get(name).cloned().unwrap();
    assert_eq!(field("ok"), FieldValue::Bool(true));
    assert_eq!(field("delta"), FieldValue::I64(-1));
    assert_eq!(field("ratio"), FieldValue::F64(0.5));
    assert_eq!(field("name"), FieldValue::Str("x".into()));
    assert_eq!(field("dbg"), FieldValue::Debug("Some(1)".into()));

    assert_eq!(span_names(record), ["outer", "inner"]);
    let outer = &record.spans[0];
    assert_eq!(
        outer.fields.get("user"),
        Some(&FieldValue::Str("ann".into()))
    );
    assert_eq!(outer.fields.get("type"), Some(&FieldValue::U64(3)));
}

#[test]
fn later_span_values_do_not_change_older_records() {
    let capture = Capture::new(|b| b);
    let records = capture.run(|| {
        let span = tracing::info_span!("s", status = tracing::field::Empty);
        let _entered = span.enter();
        tracing::info!("before");
        span.record("status", 200u64);
        tracing::info!("after");
        tracing::info!("again");
    });
    assert_eq!(records[0].spans[0].fields.get("status"), None);
    assert_eq!(
        records[1].spans[0].fields.get("status"),
        Some(&FieldValue::U64(200))
    );
    assert!(Arc::ptr_eq(&records[1].spans[0], &records[2].spans[0]));
}

#[test]
fn explicit_parent_is_used() {
    let capture = Capture::new(|b| b);
    let records = capture.run(|| {
        let parent = tracing::info_span!("parent");
        let _other = tracing::info_span!("other").entered();
        tracing::info!(parent: &parent, "child");
    });
    assert_eq!(span_names(&records[0]), ["parent"]);
}

#[test]
fn capture_defaults_to_debug_and_can_be_changed() {
    let log = || {
        tracing::trace!("trace");
        tracing::debug!("debug");
        tracing::info!("info");
    };
    let messages =
        |capture: Capture| -> Vec<String> { capture.run(log).iter().map(|r| message(r)).collect() };
    assert_eq!(messages(Capture::new(|b| b)), ["debug", "info"]);
    assert_eq!(
        messages(Capture::new(|b| b.capture("trace"))),
        ["trace", "debug", "info"]
    );
    assert_eq!(messages(Capture::new(|b| b.capture("info"))), ["info"]);
}

#[test]
fn only_selected_span_events_are_recorded() {
    let capture = with_span_events(SpanEvents::NEW | SpanEvents::CLOSE);
    let records = capture.run(|| tracing::info_span!("s").in_scope(|| ()));
    let kinds: Vec<_> = records.iter().map(|r| r.kind).collect();
    assert!(matches!(
        kinds.as_slice(),
        [RecordKind::SpanNew, RecordKind::SpanClose { .. }]
    ));
}

#[test]
fn nested_span_timings() {
    let capture = with_span_events(SpanEvents::ALL);
    let records = capture.run(|| {
        let outer = tracing::info_span!("outer");
        outer.in_scope(|| {
            thread::sleep(TICK);
            tracing::info_span!("inner").in_scope(|| thread::sleep(TICK));
        });
    });

    let names: Vec<_> = records.iter().map(|r| span_names(r).join("/")).collect();
    // new, enter for each; then exit, close innermost first.
    assert_eq!(names[..4], ["outer", "outer", "outer/inner", "outer/inner"]);
    assert_eq!(names[4..], ["outer/inner", "outer/inner", "outer", "outer"]);

    let (inner, _) = close(&records, "inner");
    let (outer, _) = close(&records, "outer");
    assert!(inner >= TICK);
    assert!(outer >= inner + TICK);
}

#[test]
fn re_entered_span_timings() {
    let capture = with_span_events(SpanEvents::EXIT | SpanEvents::CLOSE);
    let records = capture.run(|| {
        let span = tracing::info_span!("s");
        span.in_scope(|| thread::sleep(2 * TICK));
        thread::sleep(3 * TICK);
        span.in_scope(|| thread::sleep(TICK));
    });
    let entries = exits(&records, "s");
    assert_eq!(entries.len(), 2);
    assert!(entries[0] >= 2 * TICK && entries[1] >= TICK);
    let (busy, idle) = close(&records, "s");
    assert!(busy >= entries[0].max(entries[1]) + TICK);
    assert!(idle >= 3 * TICK);
}

#[test]
fn recursively_entered_span_counts_time_once() {
    let capture = with_span_events(SpanEvents::EXIT | SpanEvents::CLOSE);
    let records = capture.run(|| {
        let span = tracing::info_span!("s");
        span.in_scope(|| span.in_scope(|| thread::sleep(2 * TICK)));
    });
    let entries = exits(&records, "s");
    let (busy, _) = close(&records, "s");
    assert!(entries.iter().all(|e| *e >= 2 * TICK));
    assert!(busy >= 2 * TICK && busy < entries[0] + entries[1]);
}

#[test]
fn concurrently_entered_span_timings() {
    let capture = with_span_events(SpanEvents::EXIT | SpanEvents::CLOSE);
    let records = capture.run(|| {
        let span = tracing::info_span!("s");
        let both_entered = Barrier::new(2);
        let dispatch = &capture.dispatch;
        thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    dispatcher::with_default(dispatch, || {
                        span.in_scope(|| {
                            both_entered.wait();
                            thread::sleep(5 * TICK);
                        });
                    });
                });
            }
        });
    });
    let entries = exits(&records, "s");
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| *e >= 5 * TICK));
    // Busy is wall time with any entry active, not the sum of the entries.
    let (busy, _) = close(&records, "s");
    assert!(busy >= 5 * TICK && busy < entries[0] + entries[1]);
}

#[test]
fn debug_impls_may_log_or_fail() {
    struct Logs;
    impl std::fmt::Debug for Logs {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            tracing::info!("from debug");
            f.write_str("logs")
        }
    }
    struct Fails;
    impl std::fmt::Debug for Fails {
        fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            Err(std::fmt::Error)
        }
    }

    let capture = Capture::new(|b| b);
    let records = capture.run(|| {
        let span = tracing::info_span!("s", later = tracing::field::Empty);
        let _entered = span.enter();
        // Would deadlock if the span's extensions were locked while formatting.
        span.record("later", tracing::field::debug(Logs));
        tracing::info!(value = ?Fails, "survived");
    });
    assert_eq!(
        records.last().unwrap().fields.get("value"),
        Some(&FieldValue::Debug("<formatting error>".into()))
    );
}

#[test]
fn self_referencing_error_sources_are_bounded() {
    #[derive(Debug)]
    struct Cycle;
    impl std::fmt::Display for Cycle {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("again")
        }
    }
    impl std::error::Error for Cycle {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&Cycle)
        }
    }

    let capture = Capture::new(|b| b);
    let records = capture.run(|| {
        let error: &(dyn std::error::Error + 'static) = &Cycle;
        tracing::error!(error, "loop");
    });
    let Some(FieldValue::Error { sources, .. }) = records[0].fields.get("error") else {
        panic!("not an error: {records:?}");
    };
    assert_eq!(sources.len(), 64);
}
