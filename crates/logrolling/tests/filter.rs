//! Differential tests: our matcher must agree with the real `EnvFilter`.

use std::fmt::Debug;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use logrolling_core::FieldValue;
use logrolling_core::filter::Filter;
use tracing::field::{Empty, Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::{EnvFilter, prelude::*};

/// Every event has a unique message.
fn workload() {
    tracing::error!("e1");
    tracing::warn!("e2");
    tracing::info!(user = "ann", "e3");
    tracing::debug!("e4");
    tracing::trace!("e5");
    tracing::info!(target: "app", "e6");
    tracing::debug!(target: "app::db", rows = 3, "e7");
    tracing::trace!(target: "app::db", "e8");
    tracing::debug!(target: "application", "e9");

    let request = tracing::info_span!(
        "request", id = 7u64, user = "ann", ok = true, delta = -2i64, ratio = 0.5,
        path = %"/a/b", tags = ?["x"], status = Empty
    );
    request.in_scope(|| {
        tracing::info!("r1");
        tracing::debug!("r2");
        tracing::trace!(target: "app::db", "r3");
        let query = tracing::debug_span!(target: "app::db", "query", id = 8u64);
        query.in_scope(|| {
            tracing::error!("q1");
            tracing::debug!("q2");
            tracing::trace!("q3");
        });
        tracing::debug!(target: "app", "r4");
    });
    tracing::trace_span!("other", user = "bob", id = 70u64).in_scope(|| {
        tracing::info!("o1");
        tracing::trace!("o2");
    });
}

#[derive(Clone, Default)]
struct Messages(Arc<Mutex<Vec<String>>>);

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: Subscriber> Layer<S> for Messages {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut message = Message(String::new());
        event.record(&mut message);
        self.0.lock().unwrap().push(message.0);
    }
}

struct Everything;

impl<S: Subscriber> Layer<S> for Everything {}

fn env_filter(directives: &str) -> Vec<String> {
    let filter = EnvFilter::builder()
        .parse(directives)
        .unwrap_or_else(|e| panic!("{directives:?}: {e}"));
    let messages = Messages::default();
    // The second layer wants everything, as Logrolling capturing `trace` does. Without
    // it, `EnvFilter`'s level hint stops verbose spans from being created at all.
    let subscriber = tracing_subscriber::registry()
        .with(messages.clone().with_filter(filter))
        .with(Everything.with_filter(LevelFilter::TRACE));
    tracing::subscriber::with_default(subscriber, workload);
    messages.0.lock().unwrap().clone()
}

const DIRECTIVES: &[&str] = &[
    "off",
    "error",
    "warn",
    "info",
    "debug",
    "trace",
    "3",
    "INFO",
    "app",
    "app=off",
    "app=info",
    "app=trace",
    "app::db=debug",
    "app::db=off",
    "application=warn",
    "filter=debug",
    "filter=",
    "nothing=trace",
    "[request]",
    "[request]=debug",
    "[request]=off",
    "[query]=trace",
    "[query]=info",
    "[other]=trace",
    "app[query]=trace",
    "app[request]=trace",
    "filter[request]=debug",
    "[{id}]=debug",
    "[{id=7}]=trace",
    "[{id=8}]=debug",
    "[{id=70}]=trace",
    "[{user}]=info",
    "[{user=ann}]=debug",
    "[{user=bob}]=trace",
    "[{user=a.*}]=trace",
    "[{user=an}]=trace",
    "[{ok=true}]=trace",
    "[{ok=false}]=trace",
    "[{delta=-2}]=trace",
    "[{ratio=0.5}]=trace",
    "[{path=/a/.*}]=trace",
    r#"[{tags=\["x"\]}]=trace"#,
    "[{status}]=trace",
    "[{status=200}]=trace",
    "[{rows}]=trace",
    "[{rows=3}]=trace",
    "[{missing}]=trace",
    "[request{id=7}]=trace",
    "[request{id=9}]=trace",
    "[request{user}]=debug",
    "app::db[{id=8}]=trace",
    "filter[{user}]=trace",
];

#[test]
fn agrees_with_env_filter() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let (layer, guard) = logrolling::builder("test")
        .socket_path(dir.path().join("t.sock"))
        .capture("trace")
        .build()
        .unwrap();
    let mut cursor = guard.buffer().cursor(Duration::MAX);
    tracing::subscriber::with_default(tracing_subscriber::registry().with(layer), workload);
    let records = guard.buffer().read(&mut cursor, 100).records;

    let ours = |directives: &str| -> Vec<String> {
        let filter: Filter = directives
            .parse()
            .unwrap_or_else(|e| panic!("{directives:?}: {e}"));
        records
            .iter()
            .filter(|record| filter.allows(record))
            .map(|record| match record.fields.get("message") {
                Some(FieldValue::Debug(message)) => message.clone(),
                other => panic!("no message: {other:?}"),
            })
            .collect()
    };

    // Every directive alone, and every ordered pair.
    let singles = DIRECTIVES.iter().map(|d| (*d).to_owned());
    let pairs = DIRECTIVES
        .iter()
        .flat_map(|a| DIRECTIVES.iter().map(move |b| format!("{a},{b}")));
    let mut differences = Vec::new();
    let mut checked = 0;
    for directives in singles.chain(pairs) {
        let (expected, actual) = (env_filter(&directives), ours(&directives));
        checked += 1;
        if expected != actual {
            differences.push(format!(
                "{directives:?}\n  EnvFilter: {expected:?}\n  ours:      {actual:?}"
            ));
        }
    }
    assert!(
        differences.is_empty(),
        "{} of {checked} differ:\n{}",
        differences.len(),
        differences[..differences.len().min(12)].join("\n")
    );
}
