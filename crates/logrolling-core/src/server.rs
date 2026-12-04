//! Serves a [`RingBuffer`] over a Unix socket, on a dedicated thread.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::buffer::RingBuffer;
use crate::filter::{Filter, ParseFilterError};
use crate::paths::{self, MAX_SOCKET_PATH_BYTES};
use crate::protocol::{
    Hello, MAX_HELLO_BYTES, PROTOCOL_VERSION, ServerMessage, Welcome, decode, encode,
};
use crate::span_events::SpanEvents;

/// The name of the server thread.
pub const THREAD_NAME: &str = "logrolling";

const BATCH_RECORDS: usize = 256;
const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// By default any local user can attach, so services under other accounts can be
/// debugged.
pub const DEFAULT_SOCKET_MODE: u32 = 0o666;

/// What to serve, and where.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Its directory is created if needed; see [`paths::create_dir`].
    pub socket_path: PathBuf,
    /// Permissions of the socket, controlling who can attach. See
    /// [`DEFAULT_SOCKET_MODE`].
    pub socket_mode: u32,
    pub service: String,
    /// Reported to clients.
    pub capture_filter: Option<String>,
    /// Reported to clients.
    pub span_events: Option<SpanEvents>,
    pub max_clients: usize,
}

impl ServerConfig {
    pub fn new(service: impl Into<String>, socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            socket_mode: DEFAULT_SOCKET_MODE,
            service: service.into(),
            capture_filter: None,
            span_events: None,
            max_clients: 16,
        }
    }
}

/// A running server. Dropping it gives clients a moment to drain, then stops.
#[derive(Debug)]
pub struct Server {
    shutdown: watch::Sender<bool>,
    thread: Option<JoinHandle<()>>,
    socket: SocketFile,
}

impl Server {
    /// Bind the socket and start serving. All setup errors are returned here.
    pub fn start(config: ServerConfig, buffer: Arc<RingBuffer>) -> io::Result<Self> {
        let (listener, socket) = bind(&config.socket_path, config.socket_mode)?;
        listener.set_nonblocking(true)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .enable_time()
            .build()?;
        let listener = {
            let _guard = runtime.enter();
            UnixListener::from_std(listener)?
        };
        let (shutdown, signal) = watch::channel(false);
        let shared = Arc::new(Shared { config, buffer });
        let thread = thread::Builder::new()
            .name(THREAD_NAME.into())
            .spawn(move || runtime.block_on(accept(listener, shared, signal)))?;
        Ok(Self {
            shutdown,
            thread: Some(thread),
            socket,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket.path
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shutdown.send_replace(true);
        if let Some(thread) = self.thread.take() {
            // A panic on the server thread must not spread to the host.
            let _ = thread.join();
        }
    }
}

/// Removes the socket on drop, unless something else has since taken the path.
#[derive(Debug)]
struct SocketFile {
    path: PathBuf,
    identity: (u64, u64),
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.identity) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn bind(path: &Path, mode: u32) -> io::Result<(StdUnixListener, SocketFile)> {
    if path.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "socket path {} is longer than {MAX_SOCKET_PATH_BYTES} bytes",
                path.display()
            ),
        ));
    }
    if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        paths::create_dir(dir, mode).map_err(|e| {
            let message = format!("cannot create socket directory {}: {e}", dir.display());
            io::Error::new(e.kind(), message)
        })?;
    }
    remove_stale(path)?;

    let listener = StdUnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    let metadata = fs::symlink_metadata(path)?;
    let socket = SocketFile {
        path: path.to_owned(),
        identity: (metadata.dev(), metadata.ino()),
    };
    Ok((listener, socket))
}

/// Remove a socket nothing is listening on. Anything else is left for `bind` to reject.
fn remove_stale(path: &Path) -> io::Result<()> {
    let is_socket = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket());
    if is_socket
        && StdUnixStream::connect(path).is_err_and(|e| e.kind() == io::ErrorKind::ConnectionRefused)
    {
        fs::remove_file(path)?;
    }
    Ok(())
}

struct Shared {
    config: ServerConfig,
    buffer: Arc<RingBuffer>,
}

