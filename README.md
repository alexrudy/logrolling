# Logrolling

Attach to a running Rust service and watch its `tracing` output, including the last
few seconds from before you attached.

- The service adds a `tracing-subscriber` layer which keeps the last 10s of events in
  memory and serves them over a Unix socket.
- `logrolling attach` replays them, then follows. 
- `logrolling tui` does the same interactively, with a filter you can change as you go.

It is a debugging tool: nothing is written to disk, there is no network listener and
no authentication. Unix only.

## Try it

The example service logs forever. In one terminal:

```sh
LOGROLLING_DIR=/tmp/lr LOGROLLING_SPAN_EVENTS=close cargo run --example service
```

In another:

```sh
LOGROLLING_DIR=/tmp/lr cargo run --bin logrolling -- attach example
LOGROLLING_DIR=/tmp/lr cargo run --bin logrolling -- tui example
```

## Setup

Sockets live in `/var/lib/logrolling` unless `LOGROLLING_DIR` says otherwise. Create
it once per machine:

```sh
sudo install -d -m 1777 /var/lib/logrolling
```

If you set `LOGROLLING_DIR` instead, set it for both the service and the CLI.

Install the CLI:

```sh
cargo install --git https://github.com/alexrudy/logrolling logrolling-cli
```

## Adding it to a service

The crates are not on crates.io, so depend on the repository:

```toml
[dependencies]
logrolling = { git = "https://github.com/alexrudy/logrolling" }
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter"] }
```

If Logrolling is the only subscriber you need (nothing is printed to the console):

```rust
// Serving stops when the guard is dropped, so keep it for the life of the service.
let _logrolling = logrolling::builder("my-service").init()?;
```

To keep console logs too, compose the layers:

```rust
use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};

let (layer, _logrolling) = logrolling::builder("my-service").build()?;
tracing_subscriber::registry()
    .with(fmt::layer().with_filter(EnvFilter::from_default_env()))
    .with(layer)
    .init();
```

Filter each layer separately, as above. A filter added to the registry itself, or the
`max_level_*` features of `tracing`, also limit what Logrolling can capture.

Starting fails if the socket cannot be created, for example when the directory is
missing. The `?` above makes that fatal; handle the error if the service should run
anyway.

### Settings

Each can be set on the builder. The environment variables override the code, so a
service can be adjusted without rebuilding it.

| Builder method | Environment | Meaning | Default |
| --- | --- | --- | --- |
| `capture` | `LOGROLLING_CAPTURE` | `EnvFilter` directives for what to keep | `debug` |
| `span_events` | `LOGROLLING_SPAN_EVENTS` | Span records: `none`, `all`, or a list of `new,enter,exit,close` | `none` |
| `socket_mode` | `LOGROLLING_SOCKET_MODE` | Octal socket permissions | `666` |
| `socket_path` | | The exact socket to serve on | `<dir>/<service>-<pid>.sock` |
| | `LOGROLLING_DIR` | Socket directory, if no path is set | `/var/lib/logrolling` |
| `window` | | How long records are kept | 10s |
| `max_bytes` | | Cap on the estimated size of kept records | 16 MiB |

`close` span records carry the span's busy and idle time. `enter` and `exit` are
noisy for async code, and can push other records out of the buffer.

## Using the CLI

```sh
logrolling list                      # services which can be attached to
logrolling attach                    # the name can be left out if only one is running
logrolling attach my-service -f 'warn,my_service::db=trace'
logrolling attach my-service -f '[request{id=7}]=debug'
logrolling attach my-service --no-follow --format json | jq .
```

`--format` is `full` (default), `compact`, `pretty` or `json`, following
`tracing_subscriber::fmt`. See `logrolling attach --help` for the rest, and use
`--socket PATH` for a service with a custom socket path.

### Filtering

Filters use `EnvFilter` syntax, `target[span{field=value}]=level`, comma separated.
Without `-f`, `RUST_LOG` is used, and without that everything captured is shown.

A filter can only narrow what the service captured. To see `trace`, the service has
to capture it.

There are a few differences from `EnvFilter`, listed in
[`filter.rs`](crates/logrolling-core/src/filter.rs).

### Interactive viewer

`logrolling tui [SERVICE]` filters on your side, so changing the filter also applies
to records already received. It keeps up to 64 MiB of scrollback.

| Key | Action |
| --- | --- |
| `/` or `e` | Edit the filter; Enter applies, Esc cancels |
| `f` or Tab | Change format |
| `1` `2` `3` `4` | Toggle span new, enter, exit and close records |
| Space | Pause or resume |
| Up/Down or `k`/`j`, Page Up/Down | Scroll |
| `g` or Home / `G` or End | Oldest record / follow again |
| `q` or Ctrl-C | Quit |

## Access

By default any local user can attach and read the logs, so that a service running
under another account can be debugged. On a shared machine, or if logs hold secrets,
restrict the socket with `LOGROLLING_SOCKET_MODE`, such as `600` or `660`.

## Limitations

- Neither `attach` nor `tui` reconnects when the service restarts.
- The buffer is lost when the service exits or crashes.
- The cost of capture on a busy service has not been measured.
- Services need the Rust layer.

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

| Crate | Contents |
| --- | --- |
| `logrolling` | The layer a service adds |
| `logrolling-cli` | The `logrolling` binary |
| `logrolling-core` | Records, wire protocol, filter, ring buffer, server |

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the
[MIT license](LICENSE-MIT), at your option.

Unless you state otherwise, any contribution you intentionally submit for inclusion
in this work, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.
