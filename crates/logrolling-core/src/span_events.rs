//! Selection of span lifecycle records.

use std::fmt;
use std::ops::{BitOr, BitXor};
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::record::RecordKind;

/// A set of span lifecycle record kinds. Empty by default.
///
/// Written as `none`, `all`, or a comma separated list such as `new,close`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct SpanEvents(u8);

const NAMES: [(&str, SpanEvents); 4] = [
    ("new", SpanEvents::NEW),
    ("enter", SpanEvents::ENTER),
    ("exit", SpanEvents::EXIT),
    ("close", SpanEvents::CLOSE),
];

impl SpanEvents {
    pub const NONE: Self = Self(0);
    pub const NEW: Self = Self(1);
    pub const ENTER: Self = Self(2);
    pub const EXIT: Self = Self(4);
    pub const CLOSE: Self = Self(8);
    pub const ALL: Self = Self(15);

    /// Whether every kind in `other` is also in `self`.
    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// Whether a record of this kind is selected. Events are always selected.
    pub fn allows(self, kind: RecordKind) -> bool {
        self.contains(match kind {
            RecordKind::Event => Self::NONE,
            RecordKind::SpanNew => Self::NEW,
            RecordKind::SpanEnter => Self::ENTER,
            RecordKind::SpanExit { .. } => Self::EXIT,
            RecordKind::SpanClose { .. } => Self::CLOSE,
        })
    }
}

impl BitOr for SpanEvents {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The kinds in exactly one of the two sets, which toggles `other`.
impl BitXor for SpanEvents {
    type Output = Self;

    fn bitxor(self, other: Self) -> Self {
        Self(self.0 ^ other.0)
    }
}

/// The input was not a valid [`SpanEvents`] selection.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unknown span event {0:?}: expected `none`, `all`, or a list of new, enter, exit, close")]
pub struct ParseSpanEventsError(String);

impl FromStr for SpanEvents {
    type Err = ParseSpanEventsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "none" => return Ok(Self::NONE),
            "all" => return Ok(Self::ALL),
            _ => {}
        }
        s.split(',').try_fold(Self::NONE, |set, part| {
            let part = part.trim();
            NAMES
                .iter()
                .find(|(name, _)| *name == part)
                .map(|(_, kind)| set | *kind)
                .ok_or_else(|| ParseSpanEventsError(part.to_owned()))
        })
    }
}

impl fmt::Display for SpanEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NONE => f.write_str("none"),
            Self::ALL => f.write_str("all"),
            set => {
                let names: Vec<_> = NAMES
                    .iter()
                    .filter(|(_, kind)| set.contains(*kind))
                    .map(|(name, _)| *name)
                    .collect();
                f.write_str(&names.join(","))
            }
        }
    }
}

impl fmt::Debug for SpanEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SpanEvents({self})")
    }
}

impl Serialize for SpanEvents {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SpanEvents {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}
