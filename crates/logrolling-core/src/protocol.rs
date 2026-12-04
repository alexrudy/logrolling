//! The wire protocol: one JSON message per line.
//!
//! A client sends [`Hello`]. The server answers with [`ServerMessage::Welcome`] or
//! [`ServerMessage::Error`], then streams records. The client must keep its side of
//! the connection open: the server treats end of input as a disconnect.
//!
//! The enums here are externally tagged on purpose: serde's other representations
//! buffer their content, which does not support 128-bit field values.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::record::Record;
use crate::span_events::SpanEvents;

/// Incremented on incompatible changes.
pub const PROTOCOL_VERSION: u32 = 1;

/// The longest [`Hello`] line a server accepts, including the newline.
pub const MAX_HELLO_BYTES: usize = 16 * 1024;

/// The client's request to attach.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u32,
    /// View filter directives. `None` shows everything captured.
    #[serde(default)]
    pub filter: Option<String>,
    /// Span lifecycle records to show. `None` shows everything captured.
    #[serde(default)]
    pub span_events: Option<SpanEvents>,
    /// How far back to replay.
    pub replay: Duration,
}

/// The server's description of itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u32,
    pub service: String,
    pub pid: u32,
    /// `None` when unknown, as for a sidecar.
    #[serde(default)]
    pub capture_filter: Option<String>,
    /// `None` when unknown, as for a sidecar.
    #[serde(default)]
    pub span_events: Option<SpanEvents>,
    /// The buffer's size limit has made it hold less than its full time window.
    #[serde(default)]
    pub window_truncated: bool,
}

/// Everything a server sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerMessage {
    Welcome(Welcome),
    Error {
        message: String,
    },
    Record(Arc<Record>),
    /// The client was too slow and missed this many records, counted before filtering.
    Dropped {
        count: u64,
    },
    /// Records after this one are live.
    ReplayComplete,
}

/// Encode a message as a line, including the trailing newline.
pub fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, serde_json::Error> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    Ok(line)
}

/// Decode a line, with or without its trailing newline.
pub fn decode<T: DeserializeOwned>(line: &[u8]) -> Result<T, serde_json::Error> {
    serde_json::from_slice(line)
}
