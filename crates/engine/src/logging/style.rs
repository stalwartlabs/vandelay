/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Display};

use super::Grouped;

const RESET: &str = "\x1b[0m";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Styled {
    #[default]
    Plain,
    Ansi,
}

impl Styled {
    pub fn paint<T: Display>(self, tone: Tone, value: T) -> Paint<T> {
        Paint {
            styled: self,
            tone,
            value,
        }
    }

    pub fn severity(self, severity: Severity) -> Paint<&'static str> {
        self.paint(severity.tone(), severity.prefix())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Console {
    pub out: Styled,
    pub err: Styled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Error,
    Warning,
    Note,
    Heading,
    Title,
    Dim,
    Good,
    Bad,
}

impl Tone {
    const fn sgr(self) -> &'static str {
        match self {
            Tone::Error => "\x1b[1;31m",
            Tone::Warning => "\x1b[1;33m",
            Tone::Note => "\x1b[1;36m",
            Tone::Heading => "\x1b[1m",
            Tone::Title => "\x1b[1;38;2;219;45;84m",
            Tone::Dim => "\x1b[2m",
            Tone::Good => "\x1b[32m",
            Tone::Bad => "\x1b[31m",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
    Note,
}

impl Severity {
    const fn prefix(self) -> &'static str {
        match self {
            Severity::Error => "error:",
            Severity::Warning => "warning:",
            Severity::Note => "note:",
        }
    }

    const fn tone(self) -> Tone {
        match self {
            Severity::Error => Tone::Error,
            Severity::Warning => Tone::Warning,
            Severity::Note => Tone::Note,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Initial<'a> {
    Upper(&'a str),
    Lower(&'a str),
}

impl Display for Initial<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (text, upper) = match *self {
            Initial::Upper(text) => (text, true),
            Initial::Lower(text) => (text, false),
        };
        let mut chars = text.chars();
        let Some(first) = chars.next() else {
            return Ok(());
        };
        let first = if upper {
            first.to_ascii_uppercase()
        } else {
            first.to_ascii_lowercase()
        };
        write!(f, "{first}{}", chars.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Counted {
    n: u64,
    one: &'static str,
    many: &'static str,
}

impl Counted {
    pub const fn new(n: u64, one: &'static str, many: &'static str) -> Counted {
        Counted { n, one, many }
    }
}

impl Display for Counted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let unit = if self.n == 1 { self.one } else { self.many };
        write!(f, "{} {unit}", Grouped(self.n))
    }
}

pub struct Paint<T> {
    styled: Styled,
    tone: Tone,
    value: T,
}

impl<T: Display> Display for Paint<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.styled {
            Styled::Plain => self.value.fmt(f),
            Styled::Ansi => {
                f.write_str(self.tone.sgr())?;
                self.value.fmt(f)?;
                f.write_str(RESET)
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/logging/style/tests.rs"]
mod tests;
