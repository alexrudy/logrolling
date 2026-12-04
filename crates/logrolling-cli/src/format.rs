//! Rendering records like `tracing_subscriber::fmt` does.

use std::borrow::Cow;
use std::fmt::Write;
use std::time::{Duration, SystemTime};

use clap::ValueEnum;
use logrolling_core::{FieldValue, Fields, Level, Record, RecordKind};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Copy, Default, PartialEq, ValueEnum)]
pub enum Format {
    #[default]
    Full,
    Compact,
    Pretty,
    Json,
}

/// Escape control characters, so log content cannot drive the terminal.
/// Newlines and tabs are kept.
pub fn escape(text: &str) -> Cow<'_, str> {
    let unsafe_char = |c: char| c.is_control() && c != '\n' && c != '\t';
    if !text.contains(unsafe_char) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if unsafe_char(c) {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    Cow::Owned(escaped)
}

const BOLD: &str = "1";
const DIM: &str = "2";
const ITALIC: &str = "3";
const DIM_ITALIC: &str = "2;3";

#[derive(Debug, Clone, Copy)]
pub struct Formatter {
    format: Format,
    color: bool,
}

impl Formatter {
    pub fn new(format: Format, color: bool) -> Self {
        Self { format, color }
    }

    /// Append the record, ending with a newline.
    pub fn format(&self, record: &Record, out: &mut String) {
        match self.format {
            Format::Full => self.full(record, out),
            Format::Compact => self.compact(record, out),
            Format::Pretty => self.pretty(record, out),
            Format::Json => json(record, out),
        }
    }

    fn paint(&self, style: &str, text: &str) -> String {
        let text = escape(text);
        if self.color {
            format!("\x1b[{style}m{text}\x1b[0m")
        } else {
            text.into_owned()
        }
    }

    fn level(&self, level: Level) -> String {
        let name = match level {
            Level::Trace => "TRACE",
            Level::Debug => "DEBUG",
            Level::Info => " INFO",
            Level::Warn => " WARN",
            Level::Error => "ERROR",
        };
        self.paint(level_color(level), name)
    }

    fn timestamp(&self, time: SystemTime) -> String {
        // Formatting panics on times before 1970.
        let time = time.max(SystemTime::UNIX_EPOCH);
        self.paint(DIM, &humantime::format_rfc3339_micros(time).to_string())
    }

    /// `message a=1 b="two"`
    fn fields(&self, fields: &Fields) -> String {
        let field = |name: &str, value: &str| {
            format!(
                "{}{}{}",
                self.paint(ITALIC, name),
                self.paint(DIM, "="),
                escape(value)
            )
        };
        let parts: Vec<_> = fields
            .iter()
            .map(|(name, value)| {
                let mut part = if name == "message" {
                    escape(&plain(value)).into_owned()
                } else {
                    field(name, &quoted(value))
                };
                if let Some(sources) = sources(value) {
                    part.push(' ');
                    part.push_str(&field(&format!("{name}.sources"), &sources));
                }
                part
            })
            .collect();
        parts.join(" ")
    }

    /// `message, a: 1, b: "two"`
    fn pretty_fields(&self, fields: &Fields) -> String {
        let field =
            |name: &str, value: &str| format!("{}: {}", self.paint(BOLD, name), escape(value));
        let parts: Vec<_> = fields
            .iter()
            .map(|(name, value)| {
                let mut part = if name == "message" {
                    escape(&plain(value)).into_owned()
                } else {
                    field(name, &quoted(value))
                };
                if let Some(sources) = sources(value) {
                    part.push_str(", ");
                    part.push_str(&field(&format!("{name}.sources"), &sources));
                }
                part
            })
            .collect();
        parts.join(", ")
    }

    fn start(&self, record: &Record, out: &mut String) {
        let _ = write!(
            out,
            "{} {} ",
            self.timestamp(record.timestamp),
            self.level(record.level)
        );
    }

    fn full(&self, record: &Record, out: &mut String) {
        self.start(record, out);
        for span in &record.spans {
            out.push_str(&self.paint(BOLD, &span.name));
            if !span.fields.is_empty() {
                let _ = write!(
                    out,
                    "{}{}{}",
                    self.paint(BOLD, "{"),
                    self.fields(&span.fields),
                    self.paint(BOLD, "}")
                );
            }
            out.push_str(&self.paint(DIM, ":"));
        }
        if !record.spans.is_empty() {
            out.push(' ');
        }
        let _ = writeln!(
            out,
            "{}{} {}",
            self.paint(DIM, &record.target),
            self.paint(DIM, ":"),
            self.fields(&content(record))
        );
    }