async fn accept(listener: UnixListener, shared: Arc<Shared>, signal: watch::Receiver<bool>) {
    let mut stop = signal.clone();
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = stop.wait_for(|stop| *stop) => break,
            Some(_) = clients.join_next() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) if clients.len() < shared.config.max_clients => {
                    clients.spawn(serve(stream, Arc::clone(&shared), signal.clone()));
                }
                Ok((mut stream, _)) => {
                    // Best effort, without waiting on a client we are turning away.
                    if let Ok(line) = encode(&error("too many clients")) {
                        let _ = timeout(Duration::from_millis(100), stream.write_all(&line)).await;
                    }
                }
                // Typically out of file descriptors; wait rather than spin.
                Err(_) => sleep(Duration::from_millis(100)).await,
            },
        }
    }
    drop(listener);
    let _ = timeout(DRAIN_TIMEOUT, async {
        while clients.join_next().await.is_some() {}
    })
    .await;
}

fn error(message: impl Into<String>) -> ServerMessage {
    ServerMessage::Error {
        message: message.into(),
    }
}

async fn send(writer: &mut OwnedWriteHalf, message: &ServerMessage) -> io::Result<()> {
    writer.write_all(&encode(message)?).await
}

async fn serve(stream: UnixStream, shared: Arc<Shared>, signal: watch::Receiver<bool>) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);

    let mut line = Vec::new();
    let mut limited = (&mut reader).take(MAX_HELLO_BYTES as u64);
    let read = timeout(HELLO_TIMEOUT, limited.read_until(b'\n', &mut line)).await;
    if !matches!(read, Ok(Ok(n)) if n > 0) {
        return;
    }
    let (hello, filter) = match check_hello(&line) {
        Ok(checked) => checked,
        Err(message) => {
            let _ = send(&mut writer, &error(message)).await;
            return;
        }
    };

    // Clients send nothing more, so any result here means they are gone.
    let mut byte = [0];
    tokio::select! {
        _ = reader.read(&mut byte) => {}
        // An error means the client stopped reading, which needs no handling.
        _ = stream_records(&mut writer, &shared, hello, filter, signal) => {}
    }
}

fn check_hello(line: &[u8]) -> Result<(Hello, Filter), String> {
    if line.last() != Some(&b'\n') {
        return Err("request is too long or incomplete".into());
    }
    let hello: Hello = decode(line).map_err(|e| format!("invalid request: {e}"))?;
    if hello.version != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported protocol version {}; server speaks {PROTOCOL_VERSION}",
            hello.version
        ));
    }
    let filter = hello
        .filter
        .as_deref()
        .unwrap_or_default()
        .parse()
        .map_err(|e: ParseFilterError| e.to_string())?;
    Ok((hello, filter))
}

async fn stream_records(
    writer: &mut OwnedWriteHalf,
    shared: &Shared,
    hello: Hello,
    filter: Filter,
    signal: watch::Receiver<bool>,
) -> io::Result<()> {
    let Shared { config, buffer } = shared;
    let mut pushed = buffer.subscribe();
    let mut cursor = buffer.cursor(hello.replay);
    let welcome = ServerMessage::Welcome(Welcome {
        version: PROTOCOL_VERSION,
        service: config.service.clone(),
        pid: std::process::id(),
        capture_filter: config.capture_filter.clone(),
        span_events: config.span_events,
        window_truncated: buffer.window_truncated(),
    });
    send(writer, &welcome).await?;

    let span_events = hello.span_events.unwrap_or(SpanEvents::ALL);
    let mut stop = signal.clone();
    let mut replaying = true;
    let mut output = Vec::new();
    loop {
        if replaying && cursor.replay_complete() {
            replaying = false;
            send(writer, &ServerMessage::ReplayComplete).await?;
        }
        pushed.mark_unchanged();
        // Checked before reading, so nothing pushed ahead of a shutdown is missed.
        let stopping = *signal.borrow();
        let batch = buffer.read(&mut cursor, BATCH_RECORDS);
        if batch.is_empty() {
            if replaying {
                continue;
            }
            if stopping {
                return Ok(());
            }
            tokio::select! {
                changed = pushed.changed() => if changed.is_err() { return Ok(()) },
                _ = stop.wait_for(|stop| *stop) => {}
            }
            continue;
        }

        output.clear();
        if batch.dropped > 0 {
            output.extend(encode(&ServerMessage::Dropped {
                count: batch.dropped,
            })?);
        }
        for record in batch.records {
            if span_events.allows(record.kind) && filter.allows(&record) {
                output.extend(encode(&ServerMessage::Record(record))?);
            }
        }
        writer.write_all(&output).await?;
        // Batches which are entirely filtered out must not starve other tasks.
        tokio::task::yield_now().await;
    }
}
