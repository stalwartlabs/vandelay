/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::{fmt, mem};

use crate::flow::table::{ColumnFilter, ColumnSpec};

const KIB: u64 = 1 << 10;
const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;
const TIB: u64 = 1 << 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Selected,
    Disabled,
    Empty,
    Conflict,
}

impl Flag {
    const fn bit(self) -> u8 {
        1 << self as u8
    }

    fn parse(name: &str) -> Option<Flag> {
        hashify::map_ignore_case!(
            name.as_bytes(),
            Flag,
            "selected" => Flag::Selected,
            "disabled" => Flag::Disabled,
            "empty" => Flag::Empty,
            "conflict" => Flag::Conflict
        )
        .copied()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flags(u8);

impl Flags {
    pub const NONE: Flags = Flags(0);
    pub const ALL: Flags = Flags(
        Flag::Selected.bit() | Flag::Disabled.bit() | Flag::Empty.bit() | Flag::Conflict.bit(),
    );

    #[must_use]
    pub const fn with(self, flag: Flag, set: bool) -> Flags {
        if set {
            Flags(self.0 | flag.bit())
        } else {
            self
        }
    }

    pub const fn has(self, flag: Flag) -> bool {
        self.0 & flag.bit() != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cell<'a> {
    Text(&'a str),
    Code(&'a str),
    Number(u64),
    Absent,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub struct FilterError {
    pub term: Box<str>,
    pub reason: FilterRefusal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterRefusal {
    Unterminated,
    Empty,
    UnknownColumn,
    UnknownFlag,
    NotFilterable,
    NotNumeric,
    Numeric,
    BadNumber,
}

impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let reason = match self.reason {
            FilterRefusal::Unterminated => "a quote is not closed",
            FilterRefusal::Empty => "the term is empty",
            FilterRefusal::UnknownColumn => "this table has no such column",
            FilterRefusal::UnknownFlag => "this table has no such is: flag",
            FilterRefusal::NotFilterable => "this column cannot be filtered",
            FilterRefusal::NotNumeric => "only size and count columns compare with an operator",
            FilterRefusal::Numeric => "a size or count column needs an operator and a number",
            FilterRefusal::BadNumber => "not a number, or a unit this column does not take",
        };
        write!(f, "filter term `{}`: {reason}", self.term)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
}

impl Op {
    fn split(text: &str) -> Option<(&str, Op, &str)> {
        let rest = text.trim_start_matches(|c| !matches!(c, '<' | '>' | '='));
        let left = text.strip_suffix(rest)?;
        let (op, right) = if let Some(right) = rest.strip_prefix("<=") {
            (Op::Le, right)
        } else if let Some(right) = rest.strip_prefix(">=") {
            (Op::Ge, right)
        } else if let Some(right) = rest.strip_prefix('<') {
            (Op::Lt, right)
        } else if let Some(right) = rest.strip_prefix('>') {
            (Op::Gt, right)
        } else {
            (Op::Eq, rest.strip_prefix('=')?)
        };
        Some((left, op, right))
    }

    const fn holds(self, cell: u64, value: u64) -> bool {
        match self {
            Op::Lt => cell < value,
            Op::Le => cell <= value,
            Op::Gt => cell > value,
            Op::Ge => cell >= value,
            Op::Eq => cell == value,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Test {
    Word(Box<str>),
    Text { column: usize, needle: Box<str> },
    Code { column: usize, code: Box<str> },
    Compare { column: usize, op: Op, value: u64 },
    Flag(Flag),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Term {
    negated: bool,
    test: Test,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    terms: Vec<Term>,
}

#[derive(Default)]
struct Token {
    text: String,
    quoted: bool,
}

#[derive(Clone, Copy)]
enum Measure {
    Count,
    Size,
}

impl Filter {
    pub fn parse(text: &str, columns: &[ColumnSpec], flags: Flags) -> Result<Filter, FilterError> {
        let tokens = tokens(text)?;
        let mut terms = Vec::with_capacity(tokens.len());
        let mut tokens = tokens.into_iter().peekable();
        while let Some(token) = tokens.next() {
            let (negated, body) = match token.text.strip_prefix('-') {
                Some(body) => (true, body),
                None => (false, token.text.as_str()),
            };
            let refuse = |reason| FilterError {
                term: token.text.as_str().into(),
                reason,
            };
            if body.is_empty() {
                return Err(refuse(FilterRefusal::Empty));
            }
            let test = if token.quoted && !body.contains(':') {
                Test::Word(body.to_lowercase().into_boxed_str())
            } else if let Some((name, value)) = body
                .split_once(':')
                .filter(|(name, _)| !name.contains(['<', '>', '=']))
            {
                if name.eq_ignore_ascii_case("is") {
                    let flag = Flag::parse(value)
                        .filter(|flag| flags.has(*flag))
                        .ok_or_else(|| refuse(FilterRefusal::UnknownFlag))?;
                    Test::Flag(flag)
                } else {
                    let (column, spec) = column(columns, name)
                        .ok_or_else(|| refuse(FilterRefusal::UnknownColumn))?;
                    match spec.filter {
                        ColumnFilter::Text => Test::Text {
                            column,
                            needle: value.to_lowercase().into_boxed_str(),
                        },
                        ColumnFilter::Code => Test::Code {
                            column,
                            code: value.into(),
                        },
                        ColumnFilter::Count | ColumnFilter::Size => {
                            return Err(refuse(FilterRefusal::Numeric));
                        }
                        ColumnFilter::None => return Err(refuse(FilterRefusal::NotFilterable)),
                    }
                }
            } else {
                let mut text = body.to_owned();
                let mut op_token = None;
                if Op::split(&text).is_none()
                    && column(columns, &text).is_some_and(|(_, spec)| {
                        matches!(spec.filter, ColumnFilter::Count | ColumnFilter::Size)
                    })
                {
                    match tokens.next_if(|next| next.text.starts_with(['<', '>', '='])) {
                        Some(next) => {
                            text.push_str(&next.text);
                            op_token = Some(next.text);
                        }
                        None => return Err(refuse(FilterRefusal::Numeric)),
                    }
                }
                match Op::split(&text) {
                    Some((name, op, inline)) => {
                        let refuse_span = |number: Option<&str>, unit: Option<&str>| FilterError {
                            term: span(&token.text, [op_token.as_deref(), number, unit]),
                            reason: FilterRefusal::BadNumber,
                        };
                        let (column, spec) = column(columns, name)
                            .ok_or_else(|| refuse(FilterRefusal::UnknownColumn))?;
                        let measure = match spec.filter {
                            ColumnFilter::Size => Measure::Size,
                            ColumnFilter::Count => Measure::Count,
                            ColumnFilter::None => {
                                return Err(refuse(FilterRefusal::NotFilterable));
                            }
                            ColumnFilter::Text | ColumnFilter::Code => {
                                return Err(refuse(FilterRefusal::NotNumeric));
                            }
                        };
                        let joined = match inline.is_empty() {
                            true => {
                                Some(tokens.next().ok_or_else(|| refuse_span(None, None))?.text)
                            }
                            false => None,
                        };
                        let number = joined.as_deref().unwrap_or(inline);
                        let unit = number
                            .bytes()
                            .all(|b| b.is_ascii_digit())
                            .then(|| tokens.next_if(|next| unit_like(&next.text)))
                            .flatten()
                            .map(|unit| unit.text);
                        let value = measure
                            .amount(number, unit.as_deref())
                            .ok_or_else(|| refuse_span(joined.as_deref(), unit.as_deref()))?;
                        Test::Compare { column, op, value }
                    }
                    None => Test::Word(text.to_lowercase().into_boxed_str()),
                }
            };
            terms.push(Term { negated, test });
        }
        Ok(Filter { terms })
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn matches(&self, cells: &[Cell<'_>], flags: Flags) -> bool {
        self.terms
            .iter()
            .all(|term| term.test.matches(cells, flags) != term.negated)
    }
}

impl Test {
    fn matches(&self, cells: &[Cell<'_>], flags: Flags) -> bool {
        match self {
            Test::Word(needle) => cells
                .iter()
                .any(|cell| matches!(cell, Cell::Text(text) if contains(text, needle))),
            Test::Text { column, needle } => {
                matches!(cells.get(*column), Some(Cell::Text(text)) if contains(text, needle))
            }
            Test::Code { column, code } => {
                matches!(cells.get(*column), Some(Cell::Code(cell)) if cell.eq_ignore_ascii_case(code))
            }
            Test::Compare { column, op, value } => {
                matches!(cells.get(*column), Some(Cell::Number(cell)) if op.holds(*cell, *value))
            }
            Test::Flag(flag) => flags.has(*flag),
        }
    }
}

fn tokens(text: &str) -> Result<Vec<Token>, FilterError> {
    let mut tokens = Vec::new();
    let mut current = Token::default();
    let mut open = false;
    for c in text.chars() {
        match c {
            '"' => {
                open = !open;
                current.quoted = true;
            }
            c if c.is_whitespace() && !open => {
                if !current.text.is_empty() || current.quoted {
                    tokens.push(mem::take(&mut current));
                }
            }
            c => current.text.push(c),
        }
    }
    if open {
        return Err(FilterError {
            term: current.text.into_boxed_str(),
            reason: FilterRefusal::Unterminated,
        });
    }
    if !current.text.is_empty() || current.quoted {
        tokens.push(current);
    }
    Ok(tokens)
}

fn column<'a>(columns: &'a [ColumnSpec], name: &str) -> Option<(usize, &'a ColumnSpec)> {
    columns
        .iter()
        .enumerate()
        .find(|(_, spec)| spec.name.eq_ignore_ascii_case(name))
}

fn unit(text: &str) -> Option<u64> {
    hashify::map_ignore_case!(
        text.as_bytes(),
        u64,
        "KB" => KIB,
        "MB" => MIB,
        "GB" => GIB,
        "TB" => TIB
    )
    .copied()
}

fn unit_like(text: &str) -> bool {
    matches!(text.as_bytes(), [letter, b'b' | b'B'] if letter.is_ascii_alphabetic())
}

impl Measure {
    fn amount(self, number: &str, unit_token: Option<&str>) -> Option<u64> {
        let suffix = number.trim_start_matches(|c: char| c.is_ascii_digit());
        let digits = number.strip_suffix(suffix)?;
        let value = digits.parse::<u64>().ok()?;
        let multiplier = match (suffix, unit_token) {
            ("", None) => 1,
            ("", Some(unit_text)) | (unit_text, None) if matches!(self, Measure::Size) => {
                unit(unit_text)?
            }
            _ => return None,
        };
        value.checked_mul(multiplier)
    }
}

fn span(first: &str, rest: [Option<&str>; 3]) -> Box<str> {
    let mut term = first.to_owned();
    for part in rest.into_iter().flatten() {
        term.push(' ');
        term.push_str(part);
    }
    term.into_boxed_str()
}

fn contains(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() {
        haystack
            .as_bytes()
            .windows(needle.len())
            .any(|window| window.eq_ignore_ascii_case(needle.as_bytes()))
    } else {
        haystack.to_lowercase().contains(needle)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/state/page/filter/tests.rs"]
mod tests;
