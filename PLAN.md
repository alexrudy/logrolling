# Logrolling: Implementation Plan

See [REQUIREMENTS.md](REQUIREMENTS.md) for the goals. In short: attach to a running
service at any time, replay the last 10s of its logs and traces, then follow live,
with `EnvFilter`-style filtering and switchable formatting, over local transports only.

## 1. Architecture

```
  in-process mode
  ┌──────────────── service ─────────────────┐
  │ tracing → LogrollingLayer → ring buffer  │
  │                              └─ server ──┼── unix socket ──► logrolling attach
  └──────────────────────────────────────────┘

  sidecar mode
  service ── stdout/stderr ──► logrolling sidecar (parse → ring buffer → server) ──► attach
```

Both modes share the record type, ring buffer, server and wire protocol. Only the
ingest side differs.

### Workspace layout

| Crate | Contents |
| --- | --- |
| `crates/logrolling-core` | Record types, wire protocol, filter parser and matcher, ring buffer, server |
| `crates/logrolling` | `LogrollingLayer` for `tracing-subscriber`: the one dependency a service adds |
| `crates/logrolling-cli` | The `logrolling` binary: `attach`, `list`, `sidecar` |

## 2. Key design decisions

### 2.1 Records are self-contained

A span may have been created long before the 10s window, so records cannot refer to
spans by ID and expect the client to have seen them. Each event carries a snapshot of
its span stack.

```rust
struct Record {
    seq: u64,                 // assigned by the ring buffer
    kind: RecordKind,         // event, or span new/enter/exit/close
    timestamp: SystemTime,
    level: Level,
    target: String,
    module_path: Option<String>,
    file: Option<String>,
    line: Option<u32>,
    thread: Option<String>,
    fields: Fields,           // includes `message`; values keep their types
    spans: Vec<Arc<SpanData>>, // root first: name, target, level, fields
}
```

In-process, `SpanData` is stored in the span's extensions behind an `Arc`, so events
share it instead of copying it. `Span::record` replaces it copy-on-write, so older
events keep the values they had.

#### Span lifecycle records

Span new, enter, exit and close can be captured as records alongside events. This is
off by default. They take the level and target of their span, and the span itself is
the last entry in `spans`.

- `exit` carries the time spent in that entry.
- `close` carries the span's total busy and idle time.
- A span older than the window still reports correct totals, because timing state
  lives with the span and not in the ring buffer.

The service chooses which kinds are captured, in code or by `LOGROLLING_SPAN_EVENTS`
(`none` by default, `all`, or a list such as `new,close`). As with the capture level,
the CLI cannot show what was not captured. The server reports the setting on attach,
and the CLI warns if `--span-events` asks for more. Async spans are entered and exited
on every poll, so enabling `enter` and `exit` can crowd out events under the byte cap.

### 2.2 One ring buffer for both replay and follow

The buffer is a `Mutex<VecDeque<Arc<Record>>>` with monotonic sequence numbers and a
notification to wake readers. Each client holds only a cursor.

- Attach: set the cursor to the oldest record younger than 10s.
- Follow: read from the cursor, then wait for notification.
- Replay and live data come from the same queue, so there are no gaps or duplicates
  at the handoff.
- A slow client whose cursor has been evicted gets a `Dropped { count }` message and
  continues. It never slows the service or other clients.

Eviction is by age (10s), with a hard cap on bytes (default 16 MiB) so a log storm
cannot exhaust memory. If the cap shortens the window, the server says so on attach.
Age is measured with a monotonic clock, and checked on read as well as on write so an
idle service does not replay stale records.

### 2.3 Capture level is separate from view filter

History can only contain what was captured *before* anyone attached.

- The layer has a **capture filter**. It defaults to `debug` and can be set to
  `trace`, or any other directive, in code or by `LOGROLLING_CAPTURE`.
- The client has a **view filter**, which can only narrow what was captured.
- The server reports its capture filter on attach, and the CLI warns if the view
  filter asks for more than that.

The capture filter must be attached as a per-layer filter, so the service's console
filter does not affect Logrolling. A global filter in the service (or the
`tracing` `max_level_*` features) still limits capture; the docs need to say so.

Always capturing `debug` has a cost even with nobody attached. Milestone 6 measures it.

### 2.4 Our own filter matcher

