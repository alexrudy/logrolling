//! The viewer's state, independent of any terminal.

use std::collections::VecDeque;
use std::sync::Arc;

use clap::ValueEnum;
use logrolling_core::buffer::estimated_size;
use logrolling_core::filter::Filter;
use logrolling_core::protocol::Welcome;
use logrolling_core::{Record, SpanEvents};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use super::text;
use crate::format::{Format, Formatter, escape};

/// The default cap on the estimated size of the scrollback.
pub const DEFAULT_SCROLLBACK_BYTES: usize = 64 * 1024 * 1024;

const SPAN_KINDS: [(char, SpanEvents); 4] = [
    ('1', SpanEvents::NEW),
    ('2', SpanEvents::ENTER),
    ('3', SpanEvents::EXIT),
    ('4', SpanEvents::CLOSE),
];

enum Item {
    Record(Arc<Record>),
    /// Records lost here because we read too slowly.
    Missed(u64),
}

struct Entry {
    item: Item,
    size: usize,
}

/// The row at the top of a paused view.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Anchor {
    id: u64,
    row: usize,
}

/// Text being typed into the filter prompt.
#[derive(Debug)]
struct Editor {
    text: Vec<char>,
    cursor: usize,
    error: Option<String>,
}

pub struct App {
    welcome: Welcome,
    connected: bool,
    /// Every record received, shown or not. Ids are contiguous from `first_id`.
    entries: VecDeque<Entry>,
    first_id: u64,
    bytes: usize,
    max_bytes: usize,
    /// How many of the entries are [`Item::Missed`], which are always visible.
    markers: usize,
    /// Ids of the entries which pass the filter, in order.
    visible: VecDeque<u64>,
    filter: Filter,
    filter_text: String,
    span_events: SpanEvents,
    formatter: Formatter,
    format: Format,
    color: bool,
    missed: u64,
    /// `None` while following the newest records.
    anchor: Option<Anchor>,
    editor: Option<Editor>,
    /// Columns and rows of the record area, as last drawn.
    size: (usize, usize),
    pub quit: bool,
}

impl App {
    pub fn new(
        welcome: Welcome,
        filter_text: String,
        filter: Filter,
        format: Format,
        color: bool,
        max_bytes: usize,
    ) -> Self {
        Self {
            welcome,
            connected: true,
            entries: VecDeque::new(),
            first_id: 0,
            bytes: 0,
            max_bytes,
            markers: 0,
            visible: VecDeque::new(),
            filter,
            filter_text,
            span_events: SpanEvents::ALL,
            formatter: Formatter::new(format, color),
            format,
            color,
            missed: 0,
            anchor: None,
            editor: None,
            size: (80, 24),
            quit: false,
        }
    }

    pub fn push_record(&mut self, record: Arc<Record>) {
        let size = estimated_size(&record);
        self.push(Item::Record(record), size);
    }

    pub fn push_missed(&mut self, count: u64) {
        self.missed += count;
        self.markers += 1;
        self.push(Item::Missed(count), size_of::<Entry>());
    }

    pub fn disconnected(&mut self) {
        self.connected = false;
    }

    fn push(&mut self, item: Item, size: usize) {
        let id = self.first_id + self.entries.len() as u64;
        if self.shows(&item) {
            self.visible.push_back(id);
        }
        self.bytes += size;
        self.entries.push_back(Entry { item, size });
        // Keep at least the newest, however large it is.
        while self.bytes > self.max_bytes && self.entries.len() > 1 {
            let Some(old) = self.entries.pop_front() else {
                break;
            };
            self.bytes -= old.size;
            self.markers -= usize::from(matches!(old.item, Item::Missed(_)));
            if self.visible.front() == Some(&self.first_id) {
                self.visible.pop_front();
            }
            self.first_id += 1;
        }
    }

    fn shows(&self, item: &Item) -> bool {
        match item {
            Item::Record(record) => {
                self.span_events.allows(record.kind) && self.filter.allows(record)
            }
            Item::Missed(_) => true,
        }
    }

    /// Apply the filter and span selection to everything held.
    fn refilter(&mut self) {
        self.visible = (self.first_id..)
            .zip(&self.entries)
            .filter(|(_, entry)| self.shows(&entry.item))
            .map(|(id, _)| id)
            .collect();
    }

