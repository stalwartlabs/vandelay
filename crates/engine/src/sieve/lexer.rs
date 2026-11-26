/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::ops::Range;

use memchr::{memchr, memchr_iter, memchr2, memmem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Identifier,
    Tag,
    Number,
    Quoted,
    Text,
    Special(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: Kind,
    pub span: Range<usize>,
    pub line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LexError {
    pub line: u32,
}

const TEXT: &[u8] = b"text:";

impl Token {
    pub fn is_string(&self) -> bool {
        matches!(self.kind, Kind::Quoted | Kind::Text)
    }

    pub fn raw<'s>(&self, src: &'s [u8]) -> &'s [u8] {
        src.get(self.span.clone()).unwrap_or_default()
    }

    pub fn name<'s>(&self, src: &'s [u8]) -> &'s [u8] {
        let raw = self.raw(src);
        match self.kind {
            Kind::Tag => raw.strip_prefix(b":").unwrap_or(raw),
            _ => raw,
        }
    }

    pub fn value<'s>(&self, src: &'s [u8]) -> Cow<'s, [u8]> {
        let raw = self.raw(src);
        match self.kind {
            Kind::Quoted => Token::unquote(raw),
            Kind::Text => Cow::Owned(Token::untext(raw)),
            _ => Cow::Borrowed(raw),
        }
    }

    pub fn quote(value: &[u8], out: &mut Vec<u8>) {
        out.reserve(value.len() + 2);
        out.push(b'"');
        for &b in value {
            if matches!(b, b'"' | b'\\') {
                out.push(b'\\');
            }
            out.push(b);
        }
        out.push(b'"');
    }

    fn unquote(raw: &[u8]) -> Cow<'_, [u8]> {
        let inner = raw
            .strip_prefix(b"\"")
            .and_then(|r| r.strip_suffix(b"\""))
            .unwrap_or(raw);
        if memchr(b'\\', inner).is_none() {
            return Cow::Borrowed(inner);
        }
        let mut out = Vec::with_capacity(inner.len());
        let mut bytes = inner.iter();
        while let Some(&b) = bytes.next() {
            match b {
                b'\\' => out.extend(bytes.next()),
                b => out.push(b),
            }
        }
        Cow::Owned(out)
    }

    fn untext(raw: &[u8]) -> Vec<u8> {
        let body = memchr(b'\n', raw)
            .and_then(|n| raw.get(n + 1..))
            .unwrap_or_default();
        let body = body
            .strip_suffix(b".\r\n")
            .or_else(|| body.strip_suffix(b".\n"))
            .unwrap_or(body);
        let mut out = Vec::with_capacity(body.len());
        for line in body.split_inclusive(|b| *b == b'\n') {
            out.extend_from_slice(match line.strip_prefix(b".") {
                Some(unstuffed) if unstuffed.starts_with(b".") => unstuffed,
                _ => line,
            });
        }
        out
    }
}

pub fn tokenize(bytes: &[u8]) -> Result<Vec<Token>, LexError> {
    Lexer {
        bytes,
        pos: 0,
        line: 1,
    }
    .tokens()
}

struct Lexer<'b> {
    bytes: &'b [u8],
    pos: usize,
    line: u32,
}

impl<'b> Lexer<'b> {
    fn tokens(mut self) -> Result<Vec<Token>, LexError> {
        let mut tokens = Vec::new();
        while let Some(&b) = self.bytes.get(self.pos) {
            let start = self.pos;
            let line = self.line;
            let kind = match b {
                b'\n' => {
                    self.line += 1;
                    self.pos += 1;
                    continue;
                }
                b' ' | b'\t' | b'\r' => {
                    self.pos += 1;
                    continue;
                }
                b'#' => {
                    self.skip_to(memchr(b'\n', self.rest()));
                    continue;
                }
                b'/' if self.bytes.get(self.pos + 1) == Some(&b'*') => {
                    let body = self.bytes.get(self.pos + 2..).unwrap_or_default();
                    let Some(end) = memmem::find(body, b"*/") else {
                        return Err(LexError { line });
                    };
                    self.line += Lexer::count_lines(body.get(..end).unwrap_or_default());
                    self.pos += end + 4;
                    continue;
                }
                b'"' => {
                    self.pos += 1;
                    self.skip_quoted().ok_or(LexError { line })?;
                    Kind::Quoted
                }
                b':' => {
                    self.pos += 1;
                    self.skip_identifier();
                    if self.pos == start + 1 {
                        return Err(LexError { line });
                    }
                    Kind::Tag
                }
                b'0'..=b'9' => {
                    self.skip_to(self.rest().iter().position(|b| !b.is_ascii_digit()));
                    if matches!(
                        self.bytes.get(self.pos),
                        Some(b'K' | b'M' | b'G' | b'k' | b'm' | b'g')
                    ) {
                        self.pos += 1;
                    }
                    Kind::Number
                }
                b';' | b',' | b'(' | b')' | b'[' | b']' | b'{' | b'}' => {
                    self.pos += 1;
                    Kind::Special(b)
                }
                b if b.is_ascii_alphabetic() || b == b'_' => {
                    if self
                        .rest()
                        .get(..TEXT.len())
                        .is_some_and(|head| head.eq_ignore_ascii_case(TEXT))
                    {
                        self.pos += TEXT.len();
                        self.skip_text().ok_or(LexError { line })?;
                        Kind::Text
                    } else {
                        self.skip_identifier();
                        Kind::Identifier
                    }
                }
                _ => return Err(LexError { line }),
            };
            tokens.push(Token {
                kind,
                span: start..self.pos,
                line,
            });
        }
        Ok(tokens)
    }

    fn rest(&self) -> &'b [u8] {
        self.bytes.get(self.pos..).unwrap_or_default()
    }

    fn skip_to(&mut self, found: Option<usize>) {
        self.pos = found.map_or(self.bytes.len(), |n| self.pos + n);
    }

    fn skip_identifier(&mut self) {
        self.skip_to(
            self.rest()
                .iter()
                .position(|b| !(b.is_ascii_alphanumeric() || *b == b'_')),
        );
    }

    fn skip_quoted(&mut self) -> Option<()> {
        loop {
            let rest = self.rest();
            let found = memchr2(b'"', b'\\', rest)?;
            self.line += Lexer::count_lines(rest.get(..found)?);
            if rest.get(found)? == &b'"' {
                self.pos += found + 1;
                return Some(());
            }
            if rest.get(found + 1) == Some(&b'\n') {
                self.line += 1;
            }
            self.pos += found + 2;
        }
    }

    fn skip_text(&mut self) -> Option<()> {
        let rest = self.rest();
        let header = memchr(b'\n', rest)?;
        let head = rest.get(..header)?;
        let head = head.strip_suffix(b"\r").unwrap_or(head);
        let trimmed = head
            .iter()
            .position(|b| !matches!(b, b' ' | b'\t'))
            .map_or(&[][..], |n| head.get(n..).unwrap_or_default());
        if !trimmed.is_empty() && trimmed.first() != Some(&b'#') {
            return None;
        }
        self.line += 1;
        self.pos += header + 1;
        loop {
            let rest = self.rest();
            let end = memchr(b'\n', rest)?;
            let current = rest.get(..end)?;
            self.line += 1;
            self.pos += end + 1;
            if current.strip_suffix(b"\r").unwrap_or(current) == b"." {
                return Some(());
            }
        }
    }

    fn count_lines(bytes: &[u8]) -> u32 {
        u32::try_from(memchr_iter(b'\n', bytes).count()).unwrap_or(u32::MAX)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sieve/lexer/tests.rs"]
mod tests;
