//! `EnvFilter` directives, applied to records.
//!
//! The syntax is `target[span{field=value}]=level`, comma separated, as for
//! `tracing_subscriber::EnvFilter`, which cannot itself be used: it only works on
//! metadata inside the emitting process. A record is shown if either:
//!
//! - the most specific directive without a span name or field value allows its
//!   target and level (`warn`, `app::db=debug`, `[{user}]=trace`), or
//! - any span it is inside matches a directive allowing its level (`[request]=trace`,
//!   `[{user=ann}]=debug`).
//!
//! Field values which are not numbers or booleans are regexes matching the whole of a
//! string, `Debug` or error value.
//!
//! # Differences from `EnvFilter`
//!
//! - Span context is the record's parents, not the spans entered on the emitting
//!   thread. These differ for explicit parents.
//! - Field values are those held when the record was made. `EnvFilter` remembers a
//!   match even if the value is later replaced, and ignores values recorded after a
//!   span was entered until it is entered again.
//! - A span's lifecycle records are matched like events inside that span.
//! - The spans shown with a record are not filtered.
//! - Spaces around directives are ignored, and `{a=1,b=2}` is accepted.
//! - An empty filter shows everything.

use std::cmp::Reverse;
use std::str::FromStr;

use matchers::Pattern;

use crate::record::{FieldValue, Level, Record, RecordKind, SpanData};

/// The input was not a valid filter.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid filter directive {directive:?}: {reason}")]
pub struct ParseFilterError {
    directive: String,
    reason: String,
}

/// How much a directive lets through: 0 is `off`, 5 is `trace`.
type Verbosity = u8;

const TRACE: Verbosity = 5;

fn verbosity(level: Level) -> Verbosity {
    match level {
        Level::Error => 1,
        Level::Warn => 2,
        Level::Info => 3,
        Level::Debug => 4,
        Level::Trace => TRACE,
    }
}

fn parse_level(text: &str) -> Option<Verbosity> {
    if let Ok(number) = text.parse::<Verbosity>() {
        return (number <= TRACE).then_some(number);
    }
    ["off", "error", "warn", "info", "debug", "trace"]
        .iter()
        .position(|name| text.eq_ignore_ascii_case(name))
        .map(|index| index as Verbosity)
}

#[derive(Debug, Clone)]
enum ValueMatch {
    Bool(bool),
    U64(u64),
    I64(i64),
    F64(f64),
    Pattern(Box<Pattern>),
}

impl ValueMatch {
    fn parse(text: &str) -> Result<Self, String> {
        if let Ok(value) = text.parse() {
            Ok(Self::Bool(value))
        } else if let Ok(value) = text.parse() {
            Ok(Self::U64(value))
        } else if let Ok(value) = text.parse() {
            Ok(Self::I64(value))
        } else if let Ok(value) = text.parse() {
            Ok(Self::F64(value))
        } else {
            Pattern::new(text)
                .map(|p| Self::Pattern(Box::new(p)))
                .map_err(|e| e.to_string())
        }
    }

