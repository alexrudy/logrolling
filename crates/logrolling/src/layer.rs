use std::error::Error;
use std::fmt::{self, Write as _};
use std::iter::successors;
use std::sync::Arc;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant, SystemTime};

use logrolling_core::buffer::RingBuffer;
use logrolling_core::server::THREAD_NAME;
use logrolling_core::{FieldValue, Fields, Level, Record, RecordKind, SpanData, SpanEvents};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record as SpanRecord};
use tracing::{Event, Metadata, Subscriber};
use tracing_log::NormalizeEvent;
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::registry::{LookupSpan, SpanRef};

const MAX_ERROR_SOURCES: usize = 64;

/// Copies events and spans into a ring buffer. Made by [`Builder::build`].
///
/// [`Builder::build`]: crate::Builder::build
#[derive(Debug)]
pub struct LogrollingLayer {
    buffer: Arc<RingBuffer>,
    span_events: SpanEvents,
}

/// Kept in each span's extensions.
struct SpanState {
    /// Replaced, never mutated, once records may share it.
    data: Arc<SpanData>,
    timing: Timing,
}

/// A span is busy while at least one entry is active, on any thread.
struct Timing {
    /// Active entries, which may overlap across threads or recurse on one.
    entries: Vec<(ThreadId, Instant)>,
    /// When the span last changed between busy and idle.
    changed: Instant,
    busy: Duration,
    idle: Duration,
}

impl Timing {
    fn new(now: Instant) -> Self {
        Self {
            entries: Vec::new(),
            changed: now,
            busy: Duration::ZERO,
            idle: Duration::ZERO,
        }
    }

    fn enter(&mut self, thread: ThreadId, now: Instant) {
        if self.entries.is_empty() {
            self.idle += now.saturating_duration_since(self.changed);
            self.changed = now;
        }
        self.entries.push((thread, now));
    }

    /// The time spent in the entry which is ending.
    fn exit(&mut self, thread: ThreadId, now: Instant) -> Option<Duration> {
        let index = self.entries.iter().rposition(|(t, _)| *t == thread)?;
        let (_, entered) = self.entries.remove(index);
        if self.entries.is_empty() {
            self.busy += now.saturating_duration_since(self.changed);
            self.changed = now;
        }
        Some(now.saturating_duration_since(entered))
    }

    /// Total busy and idle time.
    fn close(&self, now: Instant) -> (Duration, Duration) {
        let since = now.saturating_duration_since(self.changed);
        if self.entries.is_empty() {
            (self.busy, self.idle + since)
        } else {
            (self.busy + since, self.idle)
        }
    }
}

/// Don't capture anything the server itself does, which could feed back forever.
fn on_server_thread() -> bool {
    thread::current().name() == Some(THREAD_NAME)
}

impl LogrollingLayer {
    pub(crate) fn new(buffer: Arc<RingBuffer>, span_events: SpanEvents) -> Self {
        Self {
            buffer,
            span_events,
        }
    }

    fn timed(&self) -> bool {
        self.span_events.contains(SpanEvents::EXIT) || self.span_events.contains(SpanEvents::CLOSE)
    }

    fn push(
        &self,
        kind: RecordKind,
        metadata: &Metadata<'_>,
        fields: Fields,
        spans: Vec<Arc<SpanData>>,
    ) {
        self.buffer.push(Record {
            seq: 0,
            kind,
            timestamp: SystemTime::now(),
            level: level(metadata.level()),
            target: metadata.target().to_owned(),
            module_path: metadata.module_path().map(str::to_owned),
            file: metadata.file().map(str::to_owned),
            line: metadata.line(),
            thread: thread::current().name().map(str::to_owned),
            fields,
            spans,
        });
    }

    fn push_lifecycle<S>(&self, kind: RecordKind, span: &SpanRef<'_, S>)
    where
        S: for<'a> LookupSpan<'a>,
    {
        let spans = snapshot(span.scope().from_root());
        self.push(kind, span.metadata(), Fields::new(), spans);
    }
}

fn snapshot<'a, S>(spans: impl Iterator<Item = SpanRef<'a, S>>) -> Vec<Arc<SpanData>>
where
    S: LookupSpan<'a> + 'a,
{
    spans
        .filter_map(|span| {
            span.extensions()
                .get::<SpanState>()
                .map(|state| Arc::clone(&state.data))
        })
        .collect()
}