    fn compact(&self, record: &Record, out: &mut String) {
        self.start(record, out);
        for span in &record.spans {
            let _ = write!(out, "{}:", self.paint(BOLD, &span.name));
        }
        if !record.spans.is_empty() {
            out.push(' ');
        }
        let _ = write!(
            out,
            "{}{} {}",
            self.paint(DIM, &record.target),
            self.paint(DIM, ":"),
            self.fields(&content(record))
        );
        for span in record.spans.iter().filter(|s| !s.fields.is_empty()) {
            let _ = write!(out, " {}", self.fields(&span.fields));
        }
        out.push('\n');
    }

    fn pretty(&self, record: &Record, out: &mut String) {
        out.push_str("  ");
        self.start(record, out);
        let color = level_color(record.level);
        let _ = writeln!(
            out,
            "{}: {}",
            self.paint(&format!("1;{color}"), &record.target),
            self.pretty_fields(&content(record))
        );
        if let Some(file) = &record.file {
            let _ = write!(out, "    {} {}", self.paint(DIM_ITALIC, "at"), escape(file));
            if let Some(line) = record.line {
                let _ = write!(out, ":{line}");
            }
            out.push('\n');
        }
        for span in record.spans.iter().rev() {
            let _ = write!(
                out,
                "    {} {}::{}",
                self.paint(DIM_ITALIC, "in"),
                escape(&span.target),
                self.paint(BOLD, &span.name)
            );
            if !span.fields.is_empty() {
                let _ = write!(
                    out,
                    " {} {}",
                    self.paint(DIM_ITALIC, "with"),
                    self.pretty_fields(&span.fields)
                );
            }
            out.push('\n');
        }
        out.push('\n');
    }
}

fn level_color(level: Level) -> &'static str {
    match level {
        Level::Trace => "35",
        Level::Debug => "34",
        Level::Info => "32",
        Level::Warn => "33",
        Level::Error => "31",
    }
}

/// The record's fields. Span lifecycle records get those `fmt` would give them.
fn content(record: &Record) -> Cow<'_, Fields> {
    let (message, busy, idle) = match record.kind {
        RecordKind::Event => return Cow::Borrowed(&record.fields),
        RecordKind::SpanNew => ("new", None, None),
        RecordKind::SpanEnter => ("enter", None, None),
        RecordKind::SpanExit { busy } => ("exit", busy, None),
        RecordKind::SpanClose { busy, idle } => ("close", busy, idle),
    };
    let mut fields = Fields::new();
    fields.insert("message", FieldValue::Debug(message.into()));
    for (name, time) in [("time.busy", busy), ("time.idle", idle)] {
        if let Some(time) = time {
            fields.insert(name, FieldValue::Debug(timing(time)));
        }
    }
    Cow::Owned(fields)
}

/// Three significant figures, as `tracing_subscriber` shows span timings.
fn timing(duration: Duration) -> String {
    let mut t = duration.as_nanos() as f64;
    for unit in ["ns", "µs", "ms", "s"] {
        if t < 10.0 {
            return format!("{t:.2}{unit}");
        } else if t < 100.0 {
            return format!("{t:.1}{unit}");
        } else if t < 1000.0 {
            return format!("{t:.0}{unit}");
        }
        t /= 1000.0;
    }
    format!("{:.0}s", t * 1000.0)
}

/// A value without quotes.
fn plain(value: &FieldValue) -> String {
    match value {
        FieldValue::Bool(v) => v.to_string(),
        FieldValue::I64(v) => v.to_string(),
        FieldValue::U64(v) => v.to_string(),
        FieldValue::I128(v) => v.to_string(),
        FieldValue::U128(v) => v.to_string(),
        FieldValue::F64(v) => format!("{v:?}"),
        FieldValue::Str(v) | FieldValue::Debug(v) => v.clone(),
        FieldValue::Error { message, .. } => message.clone(),
    }
}

