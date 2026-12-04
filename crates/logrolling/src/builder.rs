use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use logrolling_core::SpanEvents;
use logrolling_core::buffer::{DEFAULT_MAX_BYTES, DEFAULT_WINDOW, RingBuffer};
use logrolling_core::paths;
use logrolling_core::server::{DEFAULT_SOCKET_MODE, Server, ServerConfig};
use tracing::Subscriber;
use tracing_subscriber::layer::{Layer, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, filter::Filtered};

use crate::layer::LogrollingLayer;

const DEFAULT_CAPTURE: &str = "debug";

/// Why Logrolling could not start.
#[derive(Debug, thiserror::Error)]
pub enum InitError {
    #[error("invalid {setting} {value:?}: {reason}")]
    Invalid {
        setting: &'static str,
        value: String,
        reason: String,
    },
    #[error("cannot serve logs: {0}")]
    Io(#[from] io::Error),
    #[error("cannot install the subscriber: {0}")]
    Install(#[from] tracing_subscriber::util::TryInitError),
}

/// Keeps the server running. Dropping it stops serving and removes the socket.
#[derive(Debug)]
#[must_use = "the server stops when the guard is dropped"]
pub struct Guard {
    server: Server,
    buffer: Arc<RingBuffer>,
}

impl Guard {
    pub fn socket_path(&self) -> &Path {
        self.server.socket_path()
    }

    /// The records being served.
    pub fn buffer(&self) -> &Arc<RingBuffer> {
        &self.buffer
    }
}

/// Configure Logrolling for the service with this name.
///
/// The name may contain `A-Za-z0-9._-`.
pub fn builder(service: impl Into<String>) -> Builder {
    Builder {
        service: service.into(),
        capture: DEFAULT_CAPTURE.to_owned(),
        span_events: SpanEvents::NONE,
        socket_path: None,
        socket_mode: DEFAULT_SOCKET_MODE,
        window: DEFAULT_WINDOW,
        max_bytes: DEFAULT_MAX_BYTES,
    }
}

/// See [`builder`]. Environment variables override these settings.
#[derive(Debug, Clone)]
#[must_use]
pub struct Builder {
    service: String,
    capture: String,
    span_events: SpanEvents,
    socket_path: Option<PathBuf>,
    socket_mode: u32,
    window: Duration,
    max_bytes: usize,
}

impl Builder {
    /// `EnvFilter` directives selecting what is kept. Defaults to `debug`.
    pub fn capture(mut self, directives: impl Into<String>) -> Self {
        self.capture = directives.into();
        self
    }

    /// Which span lifecycle records are kept. Defaults to none.
    pub fn span_events(mut self, span_events: SpanEvents) -> Self {
        self.span_events = span_events;
        self
    }

    /// Serve on this socket instead of one in the runtime directory.
    pub fn socket_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.socket_path = Some(path.into());
        self
    }

    /// Permissions of the socket. Defaults to `0o666`: any local user can attach.
    pub fn socket_mode(mut self, mode: u32) -> Self {
        self.socket_mode = mode;
        self
    }

    /// How long records are kept.
    pub fn window(mut self, window: Duration) -> Self {
        self.window = window;
        self
    }

    /// Cap on the estimated size of kept records.
    pub fn max_bytes(mut self, max_bytes: usize) -> Self {
        self.max_bytes = max_bytes;
        self
    }

    /// Start the server and return a layer which feeds it.
    ///
    /// The layer carries its own capture filter.
    pub fn build<S>(self) -> Result<(Filtered<LogrollingLayer, EnvFilter, S>, Guard), InitError>
    where
        S: Subscriber + for<'a> LookupSpan<'a>,
    {
        let settings = self.apply(|name| std::env::var(name).ok())?;
        let filter = parse_filter(&settings.capture)?;

        paths::validate_service_name(&settings.service)?;
        let socket_path = match settings.socket_path {
            Some(path) => path,
            None => paths::default_socket_path(&settings.service)?,
        };
        let buffer = Arc::new(RingBuffer::new(settings.window, settings.max_bytes));
        let mut config = ServerConfig::new(settings.service, socket_path);
        config.socket_mode = settings.socket_mode;
        config.capture_filter = Some(settings.capture);
        config.span_events = Some(settings.span_events);
        let server = Server::start(config, Arc::clone(&buffer))?;

        let layer = LogrollingLayer::new(Arc::clone(&buffer), settings.span_events);
        Ok((layer.with_filter(filter), Guard { server, buffer }))
    }

    /// [`build`](Self::build), and install the layer as the whole global subscriber.
    ///
    /// Nothing is printed to the console.
    pub fn init(self) -> Result<Guard, InitError> {
        let (layer, guard) = self.build()?;
        tracing_subscriber::registry().with(layer).try_init()?;
        Ok(guard)
    }

    /// Apply overrides from the environment.
    fn apply(mut self, env: impl Fn(&str) -> Option<String>) -> Result<Self, InitError> {
        let var = |name| env(name).filter(|value| !value.is_empty());
        if let Some(capture) = var("LOGROLLING_CAPTURE") {
            self.capture = capture;
        }
        if let Some(value) = var("LOGROLLING_SPAN_EVENTS") {
            self.span_events = value
                .parse()
                .map_err(|e| invalid("LOGROLLING_SPAN_EVENTS", &value, e))?;
        }
        if let Some(value) = var("LOGROLLING_SOCKET_MODE") {
            self.socket_mode = u32::from_str_radix(&value, 8)
                .ok()
                .filter(|mode| *mode <= 0o777)
                .ok_or_else(|| {
                    invalid("LOGROLLING_SOCKET_MODE", &value, "expected octal, like 660")
                })?;
        }
        Ok(self)
    }
}

fn invalid(setting: &'static str, value: &str, reason: impl ToString) -> InitError {
    InitError::Invalid {
        setting,
        value: value.to_owned(),
        reason: reason.to_string(),
    }
}

fn parse_filter(directives: &str) -> Result<EnvFilter, InitError> {
    EnvFilter::builder()
        .parse(directives)
        .map_err(|e| invalid("capture filter", directives, e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply(vars: &[(&str, &str)]) -> Result<Builder, InitError> {
        builder("test").capture("info").apply(|name| {
            vars.iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| (*v).to_owned())
        })
    }

    #[test]
    fn environment_overrides_code() {
        let settings = apply(&[
            ("LOGROLLING_CAPTURE", "trace"),
            ("LOGROLLING_SPAN_EVENTS", "new,close"),
            ("LOGROLLING_SOCKET_MODE", "0660"),
        ])
        .unwrap();
        assert_eq!(settings.capture, "trace");
        assert_eq!(settings.span_events, SpanEvents::NEW | SpanEvents::CLOSE);
        assert_eq!(settings.socket_mode, 0o660);
    }

    #[test]
    fn empty_values_are_ignored() {
        let settings = apply(&[("LOGROLLING_CAPTURE", "")]).unwrap();
        assert_eq!(settings.capture, "info");
        assert_eq!(settings.span_events, SpanEvents::NONE);
        assert_eq!(settings.socket_mode, DEFAULT_SOCKET_MODE);
    }

    #[test]
    fn bad_values_are_errors() {
        assert!(apply(&[("LOGROLLING_SPAN_EVENTS", "bogus")]).is_err());
        assert!(apply(&[("LOGROLLING_SOCKET_MODE", "rw")]).is_err());
        assert!(apply(&[("LOGROLLING_SOCKET_MODE", "7777")]).is_err());
        assert!(parse_filter("app=loud").is_err());
    }
}