`EnvFilter` works on `&'static Metadata` inside the emitting process, so it cannot be
applied to records received over a socket. We implement the same directive syntax in
`logrolling-core`:

```
target[span{field=value}]=level, ...
```

- Supported: bare level, target prefix, span name, field presence, field value, `off`.
- As in `EnvFilter`, the most specific target directive wins, while for directives
  matching spans any one which allows the record is enough.
- Non-numeric field values are regexes, using the same `matchers` crate as
  `EnvFilter`.
- Span directives are evaluated against the record's span stack. Records carry the
  names of declared but unrecorded fields so that presence can be matched.
- Span lifecycle records are matched like events inside their span.

Behaviour is checked with differential tests: the same events and directives go
through real `EnvFilter` and through our matcher, and the results must agree. The
deliberate differences are documented in `logrolling_core::filter`.

Filtering runs **in the server**, per client, so unwanted records are never
serialized.

### 2.5 Never block or disturb the service

- `on_event` only builds the record and pushes it. No I/O.
- The server runs on its own thread with a current-thread Tokio runtime, so the host
  does not need to use Tokio.
- The server's own events are excluded from capture, to avoid feedback loops.
- If the socket cannot be bound, `init` returns an error; the service decides whether
  that is fatal. Failures after startup never panic the host.

### 2.6 Wire protocol

Newline-delimited JSON, with a version number in the handshake. It is easy to debug
with `nc -U`, and can be swapped for a binary encoding later if profiling calls for it.

1. Client → server: `Hello { version, filter, span_events, replay }`
2. Server → client: `Welcome { version, service, pid, capture_filter,
   span_events, window_truncated }`, or `Error`
3. Server → client: a stream of `Record`, `Dropped` and `ReplayComplete`

The server limits the size of the client's request, and the number of clients.

### 2.7 Transport and discovery

- Default: a Unix socket at `<runtime-dir>/<service>-<pid>.sock`.
- `<runtime-dir>` is `$LOGROLLING_DIR`, else `/var/lib/logrolling`, which is the same
  for every user.
- Ordinary users cannot create the default, so it is set up once with
  `sudo install -d -m 1777 /var/lib/logrolling`. There is no fallback location: if the
  directory cannot be used, `init` returns an error.
- Services are often debugged from another account, so by default any local user can
  attach: the socket is mode `0666` and a new directory `0755`. The mode is
  configurable in code or by `LOGROLLING_SOCKET_MODE` to restrict it.
- An existing directory is used as it is. Ownership and permissions are not enforced:
  the machines are not shared, and an interposer could only read logs or be a nuisance.
- Discovery looks in `<runtime-dir>`.
- Socket paths are kept short (macOS limits them to about 104 bytes).
- Stale sockets are removed when a connection is refused.
- Unix sockets are the only transport. There is no TCP listener.

`logrolling list` shows live services. `logrolling attach <service>` connects by name,
and the name can be left out if only one service is running.

## 3. CLI

```
logrolling list
logrolling attach [SERVICE] [-f FILTER] [--format full|compact|pretty|json]
                  [--socket PATH] [--replay 10s] [--no-follow] [--reconnect]
                  [--span-events none|all|KINDS] [--color auto|always|never]
logrolling tui [SERVICE] [-f FILTER] [--format FORMAT] [--socket PATH] [--replay 10s]
logrolling sidecar --name NAME [--input auto|json|text] -- COMMAND [ARGS...]
```

- Formats follow `tracing_subscriber::fmt`: `full` (default), `compact`, `pretty`,
  and `json` for piping into `jq`.
- `--span-events` narrows which span lifecycle records are shown. The default is
  everything the service captures.
- The filter falls back to `RUST_LOG`, then to everything captured.
- `--reconnect` waits for the service to come back after a restart.
- Control characters in log content are escaped before reaching the terminal.
- A closed pipe (`| head`) exits quietly.

### 3.1 Interactive viewer

`attach` fixes its filter when it connects. `logrolling tui` is for exploring: the
filter can be changed while watching. `attach` stays as it is, for pipes and scripts.

**Filtering moves to the client.** The TUI asks the service for everything captured
and filters locally, with the same `logrolling_core::filter` as the server. So a new
filter applies at once to records already on screen, and can reveal ones the old filter
hid. Changing the filter in the server could not bring those back once they had left
the 10s window, and needs no protocol change this way.