    fn rows(&self, index: usize) -> Vec<Line<'static>> {
        let entry = &self.entries[(self.visible[index] - self.first_id) as usize];
        match &entry.item {
            Item::Record(record) => {
                let mut out = String::new();
                self.formatter.format(record, &mut out);
                text::rows(&out, self.size.0)
            }
            Item::Missed(count) => {
                let message = format!("--- missed {count} records (reading too slowly) ---");
                let style = if self.color {
                    Style::new().fg(Color::Yellow)
                } else {
                    Style::new()
                };
                vec![Line::from(Span::styled(message, style))]
            }
        }
    }

    /// The position of the first row when following.
    fn follow_top(&self) -> (usize, usize) {
        let mut needed = self.size.1;
        for index in (0..self.visible.len()).rev() {
            let rows = self.rows(index).len();
            if rows >= needed {
                return (index, rows - needed);
            }
            needed -= rows;
        }
        (0, 0)
    }

    /// The first row on screen, as an index into `visible` and a row within it.
    fn top(&self) -> (usize, usize) {
        let Some(anchor) = self.anchor else {
            return self.follow_top();
        };
        // Never leave the screen part empty while there are older records to show.
        let bottom = self.follow_top();
        // The anchor may since have been evicted or filtered out.
        let index = self.visible.partition_point(|id| *id < anchor.id);
        let wanted = match self.visible.get(index) {
            Some(id) if *id == anchor.id => {
                let last = self.rows(index).len().saturating_sub(1);
                (index, anchor.row.min(last))
            }
            Some(_) => (index, 0),
            None => return bottom,
        };
        wanted.min(bottom)
    }

    fn anchor_at(&self, (index, row): (usize, usize)) -> Anchor {
        let next = self.first_id + self.entries.len() as u64;
        Anchor {
            id: self.visible.get(index).copied().unwrap_or(next),
            row,
        }
    }

    /// Move the view by a number of rows, negative for towards older records.
    fn scroll(&mut self, by: isize) {
        let (mut index, mut row) = self.top();
        if by < 0 {
            if (index, row) == (0, 0) {
                return;
            }
            for _ in 0..by.unsigned_abs() {
                if row > 0 {
                    row -= 1;
                } else if index > 0 {
                    index -= 1;
                    row = self.rows(index).len().saturating_sub(1);
                } else {
                    break;
                }
            }
        } else {
            if self.anchor.is_none() {
                return;
            }
            for _ in 0..by {
                if row + 1 < self.rows(index).len() {
                    row += 1;
                } else if index + 1 < self.visible.len() {
                    index += 1;
                    row = 0;
                } else {
                    break;
                }
            }
            // Reaching the bottom resumes following.
            if (index, row) >= self.follow_top() {
                self.anchor = None;
                return;
            }
        }
        self.anchor = Some(self.anchor_at((index, row)));
    }

    /// The records on screen, for an area of this size.
    pub fn view(&mut self, width: usize, height: usize) -> Vec<Line<'static>> {
        self.size = (width, height);
        let (index, row) = self.top();
        let mut lines = Vec::with_capacity(height);
        let mut skip = row;
        for index in index..self.visible.len() {
            if lines.len() >= height {
                break;
            }
            lines.extend(self.rows(index).into_iter().skip(skip));
            skip = 0;
        }
        lines.truncate(height);
        lines
    }

    pub fn status(&self) -> String {
        let state = match (self.connected, self.anchor) {
            (false, _) => "DISCONNECTED",
            (true, Some(_)) => "PAUSED",
            (true, None) => "following",
        };
        let records = self.entries.len() - self.markers;
        let shown = self.visible.len() - self.markers;
        let format = self
            .format
            .to_possible_value()
            .map_or_else(String::new, |v| v.get_name().to_owned());
        let mut status = format!(
            " {} ({}) {state} | shown {shown} hidden {}",
            escape(&self.welcome.service),
            self.welcome.pid,
            records - shown,
        );
        if self.missed > 0 {
            status.push_str(&format!(" missed {}", self.missed));
        }
        status.push_str(&format!(" | {format} | spans {}", self.span_events));
        if let Some(captured) = self.welcome.span_events {
            status.push_str(&format!(" (captured {captured})"));
        }
        status
    }

    /// Why the view may show less than was asked for.
    pub fn warning(&self) -> Option<String> {
        if let Some(capture) = &self.welcome.capture_filter
            && let Ok(parsed) = capture.parse()
            && let Some(directive) = self.filter.exceeding(&parsed)
        {
            return Some(format!(
                "filter asks for {directive:?}, but only {capture:?} is captured"
            ));
        }
        self.welcome
            .window_truncated
            .then(|| "the service's buffer was full, so the replay is shortened".to_owned())
    }

    /// The line below the status, and the cursor column if it is being edited.
    pub fn prompt(&self) -> (Line<'static>, Option<usize>) {
        let styled = |text: String, color| {
            let style = if self.color {
                Style::new().fg(color)
            } else {
                Style::new()
            };
            Span::styled(text, style)
        };
        const LABEL: &str = "filter: ";
        if let Some(editor) = &self.editor {
            let text: String = editor.text.iter().collect();
            let mut spans = vec![Span::raw(format!("{LABEL}{}", escape(&text)))];
            if let Some(error) = &editor.error {
                spans.push(styled(format!("  {}", escape(error)), Color::Red));
            }
            let before: String = editor.text[..editor.cursor].iter().collect();
            let cursor = Span::raw(format!("{LABEL}{}", escape(&before))).width();
            return (Line::from(spans), Some(cursor));
        }
        let filter = if self.filter_text.is_empty() {
            "(none)".to_owned()
        } else {
            escape(&self.filter_text).into_owned()
        };
        let mut spans = vec![Span::raw(format!("{LABEL}{filter}"))];
        match self.warning() {
            Some(warning) => spans.push(styled(
                format!("  warning: {}", escape(&warning)),
                Color::Yellow,
            )),
            None => spans.push(styled(
                "  / edit  f format  1-4 spans  space pause  q quit".to_owned(),
                Color::DarkGray,
            )),
        }
        (Line::from(spans), None)
    }

    pub fn key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            self.quit = true;
        } else if self.editor.is_some() {
            self.edit(key.code, control);
        } else {
            self.command(key.code);
        }
    }

    fn command(&mut self, code: KeyCode) {
        let page = self.size.1.saturating_sub(1).max(1) as isize;
        match code {
            KeyCode::Char('q') => self.quit = true,
            KeyCode::Char('/' | 'e') => {
                let text: Vec<_> = self.filter_text.chars().collect();
                self.editor = Some(Editor {
                    cursor: text.len(),
                    text,
                    error: None,
                });
            }
            KeyCode::Char('f') | KeyCode::Tab => {
                let formats = Format::value_variants();
                let index = formats.iter().position(|f| *f == self.format);
                self.format = formats[(index.unwrap_or(0) + 1) % formats.len()];
                self.formatter = Formatter::new(self.format, self.color);
                if let Some(anchor) = &mut self.anchor {
                    anchor.row = 0;
                }
            }
            KeyCode::Char(c) if SPAN_KINDS.iter().any(|(key, _)| *key == c) => {
                for (_, kind) in SPAN_KINDS.iter().filter(|(key, _)| *key == c) {
                    self.span_events = self.span_events ^ *kind;
                }
                self.refilter();
            }
            KeyCode::Char(' ') => {
                self.anchor = match self.anchor {
                    Some(_) => None,
                    None => Some(self.anchor_at(self.follow_top())),
                };
            }
            KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
            KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
            KeyCode::PageUp => self.scroll(-page),
            KeyCode::PageDown => self.scroll(page),
            KeyCode::Home | KeyCode::Char('g') => self.anchor = Some(self.anchor_at((0, 0))),
            KeyCode::End | KeyCode::Char('G') => self.anchor = None,
            _ => {}
        }
    }

    fn edit(&mut self, code: KeyCode, control: bool) {
        let Some(editor) = &mut self.editor else {
            return;
        };
        match code {
            KeyCode::Esc => self.editor = None,
            KeyCode::Enter => {
                let text: String = editor.text.iter().collect();
                match text.parse() {
                    Ok(filter) => {
                        self.filter = filter;
                        self.filter_text = text;
                        self.editor = None;
                        self.refilter();
                    }
                    // The previous filter stays in effect.
                    Err(error) => editor.error = Some(error.to_string()),
                }
            }
            KeyCode::Left => editor.cursor = editor.cursor.saturating_sub(1),
            KeyCode::Right => editor.cursor = (editor.cursor + 1).min(editor.text.len()),
            KeyCode::Home => editor.cursor = 0,
            KeyCode::End => editor.cursor = editor.text.len(),
            KeyCode::Char('a') if control => editor.cursor = 0,
            KeyCode::Char('e') if control => editor.cursor = editor.text.len(),
            KeyCode::Char('u') if control => {
                editor.text.drain(..editor.cursor);
                editor.cursor = 0;
                editor.error = None;
            }
            KeyCode::Backspace if editor.cursor > 0 => {
                editor.cursor -= 1;
                editor.text.remove(editor.cursor);
                editor.error = None;
            }
            KeyCode::Delete if editor.cursor < editor.text.len() => {
                editor.text.remove(editor.cursor);
                editor.error = None;
            }
            KeyCode::Char(c) if !control => {
                editor.text.insert(editor.cursor, c);
                editor.cursor += 1;
                editor.error = None;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use logrolling_core::protocol::PROTOCOL_VERSION;
    use logrolling_core::{FieldValue, Level, RecordKind};

    use super::*;

    fn app(max_bytes: usize) -> App {
        let welcome = Welcome {
            version: PROTOCOL_VERSION,
            service: "svc".into(),
            pid: 7,
            capture_filter: Some("debug".into()),
            span_events: Some(SpanEvents::CLOSE),
            window_truncated: false,
        };
        let mut app = App::new(
            welcome,
            String::new(),
            Filter::default(),
            Format::Full,
            false,
            max_bytes,
        );
        app.view(200, 3);
        app
    }

    fn record(level: Level, message: &str) -> Arc<Record> {
        Arc::new(Record {
            seq: 0,
            kind: RecordKind::Event,
            timestamp: SystemTime::UNIX_EPOCH,
            level,
            target: "t".into(),
            module_path: None,
            file: None,
            line: None,
            thread: None,
            fields: [("message", FieldValue::Debug(message.into()))]
                .into_iter()
                .collect(),
            spans: Vec::new(),
        })
    }

    fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn set_filter(app: &mut App, filter: &str) {
        press(app, KeyCode::Char('/'));
        app.key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        filter.chars().for_each(|c| press(app, KeyCode::Char(c)));
        press(app, KeyCode::Enter);
    }

    /// The messages on screen.
    fn screen(app: &mut App) -> Vec<String> {
        let (width, height) = app.size;
        app.view(width, height)
            .iter()
            .map(|line| {
                let line = line.to_string();
                line.rsplit(": ").next().unwrap().to_owned()
            })
            .collect()
    }

    fn numbered(app: &mut App, range: std::ops::Range<u32>) {
        for i in range {
            app.push_record(record(Level::Info, &i.to_string()));
        }
    }

    #[test]
    fn changing_the_filter_refilters_what_was_already_received() {
        let mut app = app(usize::MAX);
        set_filter(&mut app, "warn");
        app.push_record(record(Level::Debug, "detail"));
        app.push_record(record(Level::Error, "failure"));
        assert_eq!(screen(&mut app), ["failure"]);
        assert!(app.status().contains("shown 1 hidden 1"));

        // Records hidden when they arrived come back.
        set_filter(&mut app, "debug");
        assert_eq!(screen(&mut app), ["detail", "failure"]);
        set_filter(&mut app, "off");
        assert_eq!(screen(&mut app), Vec::<String>::new());
        set_filter(&mut app, "");
        assert_eq!(screen(&mut app), ["detail", "failure"]);
    }

    #[test]
    fn invalid_filter_keeps_the_previous_one() {
        let mut app = app(usize::MAX);
        set_filter(&mut app, "warn");
        app.push_record(record(Level::Info, "hidden"));
        set_filter(&mut app, "t=loud");

        let (prompt, cursor) = app.prompt();
        assert!(prompt.to_string().contains("unknown level"));
        assert!(cursor.is_some(), "still editing");
        assert_eq!(screen(&mut app), Vec::<String>::new());

        press(&mut app, KeyCode::Esc);
        assert!(app.prompt().0.to_string().starts_with("filter: warn"));
    }

    #[test]
    fn editing_in_the_middle_of_the_filter() {
        let mut app = app(usize::MAX);
        press(&mut app, KeyCode::Char('/'));
        "wrn"
            .chars()
            .for_each(|c| press(&mut app, KeyCode::Char(c)));
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Left);
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.prompt().1, Some("filter: wa".len()));
        // Keys which are commands elsewhere are just text here.
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.filter_text, "warn");
        assert!(!app.quit);
    }

    #[test]
    fn warns_when_the_filter_asks_for_more_than_is_captured() {
        let mut app = app(usize::MAX);
        assert_eq!(app.warning(), None);
        set_filter(&mut app, "trace");
        assert!(app.warning().unwrap().contains("only \"debug\""));
    }

    #[test]
    fn follows_until_paused() {
        let mut app = app(usize::MAX);
        numbered(&mut app, 0..10);
        assert_eq!(screen(&mut app), ["7", "8", "9"]);

        press(&mut app, KeyCode::Char(' '));
        numbered(&mut app, 10..12);
        assert_eq!(screen(&mut app), ["7", "8", "9"]);
        assert!(app.status().contains("PAUSED"));

        press(&mut app, KeyCode::Char(' '));
        assert_eq!(screen(&mut app), ["9", "10", "11"]);
    }

    #[test]
    fn scrolls_back_and_resumes_at_the_bottom() {
        let mut app = app(usize::MAX);
        numbered(&mut app, 0..10);
        press(&mut app, KeyCode::Up);
        assert_eq!(screen(&mut app), ["6", "7", "8"]);
        press(&mut app, KeyCode::PageUp);
        assert_eq!(screen(&mut app), ["4", "5", "6"]);
        press(&mut app, KeyCode::Home);
        assert_eq!(screen(&mut app), ["0", "1", "2"]);
        press(&mut app, KeyCode::Up);
        assert_eq!(screen(&mut app), ["0", "1", "2"]);
        press(&mut app, KeyCode::Down);
        assert_eq!(screen(&mut app), ["1", "2", "3"]);
        for _ in 0..20 {
            press(&mut app, KeyCode::Down);
        }
        assert!(app.status().contains("following"));
        assert_eq!(screen(&mut app), ["7", "8", "9"]);
    }

    #[test]
    fn scrolls_within_records_taller_than_a_row() {
        let mut app = app(usize::MAX);
        app.push_record(record(Level::Info, "a\nb\nc\nd\ne"));
        assert_eq!(screen(&mut app), ["c", "d", "e"]);
        press(&mut app, KeyCode::Up);
        assert_eq!(screen(&mut app), ["b", "c", "d"]);
        press(&mut app, KeyCode::Down);
        assert!(app.status().contains("following"));
    }

    #[test]
    fn too_few_records_to_scroll() {
        let mut app = app(usize::MAX);
        numbered(&mut app, 0..2);
        press(&mut app, KeyCode::Up);
        assert!(app.status().contains("following"));
        assert_eq!(screen(&mut app), ["0", "1"]);
    }

    #[test]
    fn paused_view_survives_filtering_and_eviction() {
        let size = estimated_size(&record(Level::Info, "0"));
        let mut app = app(size * 6);
        numbered(&mut app, 0..6);
        press(&mut app, KeyCode::Home);
        assert_eq!(screen(&mut app), ["0", "1", "2"]);

        // The oldest are evicted from under the paused view.
        numbered(&mut app, 6..8);
        assert_eq!(app.entries.len(), 6);
        assert_eq!(screen(&mut app), ["2", "3", "4"]);

        set_filter(&mut app, "off");
        assert_eq!(screen(&mut app), Vec::<String>::new());
        set_filter(&mut app, "info");
        assert_eq!(screen(&mut app), ["2", "3", "4"]);
    }

    #[test]
    fn filtering_while_paused_fills_the_screen() {
        let mut app = app(usize::MAX);
        for i in 0..5 {
            app.push_record(record(Level::Warn, &i.to_string()));
        }
        numbered(&mut app, 5..9);
        press(&mut app, KeyCode::Char(' '));
        set_filter(&mut app, "warn");
        assert_eq!(screen(&mut app), ["2", "3", "4"]);
    }

    #[test]
    fn missed_records_are_marked_in_place_whatever_the_filter() {
        let mut app = app(usize::MAX);
        numbered(&mut app, 0..1);
        app.push_missed(42);
        set_filter(&mut app, "off");
        assert_eq!(screen(&mut app).len(), 1);
        assert!(screen(&mut app)[0].contains("missed 42 records"));
        assert!(app.status().contains("shown 0 hidden 1 missed 42"));
    }

    #[test]
    fn span_kinds_can_be_toggled() {
        let mut app = app(usize::MAX);
        let mut close = (*record(Level::Info, "")).clone();
        close.kind = RecordKind::SpanClose {
            busy: None,
            idle: None,
        };
        app.push_record(Arc::new(close));
        assert_eq!(screen(&mut app), ["close"]);
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(screen(&mut app), Vec::<String>::new());
        assert!(
            app.status()
                .contains("spans new,enter,exit (captured close)")
        );
        press(&mut app, KeyCode::Char('4'));
        assert_eq!(screen(&mut app), ["close"]);
    }

    #[test]
    fn format_cycles() {
        let mut app = app(usize::MAX);
        for expected in ["compact", "pretty", "json", "full"] {
            press(&mut app, KeyCode::Char('f'));
            assert!(app.status().contains(&format!("| {expected} |")));
        }
    }
}
