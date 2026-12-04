Logrolling is a way to watch logs from another service/application with the following characteristics:

- Require cooperation from the other service, or a sidecar application running to ingest and make logs available.
- A cli tool can attach to logging/tracing from that service at any time, even after the service has been running for a while.
  - Attaching replays the last 10s of log/trace data from the upstream service.
  - Then the attached CLI tool continues to follow the upstream service.
  - A query language like tracing-subscriber's EnvFilter allows for filtering what is shown in the logging service.
  - For tracing deployments, the cli is context-aware enough to show messages with formatting which can be switched via cli argument.
- More than 10s of lookback is not required.
- Integration, even when a sidecar is present, with rust tracing crates is allowed, this doesn't need to be general purpose, it can be a bespoke tool.
- Rather than providing security, we should just default to serving logs only locally or over a unix domain socket.
