//! Turning formatter output into wrapped, styled terminal rows.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthChar;

const TAB: &str = "    ";

/// Wrap text to `width` columns, applying the `ESC[..m` sequences the formatter
/// writes. Log content is already escaped, so no other `ESC` can appear.
pub fn rows(text: &str, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut wrapper = Wrapper {
        width,
        ..Wrapper::default()
    };
    let mut style = Style::new();
    for line in text.split_terminator('\n') {
        let mut chars = line.chars();
        while let Some(c) = chars.next() {
            match c {
                '\x1b' => {
                    let codes: String = chars.by_ref().skip(1).take_while(|c| *c != 'm').collect();
                    style = sgr(&codes);
                }
                '\t' => TAB.chars().for_each(|c| wrapper.push(c, style)),
                c => wrapper.push(c, style),
            }
        }
        wrapper.end_row();
    }
    wrapper.rows
}

#[derive(Default)]
struct Wrapper {
    width: usize,
    rows: Vec<Line<'static>>,
    spans: Vec<Span<'static>>,
    run: String,
    style: Style,
    used: usize,
}

impl Wrapper {
    fn push(&mut self, c: char, style: Style) {
        let columns = c.width().unwrap_or(0);
        if self.used + columns > self.width && self.used > 0 {
            self.end_row();
        }
        if style != self.style {
            self.end_run();
            self.style = style;
        }
        self.run.push(c);
        self.used += columns;
    }

    fn end_run(&mut self) {
        if !self.run.is_empty() {
            let run = std::mem::take(&mut self.run);
            self.spans.push(Span::styled(run, self.style));
        }
    }

    fn end_row(&mut self) {
        self.end_run();
        self.rows.push(Line::from(std::mem::take(&mut self.spans)));
        self.used = 0;
    }
}

/// The style for the codes the formatter uses.
fn sgr(codes: &str) -> Style {
    codes
        .split(';')
        .fold(Style::new(), |style, code| match code {
            "1" => style.add_modifier(Modifier::BOLD),
            "2" => style.add_modifier(Modifier::DIM),
            "3" => style.add_modifier(Modifier::ITALIC),
            "31" => style.fg(Color::Red),
            "32" => style.fg(Color::Green),
            "33" => style.fg(Color::Yellow),
            "34" => style.fg(Color::Blue),
            "35" => style.fg(Color::Magenta),
            _ => style,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(rows: &[Line<'_>]) -> Vec<String> {
        rows.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn wraps_by_display_width() {
        assert_eq!(plain(&rows("abcdef\ng\n", 4)), ["abcd", "ef", "g"]);
        assert_eq!(plain(&rows("日本語", 4)), ["日本", "語"]);
        assert_eq!(plain(&rows("a\tb", 80)), ["a    b"]);
        assert_eq!(plain(&rows("a\n\nb\n", 80)), ["a", "", "b"]);
        // Narrower than a character must still make progress.
        assert_eq!(plain(&rows("日本", 1)), ["日", "本"]);
    }

    #[test]
    fn applies_styles_across_wraps() {
        let rows = rows("\x1b[1;31mabc\x1b[0md", 2);
        assert_eq!(plain(&rows), ["ab", "cd"]);
        let red = Style::new().add_modifier(Modifier::BOLD).fg(Color::Red);
        assert_eq!(rows[0].spans[0].style, red);
        assert_eq!(rows[1].spans[0].style, red);
        assert_eq!(rows[1].spans[1].style, Style::new());
    }
}
