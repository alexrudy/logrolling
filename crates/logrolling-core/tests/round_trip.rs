use std::fmt::Debug;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use logrolling_core::protocol::{
    Hello, MAX_HELLO_BYTES, PROTOCOL_VERSION, ServerMessage, Welcome, decode, encode,
};
use logrolling_core::{FieldValue, Fields, Level, Record, RecordKind, SpanData, SpanEvents};
use serde::{Serialize, de::DeserializeOwned};

fn assert_round_trip<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: T) {
    let line = encode(&value).unwrap();
    assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
    assert_eq!(line.last(), Some(&b'\n'));
    assert_eq!(decode::<T>(&line).unwrap(), value);
}

fn record(kind: RecordKind, fields: Fields) -> Record {
    Record {
        seq: 7,
        kind,
        timestamp: SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789),
        level: Level::Info,
        target: "app::db".into(),
        module_path: Some("app::db".into()),
        file: Some("src/db.rs".into()),
        line: Some(42),
        thread: Some("main".into()),
        fields,
        spans: vec![Arc::new(SpanData {
            name: "request".into(),
            target: "app".into(),
            level: Level::Debug,
            fields: [("id", FieldValue::U64(3))].into_iter().collect(),
            unrecorded: vec!["status".into()],
        })],
    }
}

fn every_value() -> Fields {
    [
        ("message", FieldValue::Debug("two\nlines".into())),
        ("bool", FieldValue::Bool(true)),
        ("i64", FieldValue::I64(i64::MIN)),
        ("u64", FieldValue::U64(u64::MAX)),
        ("i128", FieldValue::I128(i128::MIN)),
        ("u128", FieldValue::U128(u128::MAX)),
        ("f64", FieldValue::F64(0.1 + 0.2)),
        ("inf", FieldValue::F64(f64::INFINITY)),
        ("neg_inf", FieldValue::F64(f64::NEG_INFINITY)),
        ("str", FieldValue::Str("inf".into())),
        (
            "error",
            FieldValue::Error {
                message: "outer".into(),
                sources: vec!["inner".into()],
            },
        ),
        (
            "plain_error",
            FieldValue::Error {
                message: "alone".into(),
                sources: Vec::new(),
            },
        ),
    ]
    .into_iter()
    .collect()
}

#[test]
fn records_of_every_kind() {
    let time = Some(Duration::from_micros(15));
    for kind in [
        RecordKind::Event,
        RecordKind::SpanNew,
        RecordKind::SpanEnter,
        RecordKind::SpanExit { busy: time },
        RecordKind::SpanExit { busy: None },
        RecordKind::SpanClose {
            busy: time,
            idle: None,
        },
    ] {
        assert_round_trip(ServerMessage::Record(Arc::new(record(kind, every_value()))));
    }
}

#[test]
fn minimal_record() {
    assert_round_trip(Record {
        module_path: None,
        file: None,
        line: None,
        thread: None,
        spans: Vec::new(),
        ..record(RecordKind::Event, Fields::new())
    });
}

#[test]
fn nan_survives() {
    let line = encode(&FieldValue::F64(f64::NAN)).unwrap();
    let FieldValue::F64(value) = decode(&line).unwrap() else {
        panic!("wrong variant");
    };
    assert!(value.is_nan());
}

#[test]
fn control_messages() {
    assert_round_trip(ServerMessage::Welcome(Welcome {
        version: PROTOCOL_VERSION,
        service: "example".into(),
        pid: 1234,
        capture_filter: Some("debug".into()),
        span_events: Some(SpanEvents::NEW | SpanEvents::CLOSE),
        window_truncated: true,
    }));
    assert_round_trip(ServerMessage::Error {
        message: "bad filter".into(),
    });
    assert_round_trip(ServerMessage::Dropped { count: 9 });
    assert_round_trip(ServerMessage::ReplayComplete);
}

#[test]
fn hello() {
    let hello = Hello {
        version: PROTOCOL_VERSION,
        filter: Some("app=trace".into()),
        span_events: Some(SpanEvents::ALL),
        replay: Duration::from_secs(10),
    };
    assert!(encode(&hello).unwrap().len() <= MAX_HELLO_BYTES);
    assert_round_trip(hello);
}

#[test]
fn field_order_and_replacement() {
    let mut fields: Fields = [("b", FieldValue::U64(1)), ("a", FieldValue::U64(2))]
        .into_iter()
        .collect();
    fields.insert("b", FieldValue::U64(3));

    let decoded: Fields = decode(&encode(&fields).unwrap()).unwrap();
    let pairs: Vec<_> = decoded.iter().collect();
    assert_eq!(
        pairs,
        [("b", &FieldValue::U64(3)), ("a", &FieldValue::U64(2))]
    );
}

#[test]
fn span_events_text_form() {
    assert_eq!(SpanEvents::default(), SpanEvents::NONE);
    for bits in ["none", "all", "new", "enter,exit", "new,close"] {
        let set: SpanEvents = bits.parse().unwrap();
        assert_eq!(set.to_string(), bits);
        assert_round_trip(set);
    }
    assert_eq!(
        " close , new ".parse::<SpanEvents>().unwrap(),
        SpanEvents::NEW | SpanEvents::CLOSE
    );
    assert!("".parse::<SpanEvents>().is_err());
    assert!("new,bogus".parse::<SpanEvents>().is_err());
}

#[test]
fn span_events_selection() {
    let close = RecordKind::SpanClose {
        busy: None,
        idle: None,
    };
    assert!(SpanEvents::NONE.allows(RecordKind::Event));
    assert!(!SpanEvents::NONE.allows(close));
    assert!(SpanEvents::CLOSE.allows(close));
    assert!(!SpanEvents::CLOSE.allows(RecordKind::SpanNew));
}

#[test]
fn level_order() {
    assert!(Level::Trace < Level::Debug);
    assert!(Level::Warn < Level::Error);
}
