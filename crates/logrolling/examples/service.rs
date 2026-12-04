//! A service which logs forever, to attach to.
//!
//! ```sh
//! LOGROLLING_DIR=/tmp/lr LOGROLLING_SPAN_EVENTS=close cargo run --example service
//! # In another terminal, then type the request followed by enter.
//! # This needs a netcat with `-U`, such as /usr/bin/nc on macOS.
//! nc -U /tmp/lr/example-<pid>.sock
//! {"version":1,"replay":{"secs":10,"nanos":0}}
//! ```

use std::thread;
use std::time::Duration;

use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};

fn main() -> Result<(), logrolling::InitError> {
    let (layer, guard) = logrolling::builder("example").build()?;
    tracing_subscriber::registry()
        .with(fmt::layer().with_filter(EnvFilter::new("info")))
        .with(layer)
        .init();
    tracing::info!(socket = %guard.socket_path().display(), "serving logs");

    for id in 0u64..=u64::MAX {
        let request = tracing::info_span!("request", id, status = tracing::field::Empty);
        request.in_scope(|| {
            tracing::debug!("started");
            tracing::debug_span!("query").in_scope(|| thread::sleep(Duration::from_millis(100)));
            request.record("status", 200);
            tracing::info!(items = id % 7, "finished");
        });
        thread::sleep(Duration::from_millis(400));
    }
    Ok(())
}
