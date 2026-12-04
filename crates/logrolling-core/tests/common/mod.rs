use std::time::SystemTime;

use logrolling_core::{FieldValue, Level, Record, RecordKind};

pub fn record(message: impl Into<String>) -> Record {
    Record {
        seq: 0,
        kind: RecordKind::Event,
        timestamp: SystemTime::now(),
        level: Level::Info,
        target: "test".into(),
        module_path: None,
        file: None,
        line: None,
        thread: None,
        fields: [("message", FieldValue::Debug(message.into()))]
            .into_iter()
            .collect(),
        spans: Vec::new(),
    }
}
