//! Types shared between Logrolling services, sidecars and clients.

pub mod buffer;
pub mod filter;
pub mod paths;
pub mod protocol;
pub mod record;
pub mod server;
pub mod span_events;

pub use record::{FieldValue, Fields, Level, Record, RecordKind, SpanData};
pub use span_events::{ParseSpanEventsError, SpanEvents};
