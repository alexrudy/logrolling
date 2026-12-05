//! The `tui` command: an interactive viewer which filters on its own side.

mod app;
mod text;

use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;
use std::time::Duration;

use logrolling_core::protocol::{Hello, PROTOCOL_VERSION, ServerMessage, decode, encode};
use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyEventKind};
use ratatui::layout::{Constraint, Layout, Position};
use ratatui::style::{Modifier, Style};
use ratatui::text::Text;
use ratatui::widgets::Paragraph;

use self::app::{App, DEFAULT_SCROLLBACK_BYTES};
use crate::Error;
use crate::attach::{self, view_filter};
use crate::format::Format;

/// Messages handled between redraws, so that a busy service cannot starve input.
const BATCH: usize = 2000;
/// Messages waiting to be handled. When full, the service starts dropping records.
const QUEUE: usize = 4096;
const TICK: Duration = Duration::from_millis(50);

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Service name, or `name-pid`. May be left out if only one is running.
    #[arg(conflicts_with = "socket")]
    service: Option<String>,
    /// Connect to this socket instead of looking for the service.
    #[arg(long)]
    socket: Option<PathBuf>,
    /// The filter to start with. Defaults to `RUST_LOG`.
    #[arg(short, long)]
    filter: Option<String>,
    /// The format to start with.
    #[arg(long, value_enum, default_value_t)]
    format: Format,
    /// How far back to replay, up to what the service keeps.
    #[arg(long, default_value = "10s", value_parser = humantime::parse_duration)]
    replay: Duration,
}

pub fn run(args: Args) -> Result<(), Error> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(Error::Message(
            "tui needs a terminal; use `attach` in pipes and scripts".into(),
        ));
    }
    let (filter_text, filter) = view_filter(args.filter)?;
    let path = attach::socket(args.socket, args.service.as_deref())?;

    let connection = |e| Error::Message(format!("connection to {} failed: {e}", path.display()));
    let mut stream = UnixStream::connect(&path).map_err(connection)?;
    // Ask for everything, so a later filter can reveal what an earlier one hid.
    let hello = Hello {
        version: PROTOCOL_VERSION,
        filter: None,
        span_events: None,
        replay: args.replay,
    };
    let request = encode(&hello).map_err(|e| Error::Message(e.to_string()))?;
    stream.write_all(&request).map_err(connection)?;

    // Wait for the welcome here, so that refusals are printed normally.
    let mut input = BufReader::new(stream);
    let welcome = match read(&mut input).map_err(connection)? {
        Some(ServerMessage::Welcome(welcome)) if welcome.version == PROTOCOL_VERSION => welcome,
        Some(ServerMessage::Error { message }) => {
            return Err(Error::Message(format!("service refused: {message}")));
        }
        _ => return Err(Error::Message("unexpected reply from the service".into())),
    };

    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let mut app = App::new(
        welcome,
        filter_text.unwrap_or_default(),
        filter,
        args.format,
        color,
        DEFAULT_SCROLLBACK_BYTES,
    );

    let (sender, receiver) = mpsc::sync_channel(QUEUE);
    thread::spawn(move || receive(input, sender));

    // Restores the terminal on panic, too.
    let terminal_error = |e| Error::Message(format!("terminal error: {e}"));
    let mut terminal = ratatui::try_init().map_err(terminal_error)?;
    let result = event_loop(&mut terminal, &mut app, &receiver);
    ratatui::restore();
    result.map_err(terminal_error)
}

/// `None` at the end of the stream.
fn read(input: &mut BufReader<UnixStream>) -> io::Result<Option<ServerMessage>> {
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Ok(None);
    }
    Ok(Some(decode(&line)?))
}

/// Read from the service until it, or the viewer, goes away.
fn receive(mut input: BufReader<UnixStream>, sender: SyncSender<ServerMessage>) {
    while let Ok(Some(message)) = read(&mut input) {
        if sender.send(message).is_err() {
            return;
        }
    }
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    receiver: &Receiver<ServerMessage>,
) -> io::Result<()> {
    let mut connected = true;
    let mut dirty = true;
    while !app.quit {
        let mut handled = 0;
        while connected && handled < BATCH {
            match receiver.try_recv() {
                Ok(ServerMessage::Record(record)) => app.push_record(record),
                Ok(ServerMessage::Dropped { count }) => app.push_missed(count),
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    connected = false;
                    app.disconnected();
                    dirty = true;
                }
            }
            handled += 1;
        }
        dirty |= handled > 0;
        if dirty {
            terminal.draw(|frame| draw(frame, app))?;
            dirty = false;
        }

        // Don't wait for input while records are backed up.
        let mut wait = if handled == BATCH {
            Duration::ZERO
        } else {
            TICK
        };
        while event::poll(wait)? {
            match event::read()? {
                Event::Key(key) if key.kind != KeyEventKind::Release => app.key(key),
                _ => {}
            }
            dirty = true;
            wait = Duration::ZERO;
        }
    }
    Ok(())
}

fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let [records, status, prompt] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(1),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let lines = app.view(records.width.into(), records.height.into());
    frame.render_widget(Paragraph::new(Text::from(lines)), records);
    let reversed = Style::new().add_modifier(Modifier::REVERSED);
    frame.render_widget(Paragraph::new(app.status()).style(reversed), status);

    let (line, cursor) = app.prompt();
    // Scroll a long filter so that the cursor stays on screen.
    let width = usize::from(prompt.width);
    let offset = cursor.map_or(0, |c| c.saturating_sub(width.saturating_sub(1)));
    let offset = u16::try_from(offset).unwrap_or(u16::MAX);
    frame.render_widget(Paragraph::new(line).scroll((0, offset)), prompt);
    if let Some(cursor) = cursor {
        let column = u16::try_from(cursor).unwrap_or(u16::MAX);
        let x = prompt.x.saturating_add(column.saturating_sub(offset));
        frame.set_cursor_position(Position::new(x, prompt.y));
    }
}
