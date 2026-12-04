//! Make a service's `tracing` data available to Logrolling.
//!
//! The last few seconds of events are kept in memory and served over a Unix socket,
//! so a client can attach at any time.
//!
//! ```no_run
//! # fn main() -> Result<(), logrolling::InitError> {
//! // Serving stops when the guard is dropped, so keep it for the life of the service.
//! let _logrolling = logrolling::builder("my-service").init()?;
//! # Ok(())
//! # }
//! ```
//!
//! To keep other output, such as console logs, compose the layer yourself:
//!
//! ```no_run
//! use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};
//!
//! # fn main() -> Result<(), logrolling::InitError> {
//! let (layer, _logrolling) = logrolling::builder("my-service").build()?;
//! tracing_subscriber::registry()
//!     // Filter each layer separately. A filter added to the registry itself would
//!     // also limit what Logrolling captures.
//!     .with(fmt::layer().with_filter(EnvFilter::from_default_env()))
//!     .with(layer)
//!     .init();
//! # Ok(())
//! # }
//! ```
//!
//! The `max_level_*` features of `tracing` also limit what can be captured.
//!
//! # Environment
//!
//! These override what is set in code, so a service can be adjusted without being
//! rebuilt. Empty values are ignored.
//!
//! | Variable | Meaning | Default |
//! | --- | --- | --- |
//! | `LOGROLLING_CAPTURE` | `EnvFilter` directives for what to keep | `debug` |
//! | `LOGROLLING_SPAN_EVENTS` | `none`, `all`, or a list of `new,enter,exit,close` | `none` |
//! | `LOGROLLING_SOCKET_MODE` | Octal socket permissions | `666` |
//! | `LOGROLLING_DIR` | Socket directory, unless a path is set in code | `/var/lib/logrolling` |

mod builder;
mod layer;

pub use builder::{Builder, Guard, InitError, builder};
pub use layer::LogrollingLayer;
pub use logrolling_core::SpanEvents;
