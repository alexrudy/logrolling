//! The `attach` command.

use std::io::{self, BufRead, BufReader, BufWriter, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use clap::ValueEnum;
use logrolling_core::filter::Filter;
use logrolling_core::protocol::{Hello, PROTOCOL_VERSION, ServerMessage, Welcome, decode, encode};
use logrolling_core::{SpanEvents, paths};

use crate::Error;
use crate::discover;
use crate::format::{Format, Formatter, escape};

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Service name, or `name-pid`. May be left out if only one is running.
    #[arg(conflicts_with = "socket")]
    service: Option<String>,
    /// Connect to this socket instead of looking for the service.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// How the records are shown.
    #[arg(long, value_enum, default_value_t)]
    format: Format,
    /// Which records to show, as `EnvFilter` directives such as
    /// `info,app::db=trace` or `[request{id=7}]=debug`. Defaults to `RUST_LOG`, and
    /// then to everything the service captures.
    #[arg(short, long)]
    filter: Option<String>,
    /// How far back to replay, up to what the service keeps.
    #[arg(long, default_value = "10s", value_parser = humantime::parse_duration)]
    replay: Duration,
    /// Exit after the replay.
    #[arg(long)]
    no_follow: bool,
    /// Span records to show: none, all, or a list of new,enter,exit,close.
    /// By default, everything the service captures.
    #[arg(long)]
    span_events: Option<SpanEvents>,
    #[arg(long, value_enum, default_value_t)]
    color: Color,
}

#[derive(Debug, Clone, Copy, Default, ValueEnum)]
enum Color {
    #[default]
    Auto,
    Always,
    Never,
}

/// The filter to use, from the arguments or else the environment.
pub fn view_filter(argument: Option<String>) -> Result<(Option<String>, Filter), Error> {
    let (text, source) = match argument {
        Some(text) => (Some(text), "--filter"),
        None => (
            std::env::var("RUST_LOG").ok().filter(|v| !v.is_empty()),
            "RUST_LOG",
        ),
    };
    // Checked here so mistakes are reported before connecting.
    let filter = text
        .as_deref()
        .unwrap_or_default()
        .parse()
        .map_err(|e| Error::Message(format!("{source}: {e}")))?;
    if source == "RUST_LOG"
        && let Some(text) = &text
    {
        eprintln!("logrolling: filtering by RUST_LOG={}", escape(text));
    }
    Ok((text, filter))
}

/// The given socket, or else the one for the wanted service.
pub fn socket(explicit: Option<PathBuf>, service: Option<&str>) -> Result<PathBuf, Error> {
    if let Some(path) = explicit {
        return Ok(path);
    }
    let services = discover::services(&paths::runtime_dir()).map_err(Error::Message)?;
    let service = discover::select(&services, service).map_err(Error::Message)?;
    Ok(service.path.clone())
}

pub fn run(args: Args) -> Result<(), Error> {
    let (filter_text, filter) = view_filter(args.filter)?;
    let path = socket(args.socket, args.service.as_deref())?;
    let color = match args.color {
        Color::Always => true,
        Color::Never => false,
        Color::Auto => {
            io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
        }
    };

    let connection = |e| Error::Message(format!("connection to {} failed: {e}", path.display()));
    let mut stream = UnixStream::connect(&path).map_err(connection)?;
    let hello = Hello {
        version: PROTOCOL_VERSION,
        filter: filter_text,
        span_events: args.span_events,
        replay: args.replay,
    };
    let request = encode(&hello).map_err(|e| Error::Message(e.to_string()))?;
    stream.write_all(&request).map_err(connection)?;

    // The stream stays open for writing: closing it would end the session.
    let mut input = BufReader::new(&stream);
    let mut output = BufWriter::new(io::stdout().lock());
    let formatter = Formatter::new(args.format, color);
    let mut line = Vec::new();
    let mut text = String::new();
    let mut welcomed = false;
    loop {
        line.clear();
        input.read_until(b'\n', &mut line).map_err(connection)?;
        if line.last() != Some(&b'\n') {
            break;
        }
        let message = decode(&line)
            .map_err(|e| Error::Message(format!("invalid message from service: {e}")))?;
        match message {
            ServerMessage::Welcome(welcome) => {
                describe(&welcome, &filter, args.span_events)?;
                welcomed = true;
            }
            ServerMessage::Error { message } => {
                return Err(Error::Message(format!("service refused: {message}")));
            }
            ServerMessage::Record(record) => {
                text.clear();
                formatter.format(&record, &mut text);
                output.write_all(text.as_bytes()).map_err(Error::Output)?;
            }
            ServerMessage::Dropped { count } => {
                output.flush().map_err(Error::Output)?;
                eprintln!("logrolling: missed {count} records (reading too slowly)");
            }
            ServerMessage::ReplayComplete => {
                if args.no_follow {
                    return output.flush().map_err(Error::Output);
                }
            }
        }
        // Batch writes while more is already waiting.
        if !input.buffer().contains(&b'\n') {
            output.flush().map_err(Error::Output)?;
        }
    }
    output.flush().map_err(Error::Output)?;
    if !welcomed {
        Err(Error::Message("service closed the connection".into()))
    } else if args.no_follow {
        Err(Error::Message("service disconnected during replay".into()))
    } else {
        eprintln!("logrolling: service disconnected");
        Ok(())
    }
}

fn describe(welcome: &Welcome, filter: &Filter, wanted: Option<SpanEvents>) -> Result<(), Error> {
    if welcome.version != PROTOCOL_VERSION {
        return Err(Error::Message(format!(
            "service speaks protocol version {}, not {PROTOCOL_VERSION}",
            welcome.version
        )));
    }
    let capture = welcome
        .capture_filter
        .as_deref()
        .map_or_else(String::new, |f| format!(", capturing {f:?}"));
    eprintln!(
        "logrolling: attached to {} (pid {}){}",
        escape(&welcome.service),
        welcome.pid,
        escape(&capture)
    );
    if let Some(capture) = &welcome.capture_filter
        && let Ok(parsed) = capture.parse()
        && let Some(directive) = filter.exceeding(&parsed)
    {
        eprintln!(
            "logrolling: warning: the filter asks for {}, but the service only captures {}",
            escape(&format!("{directive:?}")),
            escape(&format!("{capture:?}"))
        );
    }
    if let (Some(wanted), Some(captured)) = (wanted, welcome.span_events)
        && !captured.contains(wanted)
    {
        eprintln!(
            "logrolling: warning: asked for span events {wanted}, but the service captures {captured}"
        );
    }
    if welcome.window_truncated {
        eprintln!("logrolling: warning: the service's buffer is full, so the replay is shortened");
    }
    Ok(())
}
