//! Parsing, and behaviour with no `EnvFilter` equivalent. Agreement with `EnvFilter`
//! is tested in the `logrolling` crate.

mod common;

use std::sync::Arc;

use common::record;
use logrolling_core::filter::Filter;
use logrolling_core::{FieldValue, Level, Record, RecordKind, SpanData};

fn filter(text: &str) -> Filter {
    text.parse().unwrap_or_else(|e| panic!("{e}"))
}

#[test]
fn rejects_malformed_directives() {
    for bad in [
        "app=loud",
        "app=info=debug",
        "=info",
        "!x",
        "[span",
        "[span]x",
        "[{}]=info",
        "[{a=1]=info",
        "[{a=1}=info",
        "[{a=(}]=info",
        "app=6",
    ] {
        assert!(bad.parse::<Filter>().is_err(), "{bad:?}");
    }
}

fn in_span(kind: RecordKind, level: Level, id: u64) -> Record {
    let mut record = record("x");
    record.kind = kind;
    record.level = level;
    record.spans = vec![Arc::new(SpanData {
        name: "request".into(),
        target: "test".into(),
        level,
        fields: [("id", FieldValue::U64(id))].into_iter().collect(),
        unrecorded: Vec::new(),
    })];
    record
}

#[test]
fn empty_filter_shows_everything() {
    let trace = in_span(RecordKind::Event, Level::Trace, 1);
    assert!(filter("").allows(&trace));
    assert!(filter(" , ").allows(&trace));
}

#[test]
fn lifecycle_records_follow_their_span() {
    let close = RecordKind::SpanClose {
        busy: None,
        idle: None,
    };
    let record = |id| in_span(close, Level::Debug, id);
    assert!(filter("[request{id=1}]=debug").allows(&record(1)));
    assert!(!filter("[request{id=1}]=debug").allows(&record(2)));
    assert!(filter("test=debug").allows(&record(2)));
    assert!(!filter("test=info").allows(&record(2)));
}

#[test]
fn several_fields_and_spaces_are_accepted() {
    let record = in_span(RecordKind::Event, Level::Info, 1);
    assert!(filter("off, [request{id=1,id}]=info").allows(&record));
    assert!(!filter(" [request{id=1,missing}]=info").allows(&record));
}

#[test]
fn asking_for_more_than_is_captured() {
    let exceeds =
        |view: &str, capture: &str| filter(view).exceeding(&filter(capture)).map(str::to_owned);
    assert_eq!(exceeds("trace", "debug"), Some("trace".into()));
    assert_eq!(exceeds("info,app=trace", "debug"), Some("app=trace".into()));
    assert_eq!(exceeds("debug", "debug"), None);
    assert_eq!(exceeds("app::db=trace", "info,app=trace"), None);
    assert_eq!(
        exceeds("other=debug", "info,app=trace"),
        Some("other=debug".into())
    );
    assert_eq!(exceeds("[request]=debug", "debug"), None);
    assert_eq!(
        exceeds("[request]=trace", "debug"),
        Some("[request]=trace".into())
    );
    // Spans may let more through than the targets suggest, so only compare maxima.
    assert_eq!(exceeds("debug", "warn,[request]=debug"), None);
    assert_eq!(exceeds("trace", ""), None);
}
