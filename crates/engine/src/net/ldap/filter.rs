/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::str;

use super::ber::{OCTET_STRING, SEQUENCE, Writer};

const MAX_FILTER_DEPTH: u8 = 32;

const AND: u8 = 0xA0;
const OR: u8 = 0xA1;
const NOT: u8 = 0xA2;
const EQUALITY: u8 = 0xA3;
const SUBSTRINGS: u8 = 0xA4;
const GREATER_OR_EQUAL: u8 = 0xA5;
const LESS_OR_EQUAL: u8 = 0xA6;
const PRESENT: u8 = 0x87;
const APPROX: u8 = 0xA8;
const EXTENSIBLE: u8 = 0xA9;
const SUB_INITIAL: u8 = 0x80;
const SUB_ANY: u8 = 0x81;
const SUB_FINAL: u8 = 0x82;
const RULE_ID: u8 = 0x81;
const RULE_TYPE: u8 = 0x82;
const RULE_VALUE: u8 = 0x83;
const RULE_DN: u8 = 0x84;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Filter {
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
    Equal(Assertion),
    Approx(Assertion),
    GreaterOrEqual(Assertion),
    LessOrEqual(Assertion),
    Present(Box<str>),
    Substrings {
        attr: Box<str>,
        initial: Option<Vec<u8>>,
        any: Vec<Vec<u8>>,
        last: Option<Vec<u8>>,
    },
    Extensible {
        attr: Option<Box<str>>,
        rule: Option<Box<str>>,
        dn: bool,
        value: Vec<u8>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assertion {
    pub attr: Box<str>,
    pub value: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid LDAP filter at byte {offset}: {reason}")]
pub struct FilterError {
    pub offset: usize,
    pub reason: &'static str,
}

impl Filter {
    pub fn parse(text: &str) -> Result<Filter, FilterError> {
        let mut parser = Parser {
            input: text.as_bytes(),
            rest: text.as_bytes(),
            depth: 0,
        };
        let filter = parser.filter()?;
        if parser.rest.is_empty() {
            Ok(filter)
        } else {
            Err(parser.error("text after the filter"))
        }
    }

    pub fn encode(&self, w: &mut Writer) {
        match self {
            Filter::And(list) => w.nest(AND, |w| list.iter().for_each(|f| f.encode(w))),
            Filter::Or(list) => w.nest(OR, |w| list.iter().for_each(|f| f.encode(w))),
            Filter::Not(inner) => w.nest(NOT, |w| inner.encode(w)),
            Filter::Equal(a) => a.encode(w, EQUALITY),
            Filter::Approx(a) => a.encode(w, APPROX),
            Filter::GreaterOrEqual(a) => a.encode(w, GREATER_OR_EQUAL),
            Filter::LessOrEqual(a) => a.encode(w, LESS_OR_EQUAL),
            Filter::Present(attr) => w.octets(PRESENT, attr.as_bytes()),
            Filter::Substrings {
                attr,
                initial,
                any,
                last,
            } => w.nest(SUBSTRINGS, |w| {
                w.octets(OCTET_STRING, attr.as_bytes());
                w.nest(SEQUENCE, |w| {
                    if let Some(initial) = initial {
                        w.octets(SUB_INITIAL, initial);
                    }
                    for part in any {
                        w.octets(SUB_ANY, part);
                    }
                    if let Some(last) = last {
                        w.octets(SUB_FINAL, last);
                    }
                });
            }),
            Filter::Extensible {
                attr,
                rule,
                dn,
                value,
            } => w.nest(EXTENSIBLE, |w| {
                if let Some(rule) = rule {
                    w.octets(RULE_ID, rule.as_bytes());
                }
                if let Some(attr) = attr {
                    w.octets(RULE_TYPE, attr.as_bytes());
                }
                w.octets(RULE_VALUE, value);
                if *dn {
                    w.boolean(RULE_DN, true);
                }
            }),
        }
    }
}

impl Assertion {
    fn encode(&self, w: &mut Writer, tag: u8) {
        w.nest(tag, |w| {
            w.octets(OCTET_STRING, self.attr.as_bytes());
            w.octets(OCTET_STRING, &self.value);
        });
    }
}

struct Parser<'a> {
    input: &'a [u8],
    rest: &'a [u8],
    depth: u8,
}

impl<'a> Parser<'a> {
    #[cold]
    fn error(&self, reason: &'static str) -> FilterError {
        FilterError {
            offset: self.input.len() - self.rest.len(),
            reason,
        }
    }

    fn eat(&mut self, byte: u8) -> Result<(), FilterError> {
        match self.rest.split_first() {
            Some((&b, rest)) if b == byte => {
                self.rest = rest;
                Ok(())
            }
            _ => Err(self.error(match byte {
                b'(' => "expected '('",
                _ => "expected ')'",
            })),
        }
    }

    fn filter(&mut self) -> Result<Filter, FilterError> {
        if self.depth >= MAX_FILTER_DEPTH {
            return Err(self.error("filter nested too deeply"));
        }
        self.depth += 1;
        self.eat(b'(')?;
        let filter = match self.rest.split_first() {
            Some((b'&', rest)) => {
                self.rest = rest;
                Filter::And(self.list()?)
            }
            Some((b'|', rest)) => {
                self.rest = rest;
                Filter::Or(self.list()?)
            }
            Some((b'!', rest)) => {
                self.rest = rest;
                Filter::Not(Box::new(self.filter()?))
            }
            _ => {
                let filter = self.item()?;
                self.depth -= 1;
                return Ok(filter);
            }
        };
        self.eat(b')')?;
        self.depth -= 1;
        Ok(filter)
    }

    fn list(&mut self) -> Result<Vec<Filter>, FilterError> {
        let mut list = Vec::new();
        while self.rest.first() == Some(&b'(') {
            list.push(self.filter()?);
        }
        if list.is_empty() {
            return Err(self.error("empty filter list"));
        }
        Ok(list)
    }

    fn item(&mut self) -> Result<Filter, FilterError> {
        let mut halves = self.rest.splitn(2, |&b| b == b')');
        let (Some(item), Some(after)) = (halves.next(), halves.next()) else {
            return Err(self.error("expected ')'"));
        };
        let mut sides = item.splitn(2, |&b| b == b'=');
        let (Some(lhs), Some(rhs)) = (sides.next(), sides.next()) else {
            return Err(self.error("expected '='"));
        };
        let filter = match lhs.split_last() {
            Some((b'~', attr)) => Filter::Approx(self.assertion(attr, rhs)?),
            Some((b'>', attr)) => Filter::GreaterOrEqual(self.assertion(attr, rhs)?),
            Some((b'<', attr)) => Filter::LessOrEqual(self.assertion(attr, rhs)?),
            Some((b':', head)) => self.extensible(head, rhs)?,
            _ if rhs == b"*" => Filter::Present(self.attr(lhs)?),
            _ if memchr::memchr(b'*', rhs).is_some() => self.substrings(lhs, rhs)?,
            _ => Filter::Equal(self.assertion(lhs, rhs)?),
        };
        self.rest = after;
        Ok(filter)
    }

    fn assertion(&self, attr: &[u8], value: &[u8]) -> Result<Assertion, FilterError> {
        Ok(Assertion {
            attr: self.attr(attr)?,
            value: self.value(value)?,
        })
    }

    fn substrings(&self, attr: &[u8], value: &[u8]) -> Result<Filter, FilterError> {
        let attr = self.attr(attr)?;
        let mut parts = value.split(|&b| b == b'*');
        let initial = parts.next().unwrap_or_default();
        let initial = (!initial.is_empty())
            .then(|| self.value(initial))
            .transpose()?;
        let mut any = Vec::new();
        let mut last = None;
        let mut pending = parts.next();
        while let Some(part) = pending {
            pending = parts.next();
            if pending.is_none() {
                if !part.is_empty() {
                    last = Some(self.value(part)?);
                }
            } else if !part.is_empty() {
                any.push(self.value(part)?);
            }
        }
        if initial.is_none() && any.is_empty() && last.is_none() {
            return Err(self.error("substring filter without a substring"));
        }
        Ok(Filter::Substrings {
            attr,
            initial,
            any,
            last,
        })
    }

    fn extensible(&self, head: &[u8], value: &[u8]) -> Result<Filter, FilterError> {
        let mut parts = head.split(|&b| b == b':');
        let attr = match parts.next() {
            Some([]) | None => None,
            Some(attr) => Some(self.attr(attr)?),
        };
        let mut dn = false;
        let mut rule = None;
        for part in parts {
            if rule.is_some() {
                return Err(self.error("text after the matching rule"));
            }
            if !dn && part.eq_ignore_ascii_case(b"dn") {
                dn = true;
            } else {
                rule = Some(self.attr(part)?);
            }
        }
        if attr.is_none() && rule.is_none() {
            return Err(self.error("extensible match needs an attribute or a matching rule"));
        }
        Ok(Filter::Extensible {
            attr,
            rule,
            dn,
            value: self.value(value)?,
        })
    }

    fn attr(&self, attr: &[u8]) -> Result<Box<str>, FilterError> {
        let valid = attr.first().is_some_and(u8::is_ascii_alphanumeric)
            && attr
                .iter()
                .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b';'));
        if !valid {
            return Err(self.error("invalid attribute description"));
        }
        str::from_utf8(attr)
            .map(Box::from)
            .map_err(|_| self.error("invalid attribute description"))
    }

    fn value(&self, value: &[u8]) -> Result<Vec<u8>, FilterError> {
        if memchr::memchr2(0, b'*', value).is_some() {
            return Err(self.error("unescaped NUL or '*' in assertion value"));
        }
        let mut out = Vec::with_capacity(value.len());
        let mut rest = value;
        while let Some(pos) = memchr::memchr2(b'\\', b'(', rest) {
            let (plain, tail) = rest.split_at(pos);
            out.extend_from_slice(plain);
            let [b'\\', high, low, after @ ..] = tail else {
                return Err(self.error("invalid escape or unescaped '('"));
            };
            let (Some(high), Some(low)) = (hex(*high), hex(*low)) else {
                return Err(self.error("invalid escape"));
            };
            out.push((high << 4) | low);
            rest = after;
        }
        out.extend_from_slice(rest);
        Ok(out)
    }
}

fn hex(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        b'A'..=b'F' => Some(digit - b'A' + 10),
        _ => None,
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/ldap/filter/tests.rs"]
mod tests;
