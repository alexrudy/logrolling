//! The `logrolling` command line tool.

mod attach;
mod discover;
mod format;
mod tui;

use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use logrolling_core::paths;

use crate::format::escape;

/// Attach to a service's logs.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the services which can be attached to.
    List,
    /// Replay a service's recent logs, then follow them.
    Attach(attach::Args),
    /// Watch a service interactively, changing the filter as you go.
    Tui(tui::Args),
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        Command::List => list(),
        Command::Attach(args) => attach::run(args),
        Command::Tui(args) => tui::run(args),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        // Typically `| head`: whoever was reading has what they wanted.
        Err(Error::Output(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(Error::Output(e)) => fail(&format!("cannot write output: {e}")),
        Err(Error::Message(message)) => fail(&message),
    }
}

fn fail(message: &str) -> ExitCode {
    eprintln!("logrolling: {}", escape(message));
    ExitCode::FAILURE
}

/// Why a command failed.
#[derive(Debug)]
enum Error {
    /// Writing to stdout failed.
    Output(io::Error),
    Message(String),
}

fn list() -> Result<(), Error> {
    let dir = paths::runtime_dir();
    let services = discover::services(&dir).map_err(Error::Message)?;
    if services.is_empty() {
        eprintln!("no services found in {}", dir.display());
        return Ok(());
    }
    let mut out = io::stdout().lock();
    let width = services.iter().map(|s| s.name.len()).fold(7, usize::max);
    writeln!(out, "{:width$}  {:>7}  SOCKET", "SERVICE", "PID").map_err(Error::Output)?;
    for service in services {
        let pid = service
            .pid
            .map_or_else(|| "-".into(), |pid| pid.to_string());
        let note = if service.accessible {
            ""
        } else {
            "  (permission denied)"
        };
        writeln!(
            out,
            "{:width$}  {pid:>7}  {}{note}",
            escape(&service.name),
            escape(&service.path.display().to_string()),
        )
        .map_err(Error::Output)?;
    }
    Ok(())
}
