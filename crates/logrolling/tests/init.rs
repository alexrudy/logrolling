//! `init` installs a global subscriber, so this needs its own process.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use logrolling::InitError;
use logrolling_core::protocol::{Hello, PROTOCOL_VERSION, ServerMessage, decode, encode};

#[test]
fn serves_tracing_and_log_records() {
    let dir = tempfile::Builder::new()
        .prefix("lr")
        .tempdir_in("/tmp")
        .unwrap();
    let builder = logrolling::builder("init-test").socket_path(dir.path().join("t.sock"));
    let guard = builder.clone().init().unwrap();
    tracing::info!("from tracing");
    log::warn!(target: "legacy", "from log");

    let mut stream = UnixStream::connect(guard.socket_path()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let hello = Hello {
        version: PROTOCOL_VERSION,
        filter: None,
        span_events: None,
        replay: Duration::from_secs(10),
    };
    stream.write_all(&encode(&hello).unwrap()).unwrap();
    let mut lines = BufReader::new(stream).split(b'\n');
    let mut next = || decode::<ServerMessage>(&lines.next().unwrap().unwrap()).unwrap();

    let ServerMessage::Welcome(welcome) = next() else {
        panic!("expected welcome");
    };
    assert_eq!(welcome.service, "init-test");
    assert_eq!(welcome.capture_filter.as_deref(), Some("debug"));

    let ServerMessage::Record(first) = next() else {
        panic!("expected a record");
    };
    assert_eq!(first.target, "init");
    let ServerMessage::Record(second) = next() else {
        panic!("expected a record");
    };
    assert_eq!(second.target, "legacy");
    assert_eq!(second.fields.len(), 1, "{:?}", second.fields);
    assert_eq!(next(), ServerMessage::ReplayComplete);

    let again = builder.socket_path(dir.path().join("u.sock")).init();
    assert!(matches!(again, Err(InitError::Install(_))));
}