    fn matches(&self, value: &FieldValue) -> bool {
        match (self, value) {
            (Self::Bool(e), FieldValue::Bool(v)) => e == v,
            (Self::U64(e), FieldValue::U64(v)) => e == v,
            (Self::U64(e), FieldValue::I64(v)) => u64::try_from(*v) == Ok(*e),
            (Self::I64(e), FieldValue::I64(v)) => e == v,
            (Self::F64(e), FieldValue::F64(v)) => {
                (e.is_nan() && v.is_nan()) || (v - e).abs() < f64::EPSILON
            }
            (Self::Pattern(p), FieldValue::Str(v) | FieldValue::Debug(v)) => p.matches(v),
            (Self::Pattern(p), FieldValue::Error { message, .. }) => p.matches(message),
            (Self::Pattern(p), FieldValue::I128(v)) => p.matches(&v.to_string()),
            (Self::Pattern(p), FieldValue::U128(v)) => p.matches(&v.to_string()),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
struct Directive {
    /// As written, for messages.
    text: String,
    target: Option<String>,
    span: Option<String>,
    fields: Vec<(String, Option<ValueMatch>)>,
    /// The field list as written, to recognise repeated directives.
    field_text: String,
    level: Verbosity,
}

impl Directive {
    fn parse(text: &str) -> Result<Self, String> {
        let mut directive = Self {
            text: text.to_owned(),
            target: None,
            span: None,
            fields: Vec::new(),
            field_text: String::new(),
            level: TRACE,
        };
        let level = |text: &str| match text {
            "" => Ok(TRACE),
            _ => parse_level(text).ok_or_else(|| format!("unknown level {text:?}")),
        };

        let bracketed = if let Some(rest) = text.strip_prefix('[') {
            rest
        } else {
            if !text.starts_with(|c: char| c.is_alphanumeric() || "-:_".contains(c)) {
                return Err("unexpected character".into());
            }
            let Some(end) = text.find(['=', '[']) else {
                match parse_level(text) {
                    Some(level) => directive.level = level,
                    None => directive.target = Some(text.to_owned()),
                }
                return Ok(directive);
            };
            directive.target = Some(text[..end].to_owned());
            if let Some(value) = text[end..].strip_prefix('=') {
                directive.level = level(value)?;
                return Ok(directive);
            }
            &text[end + 1..]
        };

        let end = bracketed.find([']', '{']).ok_or("missing `]`")?;
        let name = &bracketed[..end];
        let rest = if bracketed[end..].starts_with(']') {
            directive.span = Some(name.to_owned());
            &bracketed[end + 1..]
        } else {
            directive.span = (!name.is_empty()).then(|| name.to_owned());
            let (fields, rest) = bracketed[end + 1..].split_once('}').ok_or("missing `}`")?;
            directive.field_text = fields.to_owned();
            for field in fields.split(',') {
                if field.is_empty() {
                    return Err("empty field".into());
                }
                let mut parts = field.split('=');
                let name = parts.next().unwrap_or_default().to_owned();
                let value = parts.next().map(ValueMatch::parse).transpose()?;
                directive.fields.push((name, value));
            }
            rest.strip_prefix(']').ok_or("missing `]`")?
        };
        match rest.strip_prefix('=') {
            Some(value) => directive.level = level(value)?,
            None if rest.is_empty() => {}
            None => return Err("expected `=` after `]`".into()),
        }
        Ok(directive)
    }

    /// Applies by target alone, without looking inside spans.
    fn is_static(&self) -> bool {
        self.span.is_none() && self.fields.iter().all(|(_, value)| value.is_none())
    }

    /// Applies to the spans it matches.
    fn is_dynamic(&self) -> bool {
        self.span.is_some() || !self.fields.is_empty()
    }

    fn matches_target(&self, target: &str) -> bool {
        self.target.as_deref().is_none_or(|t| target.starts_with(t))
    }

    fn matches_span(&self, span: &SpanData) -> bool {
        self.matches_target(&span.target)
            && self.span.as_ref().is_none_or(|name| *name == span.name)
            && self
                .fields
                .iter()
                .all(|(name, expected)| match (expected, span.fields.get(name)) {
                    (Some(expected), Some(value)) => expected.matches(value),
                    (Some(_), None) => false,
                    (None, value) => value.is_some() || span.unrecorded.contains(name),
                })
    }

    fn same_selector(&self, other: &Self) -> bool {
        self.target == other.target
            && self.span == other.span
            && self.field_text == other.field_text
    }
}

/// Split on commas, except those inside `[...]`.
fn split(filter: &str) -> impl Iterator<Item = &str> {
    let mut depth = 0u32;
    filter
        .split(move |c| {
            match c {
                '[' => depth += 1,
                ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
            c == ',' && depth == 0
        })
        .map(str::trim)
        .filter(|part| !part.is_empty())
}

/// A parsed filter. See the [module documentation](self).
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// Most specific first.
    directives: Vec<Directive>,
}

impl FromStr for Filter {
    type Err = ParseFilterError;

    fn from_str(filter: &str) -> Result<Self, Self::Err> {
        let mut directives: Vec<Directive> = Vec::new();
        for text in split(filter) {
            let directive = Directive::parse(text).map_err(|reason| ParseFilterError {
                directive: text.to_owned(),
                reason,
            })?;
            // The last of repeated directives wins.
            directives.retain(|d| !d.same_selector(&directive));
            directives.push(directive);
        }
        directives.sort_by(|a, b| {
            let key = |d: &Directive| {
                Reverse((
                    d.target.as_ref().map(String::len),
                    d.fields.len(),
                    d.target.clone(),
                    d.fields.iter().map(|(n, _)| n.clone()).collect::<Vec<_>>(),
                ))
            };
            key(a).cmp(&key(b))
        });
        Ok(Self { directives })
    }
}

impl Filter {
    /// Whether the record should be shown.
    pub fn allows(&self, record: &Record) -> bool {
        if self.directives.is_empty() {
            return true;
        }
        let wanted = verbosity(record.level);
        let in_span = record.spans.iter().any(|span| {
            self.directives
                .iter()
                .any(|d| d.is_dynamic() && d.level >= wanted && d.matches_span(span))
        });
        in_span || self.allows_statically(record, wanted)
    }

    fn allows_statically(&self, record: &Record, wanted: Verbosity) -> bool {
        let has_field = |name: &String| match (record.kind, record.spans.last()) {
            (RecordKind::Event, _) | (_, None) => record.fields.get(name).is_some(),
            (_, Some(span)) => span.fields.get(name).is_some() || span.unrecorded.contains(name),
        };
        self.directives
            .iter()
            .find(|d| {
                d.is_static()
                    && d.matches_target(&record.target)
                    && d.fields.iter().all(|(name, _)| has_field(name))
            })
            .is_some_and(|d| d.level >= wanted)
    }

    /// A directive here which asks for more than `capture` keeps, if one clearly does.
    pub fn exceeding(&self, capture: &Filter) -> Option<&str> {
        if capture.directives.is_empty() {
            return None;
        }
        let most = capture
            .directives
            .iter()
            .map(|d| d.level)
            .max()
            .unwrap_or(0);
        let spans_involved = capture.directives.iter().any(|d| !d.is_static());
        self.directives
            .iter()
            .find(|wanted| {
                let captured = if spans_involved || !wanted.is_static() {
                    most
                } else {
                    let target = wanted.target.as_deref().unwrap_or("");
                    capture
                        .directives
                        .iter()
                        .find(|d| d.fields.is_empty() && d.matches_target(target))
                        .map_or(0, |d| d.level)
                };
                wanted.level > captured
            })
            .map(|d| d.text.as_str())
    }
}
