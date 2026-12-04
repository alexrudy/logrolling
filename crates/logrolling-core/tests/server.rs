mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use common::record;
use logrolling_core::buffer::{DEFAULT_WINDOW, RingBuffer};
use logrolling_core::protocol::{Hello, PROTOCOL_VERSION, ServerMessage, decode, encode};
use logrolling_core::server::{Server, ServerConfig};
use logrolling_core::{RecordKind, SpanEvents};
use tempfile::TempDir;

/// Short, because socket paths have a tight length limit.
fn temp_dir() -> TempDir {
    tempfile::Builder::new()
        .prefix("lr")
        .tempdir_in("/tmp")
        .unwrap()
}

fn config(dir: &TempDir) -> ServerConfig {
    ServerConfig::new("test", dir.path().join("run/test.sock"))
}

fn start(max_bytes: usize) -> (Server, Arc<RingBuffer>, TempDir) {
    let dir = temp_dir();
    let buffer = Arc::new(RingBuffer::new(DEFAULT_WINDOW, max_bytes));
    let server = Server::start(config(&dir), Arc::clone(&buffer)).unwrap();
    (server, buffer, dir)
}

fn hello() -> Hello {
    Hello {
        version: PROTOCOL_VERSION,
        filter: None,
        span_events: None,
        replay: DEFAULT_WINDOW,
    }
}

struct Client(BufReader<UnixStream>);

impl Client {
    fn connect(server: &Server) -> Self {
        let stream = UnixStream::connect(server.socket_path()).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        Self(BufReader::new(stream))
    }

    fn attach(server: &Server, hello: &Hello) -> Self {
        let mut client = Self::connect(server);
        client.send(&encode(hello).unwrap());
        client
    }

    fn send(&mut self, bytes: &[u8]) {
        self.0.get_mut().write_all(bytes).unwrap();
    }

    /// `None` at end of stream.
    fn next(&mut self) -> Option<ServerMessage> {
        let mut line = Vec::new();
        let n = self.0.read_until(b'\n', &mut line).unwrap();
        (n > 0).then(|| decode(&line).unwrap())
    }

    fn welcome(&mut self) {
        assert!(matches!(self.next(), Some(ServerMessage::Welcome(_))));
    }

    fn error(&mut self) -> String {
        match self.next() {
            Some(ServerMessage::Error { message }) => message,
            other => panic!("expected an error, got {other:?}"),
        }
    }
}

#[test]
fn replay_then_follow() {
    let (server, buffer, _dir) = start(usize::MAX);
    buffer.push(record("before"));
    let mut client = Client::attach(&server, &hello());
    client.welcome();
    assert!(matches!(client.next(), Some(ServerMessage::Record(r)) if r.seq == 0));
    assert_eq!(client.next(), Some(ServerMessage::ReplayComplete));
    buffer.push(record("after"));
    assert!(matches!(client.next(), Some(ServerMessage::Record(r)) if r.seq == 1));
}

#[test]
fn attaching_during_heavy_writing_has_no_gaps_or_duplicates() {
    const WRITERS: u64 = 4;
    const EACH: u64 = 5_000;
    let (server, buffer, _dir) = start(usize::MAX);

    thread::scope(|scope| {
        for _ in 0..WRITERS {
            scope.spawn(|| {
                for i in 0..EACH {
                    buffer.push(record("x"));
                    if i % 500 == 0 {
                        thread::sleep(Duration::from_millis(2));
                    }
                }
            });
        }
        for _ in 0..4 {
            thread::sleep(Duration::from_millis(3));
            scope.spawn(|| {
                let mut client = Client::attach(&server, &hello());
                client.welcome();
                let (mut expected, mut completions) = (0, 0);
                while expected < WRITERS * EACH || completions == 0 {
                    match client.next().expect("stream ended early") {
                        ServerMessage::Record(r) => {
                            assert_eq!(r.seq, expected);
                            expected += 1;
                        }
                        ServerMessage::ReplayComplete => completions += 1,
                        other => panic!("unexpected {other:?}"),
                    }
                }
                assert_eq!(completions, 1);
            });
        }
    });
}

