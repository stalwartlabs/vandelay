/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;

pub const MAX_DEPTH: usize = 8;
pub const MAX_BYTES: usize = 1 << 20;
pub const MAX_MACRO: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UclError {
    #[error("larger than {MAX_BYTES} bytes")]
    TooLarge,
    #[error("not UTF-8")]
    NotUtf8,
    #[error("line {0}: unexpected input")]
    Syntax(u64),
    #[error("line {0}: unterminated string or comment")]
    Unterminated(u64),
    #[error("line {0}: nested more than {MAX_DEPTH} levels")]
    TooDeep(u64),
    #[error("line {0}: the macro {1} is not supported")]
    Macro(u64, Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value<'a> {
    Text(Cow<'a, str>),
    Object(Object<'a>),
    Array(Vec<Value<'a>>),
}

pub type Object<'a> = Vec<(Cow<'a, str>, Value<'a>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token<'a> {
    Text(Cow<'a, str>),
    Open,
    Close,
    OpenArray,
    CloseArray,
    Assign,
    Separator,
}

struct Lexer<'a> {
    rest: &'a str,
    line: u64,
    peeked: Option<(Token<'a>, u64)>,
}

impl<'a> Value<'a> {
    pub fn text(&self) -> Option<&str> {
        match self {
            Value::Text(text) => Some(text),
            Value::Object(_) | Value::Array(_) => None,
        }
    }
}

pub fn get<'o, 'a>(object: &'o Object<'a>, key: &str) -> Option<&'o Value<'a>> {
    object
        .iter()
        .rev()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value)
}

pub fn all<'o, 'a>(object: &'o Object<'a>, key: &'o str) -> impl Iterator<Item = &'o Value<'a>> {
    object
        .iter()
        .filter(move |(name, _)| name == key)
        .map(|(_, value)| value)
}

pub fn parse(data: &[u8]) -> Result<Object<'_>, UclError> {
    if data.len() > MAX_BYTES {
        return Err(UclError::TooLarge);
    }
    let text = str::from_utf8(data).map_err(|_| UclError::NotUtf8)?;
    let mut lexer = Lexer {
        rest: text,
        line: 1,
        peeked: None,
    };
    let object = lexer.object(0)?;
    match lexer.next()? {
        None => Ok(object),
        Some((_, line)) => Err(UclError::Syntax(line)),
    }
}

impl<'a> Lexer<'a> {
    fn object(&mut self, depth: usize) -> Result<Object<'a>, UclError> {
        let mut object = Vec::new();
        loop {
            let (is_key, line) = match self.peek()? {
                None | Some((Token::Close, _)) => return Ok(object),
                Some((Token::Separator, _)) => {
                    self.next()?;
                    continue;
                }
                Some((Token::Text(_), line)) => (true, *line),
                Some((_, line)) => (false, *line),
            };
            let (true, Some((Token::Text(key), _))) = (is_key, self.next()?) else {
                return Err(UclError::Syntax(line));
            };
            if key.starts_with('.') || key.contains('(') {
                let name = key.split_once('(').map_or(&*key, |(name, _)| name);
                return Err(UclError::Macro(
                    line,
                    name.chars().take(MAX_MACRO).collect(),
                ));
            }
            if matches!(self.peek()?, Some((Token::Assign, _))) {
                self.next()?;
            }
            let value = self.value(depth, line)?;
            object.push((key, value));
        }
    }

    fn value(&mut self, depth: usize, line: u64) -> Result<Value<'a>, UclError> {
        if depth >= MAX_DEPTH {
            return Err(UclError::TooDeep(line));
        }
        match self.next()? {
            Some((Token::Text(text), _)) => {
                if matches!(self.peek()?, Some((Token::Open, _))) {
                    let nested = self.value(depth + 1, line)?;
                    return Ok(Value::Object(vec![(text, nested)]));
                }
                Ok(Value::Text(text))
            }
            Some((Token::Open, _)) => {
                let object = self.object(depth + 1)?;
                match self.next()? {
                    Some((Token::Close, _)) => Ok(Value::Object(object)),
                    Some((_, line)) => Err(UclError::Syntax(line)),
                    None => Err(UclError::Unterminated(line)),
                }
            }
            Some((Token::OpenArray, _)) => {
                let mut items = Vec::new();
                loop {
                    match self.peek()? {
                        Some((Token::CloseArray, _)) => {
                            self.next()?;
                            return Ok(Value::Array(items));
                        }
                        Some((Token::Separator, _)) => {
                            self.next()?;
                        }
                        Some((_, line)) => {
                            let line = *line;
                            items.push(self.value(depth + 1, line)?);
                        }
                        None => return Err(UclError::Unterminated(line)),
                    }
                }
            }
            Some((_, line)) => Err(UclError::Syntax(line)),
            None => Err(UclError::Unterminated(line)),
        }
    }

    fn peek(&mut self) -> Result<Option<&(Token<'a>, u64)>, UclError> {
        if self.peeked.is_none() {
            self.peeked = self.lex()?;
        }
        Ok(self.peeked.as_ref())
    }

    fn next(&mut self) -> Result<Option<(Token<'a>, u64)>, UclError> {
        match self.peeked.take() {
            Some(token) => Ok(Some(token)),
            None => self.lex(),
        }
    }

    fn advance(&mut self, consumed: &'a str) {
        self.line += consumed.bytes().filter(|byte| *byte == b'\n').count() as u64;
    }

    fn lex(&mut self) -> Result<Option<(Token<'a>, u64)>, UclError> {
        loop {
            let trimmed = self.rest.trim_start();
            let skipped = self.rest.len() - trimmed.len();
            if let Some(space) = self.rest.get(..skipped) {
                self.advance(space);
            }
            self.rest = trimmed;
            if let Some(comment) = self.rest.strip_prefix('#') {
                match comment.split_once('\n') {
                    Some((_, rest)) => {
                        self.rest = rest;
                        self.line += 1;
                    }
                    None => self.rest = "",
                }
                continue;
            }
            if let Some(comment) = self.rest.strip_prefix("/*") {
                let (body, rest) = comment
                    .split_once("*/")
                    .ok_or(UclError::Unterminated(self.line))?;
                self.advance(body);
                self.rest = rest;
                continue;
            }
            break;
        }
        let line = self.line;
        let mut chars = self.rest.chars();
        let Some(first) = chars.next() else {
            return Ok(None);
        };
        let token = match first {
            '{' => Token::Open,
            '}' => Token::Close,
            '[' => Token::OpenArray,
            ']' => Token::CloseArray,
            '=' | ':' => Token::Assign,
            ';' | ',' => Token::Separator,
            '"' | '\'' => return self.quoted(first, line).map(Some),
            _ => {
                let end = self
                    .rest
                    .find(|c: char| c.is_whitespace() || "{}[]=:;,\"'#".contains(c))
                    .unwrap_or(self.rest.len());
                let (word, rest) = self
                    .rest
                    .split_at_checked(end)
                    .ok_or(UclError::Syntax(line))?;
                self.rest = rest;
                return Ok(Some((Token::Text(Cow::Borrowed(word)), line)));
            }
        };
        self.rest = chars.as_str();
        Ok(Some((token, line)))
    }

    fn quoted(&mut self, quote: char, line: u64) -> Result<(Token<'a>, u64), UclError> {
        let body = self.rest.get(1..).ok_or(UclError::Unterminated(line))?;
        let mut owned: Option<String> = None;
        let mut chars = body.char_indices();
        while let Some((at, c)) = chars.next() {
            if c == quote {
                let (text, rest) = body.split_at_checked(at).ok_or(UclError::Syntax(line))?;
                self.advance(text);
                self.rest = rest.get(quote.len_utf8()..).unwrap_or_default();
                let text = match owned {
                    Some(owned) => Cow::Owned(owned),
                    None => Cow::Borrowed(text),
                };
                return Ok((Token::Text(text), line));
            }
            if c == '\\' {
                let Some((_, escaped)) = chars.next() else {
                    break;
                };
                let owned =
                    owned.get_or_insert_with(|| body.get(..at).unwrap_or_default().to_owned());
                owned.push(match escaped {
                    'n' => '\n',
                    't' => '\t',
                    other => other,
                });
            } else if let Some(owned) = &mut owned {
                owned.push(c);
            }
        }
        Err(UclError::Unterminated(line))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dms/ucl/tests.rs"]
mod tests;