/// `[cause, root cause]` for an error which has sources.
fn sources(value: &FieldValue) -> Option<String> {
    match value {
        FieldValue::Error { sources, .. } if !sources.is_empty() => {
            Some(format!("[{}]", sources.join(", ")))
        }
        _ => None,
    }
}

/// A value as `Debug` would show it.
fn quoted(value: &FieldValue) -> String {
    match value {
        FieldValue::Str(v) => format!("{v:?}"),
        other => plain(other),
    }
}

fn json_value(value: &FieldValue) -> Value {
    match value {
        FieldValue::Bool(v) => (*v).into(),
        FieldValue::I64(v) => (*v).into(),
        FieldValue::U64(v) => (*v).into(),
        // Beyond what JSON numbers can be relied on to hold.
        FieldValue::I128(v) => v.to_string().into(),
        FieldValue::U128(v) => v.to_string().into(),
        FieldValue::F64(v) if v.is_finite() => (*v).into(),
        FieldValue::F64(v) => v.to_string().into(),
        FieldValue::Str(v) | FieldValue::Debug(v) => v.clone().into(),
        FieldValue::Error { message, .. } => message.clone().into(),
    }
}

fn json_fields(fields: &Fields) -> Map<String, Value> {
    let mut object = Map::new();
    for (name, value) in fields.iter() {
        object.insert(name.to_owned(), json_value(value));
        if let FieldValue::Error { sources, .. } = value
            && !sources.is_empty()
        {
            object.insert(format!("{name}.sources"), sources.clone().into());
        }
    }
    object
}