impl<S> Layer<S> for LogrollingLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        if on_server_thread() {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        // Visit before locking extensions: a `Debug` impl may itself log.
        let mut fields = Fields::new();
        attrs.record(&mut Visitor(&mut fields));
        let metadata = attrs.metadata();
        let unrecorded = metadata
            .fields()
            .iter()
            .map(|field| plain_name(field.name()))
            .filter(|name| fields.get(name).is_none())
            .map(str::to_owned)
            .collect();
        let state = SpanState {
            data: Arc::new(SpanData {
                name: metadata.name().to_owned(),
                target: metadata.target().to_owned(),
                level: level(metadata.level()),
                fields,
                unrecorded,
            }),
            timing: Timing::new(Instant::now()),
        };
        span.extensions_mut().replace(state);
        if self.span_events.contains(SpanEvents::NEW) {
            self.push_lifecycle(RecordKind::SpanNew, &span);
        }
    }

    fn on_record(&self, id: &Id, values: &SpanRecord<'_>, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let mut fields = Fields::new();
        values.record(&mut Visitor(&mut fields));
        if let Some(state) = span.extensions_mut().get_mut::<SpanState>() {
            // Copies if older records still hold the previous values.
            let data = Arc::make_mut(&mut state.data);
            for (name, value) in fields.iter() {
                data.fields.insert(name, value.clone());
                data.unrecorded.retain(|n| n != name);
            }
        }
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        if on_server_thread() {
            return;
        }
        // Events from the `log` crate carry their real metadata in fields.
        let normalized = event.normalized_metadata();
        let metadata = normalized.as_ref().unwrap_or_else(|| event.metadata());
        let mut fields = Fields::new();
        event.record(&mut Visitor(&mut fields));
        if normalized.is_some() {
            fields = fields
                .iter()
                .filter(|(name, _)| !name.starts_with("log."))
                .map(|(name, value)| (name, value.clone()))
                .collect();
        }
        let spans = ctx
            .event_scope(event)
            .map(|scope| snapshot(scope.from_root()))
            .unwrap_or_default();
        self.push(RecordKind::Event, metadata, fields, spans);
    }

    fn on_enter(&self, id: &Id, ctx: Context<'_, S>) {
        let record = self.span_events.contains(SpanEvents::ENTER);
        if on_server_thread() || !(record || self.timed()) {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        if self.timed()
            && let Some(state) = span.extensions_mut().get_mut::<SpanState>()
        {
            state.timing.enter(thread::current().id(), Instant::now());
        }
        if record {
            self.push_lifecycle(RecordKind::SpanEnter, &span);
        }
    }

    fn on_exit(&self, id: &Id, ctx: Context<'_, S>) {
        if on_server_thread() || !self.timed() {
            return;
        }
        let Some(span) = ctx.span(id) else { return };
        let busy = span
            .extensions_mut()
            .get_mut::<SpanState>()
            .and_then(|state| state.timing.exit(thread::current().id(), Instant::now()));
        if self.span_events.contains(SpanEvents::EXIT) {
            self.push_lifecycle(RecordKind::SpanExit { busy }, &span);
        }
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if on_server_thread() || !self.span_events.contains(SpanEvents::CLOSE) {
            return;
        }
        let Some(span) = ctx.span(&id) else { return };
        let times = span
            .extensions()
            .get::<SpanState>()
            .map(|state| state.timing.close(Instant::now()));
        let (busy, idle) = times.unzip();
        self.push_lifecycle(RecordKind::SpanClose { busy, idle }, &span);
    }
}

fn level(level: &tracing::Level) -> Level {
    match *level {
        tracing::Level::TRACE => Level::Trace,
        tracing::Level::DEBUG => Level::Debug,
        tracing::Level::INFO => Level::Info,
        tracing::Level::WARN => Level::Warn,
        tracing::Level::ERROR => Level::Error,
    }
}

/// `format!` would panic the service if its formatting impl returned an error.
fn render(args: fmt::Arguments<'_>) -> String {
    let mut text = String::new();
    if text.write_fmt(args).is_err() {
        text.push_str("<formatting error>");
    }
    text
}

fn plain_name(name: &str) -> &str {
    name.strip_prefix("r#").unwrap_or(name)
}

struct Visitor<'a>(&'a mut Fields);

impl Visitor<'_> {
    fn insert(&mut self, field: &Field, value: FieldValue) {
        self.0.insert(plain_name(field.name()), value);
    }
}

impl Visit for Visitor<'_> {
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.insert(field, FieldValue::Bool(value));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.insert(field, FieldValue::I64(value));
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.insert(field, FieldValue::U64(value));
    }

    fn record_i128(&mut self, field: &Field, value: i128) {
        self.insert(field, FieldValue::I128(value));
    }

    fn record_u128(&mut self, field: &Field, value: u128) {
        self.insert(field, FieldValue::U128(value));
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.insert(field, FieldValue::F64(value));
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.insert(field, FieldValue::Str(value.to_owned()));
    }

    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        let message = render(format_args!("{value}"));
        let sources = successors(value.source(), |error| (*error).source())
            // An error which is its own source must not hang the service.
            .take(MAX_ERROR_SOURCES)
            .map(|error| render(format_args!("{error}")))
            .collect();
        self.insert(field, FieldValue::Error { message, sources });
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.insert(field, FieldValue::Debug(render(format_args!("{value:?}"))));
    }
}