#[test]
fn stalled_client_does_not_block_writers_and_learns_of_drops() {
    const TOTAL: u64 = 20_000;
    let (server, buffer, _dir) = start(64 * 1024);
    let mut client = Client::attach(&server, &hello());
    client.welcome();
    assert_eq!(client.next(), Some(ServerMessage::ReplayComplete));

    // Nothing is read while writing, so the socket fills up.
    for _ in 0..TOTAL {
        buffer.push(record("x".repeat(100)));
    }

    let (mut next, mut dropped) = (0, 0);
    while next < TOTAL {
        match client.next().expect("stream ended early") {
            ServerMessage::Record(r) => {
                assert_eq!(r.seq, next);
                next += 1;
            }
            ServerMessage::Dropped { count } => {
                next += count;
                dropped += count;
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert!(dropped > 0);
}

#[test]
fn span_events_are_narrowed_per_client() {
    let (server, buffer, _dir) = start(usize::MAX);
    let mut new = record("new");
    new.kind = RecordKind::SpanNew;
    buffer.push(new);
    buffer.push(record("event"));

    let mut client = Client::attach(
        &server,
        &Hello {
            span_events: Some(SpanEvents::NONE),
            ..hello()
        },
    );
    client.welcome();
    assert!(matches!(client.next(), Some(ServerMessage::Record(r)) if r.seq == 1));
}

#[test]
fn filters_replayed_and_live_records_per_client() {
    let (server, buffer, _dir) = start(usize::MAX);
    let push = |target: &str| {
        let mut record = record(target);
        record.target = target.into();
        buffer.push(record);
    };
    push("noisy");
    push("app");
    let mut client = Client::attach(
        &server,
        &Hello {
            filter: Some("app=info".into()),
            ..hello()
        },
    );
    client.welcome();
    assert!(matches!(client.next(), Some(ServerMessage::Record(r)) if r.seq == 1));
    assert_eq!(client.next(), Some(ServerMessage::ReplayComplete));
    push("noisy");
    push("app");
    assert!(matches!(client.next(), Some(ServerMessage::Record(r)) if r.seq == 3));
}

#[test]
fn rejects_bad_requests() {
    let (server, _buffer, _dir) = start(usize::MAX);

    let version = Hello {
        version: 999,
        ..hello()
    };
    assert!(
        Client::attach(&server, &version)
            .error()
            .contains("version")
    );

    let filter = Hello {
        filter: Some("app=loud".into()),
        ..hello()
    };
    assert!(Client::attach(&server, &filter).error().contains("filter"));

    let mut garbage = Client::connect(&server);
    garbage.send(b"hello?\n");
    assert!(garbage.error().contains("invalid"));

    let mut long = Client::connect(&server);
    long.send(&vec![b'x'; 16 * 1024]);
    assert!(long.error().contains("too long"));
}

#[test]
fn limits_clients_and_frees_slots_on_disconnect() {
    let dir = temp_dir();
    let mut config = config(&dir);
    config.max_clients = 1;
    let server = Server::start(config, Arc::default()).unwrap();

    let mut first = Client::attach(&server, &hello());
    first.welcome();
    assert!(Client::connect(&server).error().contains("too many"));

    // The server is idle, so it must notice the disconnect without writing.
    drop(first);
    thread::sleep(Duration::from_millis(100));
    Client::attach(&server, &hello()).welcome();
}

#[test]
fn shutdown_drains_then_closes_and_removes_the_socket() {
    let (server, buffer, _dir) = start(usize::MAX);
    let path = server.socket_path().to_owned();
    let mut client = Client::attach(&server, &hello());
    client.welcome();
    assert_eq!(client.next(), Some(ServerMessage::ReplayComplete));

    buffer.push(record("last words"));
    drop(server);

    assert!(matches!(client.next(), Some(ServerMessage::Record(_))));
    let mut rest = Vec::new();
    client.0.read_to_end(&mut rest).unwrap();
    assert!(rest.is_empty());
    assert!(!path.exists());
}

#[test]
fn socket_mode_controls_new_socket_and_directory() {
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    for (socket_mode, dir_mode) in [(None, 0o755), (Some(0o660), 0o750), (Some(0o600), 0o700)] {
        let dir = temp_dir();
        let mut config = config(&dir);
        if let Some(socket_mode) = socket_mode {
            config.socket_mode = socket_mode;
        }
        let server = Server::start(config, Arc::default()).unwrap();
        assert_eq!(mode(server.socket_path()), socket_mode.unwrap_or(0o666));
        assert_eq!(mode(server.socket_path().parent().unwrap()), dir_mode);
    }
}

#[test]
fn uses_an_existing_shared_directory_without_changing_it() {
    let dir = temp_dir();
    let run = dir.path().join("run");
    fs::create_dir(&run).unwrap();
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    let server = Server::start(config(&dir), Arc::default()).unwrap();
    Client::attach(&server, &hello()).welcome();
    assert_eq!(
        fs::metadata(&run).unwrap().permissions().mode() & 0o777,
        0o755
    );
}

#[test]
fn replaces_stale_sockets_but_not_live_ones() {
    let dir = temp_dir();
    let config = config(&dir);
    logrolling_core::paths::create_dir(config.socket_path.parent().unwrap(), 0o600).unwrap();
    drop(UnixListener::bind(&config.socket_path).unwrap());

    let server = Server::start(config.clone(), Arc::default()).unwrap();
    let error = Server::start(config, Arc::default()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
    Client::attach(&server, &hello()).welcome();
}