The costs are that the service serializes every captured record while a TUI is
attached, and that a busy service is more likely to outpace it. Missed records are
marked in place.

- The TUI keeps its own scrollback, bounded by size (default 64 MiB), oldest dropped
  first. It can therefore hold more than 10s for as long as it runs; the service
  still keeps only 10s.
- Filter editing: the view updates when the new filter is accepted. An invalid filter
  shows the parse error and leaves the previous one in effect.
- Switch format (`full`, `compact`, `pretty`, `json`) and span record kinds at any time.
- Scroll back, pause and resume following. Pausing never stalls the connection.
- A status line shows the service, connection state, filter, counts of shown, hidden
  and missed records, and the capture warning.
- `-f` and `RUST_LOG` only set the starting filter.
- Log content is escaped as in `attach`, and the terminal is restored on exit or panic.

The capture filter is still the limit: the TUI cannot show what the service did not
keep.

## 4. Sidecar

`logrolling sidecar -- COMMAND` runs the service as a child process.

- Reads its stdout and stderr, and passes both through unchanged.
- Parses `tracing-subscriber` JSON output into full records, including spans.
- Span lifecycle records are available only if the service enables them in its
  formatter (`with_span_events`).
- Other lines become records with target `stdout` or `stderr` and level `info`.
  Parsing of the human-readable formats is not planned.
- Forwards signals and exits with the child's status.
- Applies a maximum line length.

The sidecar only sees what the service prints, so the service's own log level is the
capture limit. The CLI shows this instead of a capture filter.

Reading from a plain pipe (`service | logrolling sidecar`) can be added later.

## 5. Milestones

Each milestone ends with passing tests, `clippy` and `fmt`.

1. **Skeleton and core types.** Workspace (all crates `publish = false`, edition 2024),
   `Record`, protocol messages.
   *Done when:* serialization round-trip tests pass.
2. **Ring buffer and server.** Eviction, cursors, drop reporting, Unix socket.
   *Done when:* tests with a controlled clock show a correct 10s window, and an
   attach during heavy writing has no gaps or duplicates.
3. **Tracing layer.** Event and span capture, span lifecycle records with timings,
   `init` helper, an example service.
   *Done when:* `nc -U` against the example shows replay then live records, and
   timing tests pass for nested, re-entered and concurrently entered spans.
4. **CLI attach.** `attach`, `list`, the four formats, discovery.
   *Done when:* the end-to-end path works against the example service.
5. **Filtering.** Parser, matcher, differential tests, capture-level warning.
   *Done when:* the differential tests agree with `EnvFilter`.
6. **Interactive viewer.** `logrolling tui` as in section 3.1.
   *Done when:* tests show that changing the filter re-filters records already
   received, and the viewer works against the example service.
7. **Hardening.** Benchmarks (`on_event` overhead with and without clients, and with
   span lifecycle records on and off; throughput to an unfiltered client), slow and
   misbehaving clients, stale sockets, reconnect (in `attach` and the TUI).
8. **Sidecar.** Child process handling and parsers.
   *Done when:* a service using only `fmt().json()` can be attached to.

Milestones 1–5 give a usable tool.

Main dependencies: `tracing`, `tracing-subscriber`, `tokio`, `serde`, `serde_json`,
`clap`, `thiserror`, and `ratatui` for the TUI.

## 6. Out of scope for now

- Services keeping more than 10s of history, or anything persisted to disk.
- TCP, authentication, TLS, remote access.
- Non-Rust integrations and OpenTelemetry.
- Changing the service's capture level from the CLI.
- Windows.

Records still in the buffer are lost if an in-process service dies. The sidecar keeps
its buffer after the child exits, but only until the sidecar itself exits (a short
grace period lets attached clients drain).

## 7. Decisions

| Question | Decision |
| --- | --- |
| Capture level | `debug` by default, configurable up to `trace` |
| Span new/enter/exit/close | Configurable, off by default; timings when captured |
| Sidecar input | Runs the service as a child process |
| Transport | Unix domain sockets only; no TCP |
| Interactive filtering | A TUI which filters on the client |
| Publishing | Public on GitHub; not published to crates.io |
| Socket access | Any local user by default; no ownership or permission checks |