/// One object per line, laid out like `fmt().json()`.
fn json(record: &Record, out: &mut String) {
    let time = record.timestamp.max(SystemTime::UNIX_EPOCH);
    let mut object = Map::new();
    object.insert(
        "timestamp".into(),
        humantime::format_rfc3339_micros(time).to_string().into(),
    );
    object.insert(
        "level".into(),
        format!("{:?}", record.level).to_uppercase().into(),
    );
    object.insert("fields".into(), json_fields(&content(record)).into());
    object.insert("target".into(), record.target.clone().into());
    let spans: Vec<Value> = record
        .spans
        .iter()
        .map(|span| {
            let mut object = json_fields(&span.fields);
            object.insert("name".into(), span.name.clone().into());
            object.into()
        })
        .collect();
    if let Some(span) = spans.last() {
        object.insert("span".into(), span.clone());
        object.insert("spans".into(), spans.into());
    }
    // JSON escapes only some control characters. The rest can only be inside strings,
    // where a `\u` escape means the same thing.
    for c in Value::Object(object).to_string().chars() {
        if c.is_control() {
            let _ = write!(out, "\\u{:04x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    out.push('\n');
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::{self, MakeWriter};
    use tracing_subscriber::{Layer, Registry, prelude::*};

    use super::*;

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Output {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Output {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    #[derive(Debug)]
    struct Failure(&'static str, Option<Box<Failure>>);

    impl std::fmt::Display for Failure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Failure {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|e| e as _)
        }
    }

    fn errors() {
        let root = Failure("disk full", None);
        let chain = Failure(
            "save failed",
            Some(Box::new(Failure("write failed", Some(Box::new(root))))),
        );
        let error: &(dyn std::error::Error + 'static) = &chain;
        tracing::error!(error, attempt = 2, "with sources");
        let alone: &(dyn std::error::Error + 'static) = &Failure("timeout", None);
        tracing::error!(error = alone, "no sources");
        let _span = tracing::info_span!("failing", cause = error).entered();
        tracing::info!("in a span");
    }

    fn workload() {
        errors();
        tracing::info!("no spans");
        tracing::warn!(
            count = 3,
            name = "a b",
            ratio = 0.5,
            ok = true,
            "with fields"
        );
        tracing::error!(only = ?Some(1));
        let outer = tracing::info_span!("outer", id = 7, user = "ann");
        let _outer = outer.enter();
        tracing::debug!("in one span");
        let _inner = tracing::debug_span!("inner").entered();
        tracing::trace!(delta = -4, "in two");
    }

    /// Run the workload through both `fmt` and Logrolling.
    fn capture<L>(layer: impl FnOnce(Output) -> L) -> (String, Vec<Arc<Record>>)
    where
        L: Layer<Registry> + Send + Sync,
    {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let (logrolling, guard) = logrolling::builder("test")
            .socket_path(dir.path().join("t.sock"))
            .capture("trace")
            .build()
            .unwrap();
        let output = Output::default();
        let subscriber = tracing_subscriber::registry()
            .with(layer(output.clone()))
            .with(logrolling);
        let mut cursor = guard.buffer().cursor(Duration::MAX);
        tracing::subscriber::with_default(subscriber, workload);
        let records = guard.buffer().read(&mut cursor, 100).records;
        let text = String::from_utf8(output.0.lock().unwrap().clone()).unwrap();
        (text, records)
    }

    /// Our output, with the timestamp following `indent` removed.
    fn render(format: Format, records: &[Arc<Record>], indent: &str) -> String {
        let formatter = Formatter::new(format, false);
        records
            .iter()
            .map(|record| {
                let mut line = String::new();
                formatter.format(record, &mut line);
                let timestamp = format!("{indent}{} ", formatter.timestamp(record.timestamp));
                format!("{indent}{}", line.strip_prefix(&timestamp).unwrap())
            })
            .collect()
    }

    #[test]
    fn full_matches_fmt() {
        let (expected, records) = capture(|out| {
            fmt::layer()
                .without_time()
                .with_ansi(false)
                .with_writer(out)
        });
        assert_eq!(render(Format::Full, &records, ""), expected);
    }

    #[test]
    fn compact_matches_fmt() {
        let (expected, records) = capture(|out| {
            fmt::layer()
                .compact()
                .without_time()
                .with_ansi(false)
                .with_writer(out)
        });
        assert_eq!(render(Format::Compact, &records, ""), expected);
    }

    #[test]
    fn pretty_matches_fmt() {
        let (expected, records) = capture(|out| {
            fmt::layer()
                .pretty()
                .without_time()
                .with_ansi(false)
                .with_writer(out)
        });
        assert_eq!(render(Format::Pretty, &records, "  "), expected);
    }

    #[test]
    fn json_matches_fmt() {
        let (expected, records) =
            capture(|out| fmt::layer().json().without_time().with_writer(out));
        let parse = |text: &str| -> Vec<Value> {
            text.lines()
                .map(|line| {
                    let mut value: Value = serde_json::from_str(line).unwrap();
                    value.as_object_mut().unwrap().remove("timestamp");
                    value
                })
                .collect()
        };
        let mut ours = String::new();
        for record in &records {
            json(record, &mut ours);
        }
        let mut ours = parse(&ours);
        // `fmt` leaves error sources out of its JSON. We keep them.
        let chain = Value::from(vec!["write failed", "disk full"]);
        assert_eq!(ours[0]["fields"]["error.sources"], chain);
        assert_eq!(ours[2]["span"]["cause.sources"], chain);
        for value in &mut ours {
            strip_sources(value);
        }
        assert_eq!(ours, parse(&expected));
    }

    fn strip_sources(value: &mut Value) {
        match value {
            Value::Object(object) => {
                object.retain(|name, _| !name.ends_with(".sources"));
                object.values_mut().for_each(strip_sources);
            }
            Value::Array(values) => values.iter_mut().for_each(strip_sources),
            _ => {}
        }
    }

    fn record(kind: RecordKind, message: &str) -> Record {
        Record {
            seq: 0,
            kind,
            timestamp: SystemTime::UNIX_EPOCH,
            level: Level::Info,
            target: "t\x1b[2J".into(),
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

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let hostile = record(RecordKind::Event, "a\x1b]0;x\x07\rb\u{9b}\nnext");
        for format in Format::value_variants() {
            let mut out = String::new();
            Formatter::new(*format, false).format(&hostile, &mut out);
            assert!(
                !out.chars().any(|c| c.is_control() && c != '\n'),
                "{format:?}: {out:?}"
            );
        }
    }

    #[test]
    fn span_lifecycle_records() {
        let kind = RecordKind::SpanClose {
            busy: Some(Duration::from_micros(1500)),
            idle: Some(Duration::from_nanos(12)),
        };
        let mut out = String::new();
        Formatter::new(Format::Full, false).format(&record(kind, ""), &mut out);
        assert!(
            out.ends_with("close time.busy=1.50ms time.idle=12.0ns\n"),
            "{out:?}"
        );
    }
}
