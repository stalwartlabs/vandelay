/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use regex::Regex;
use regex_syntax::ast::parse::Parser;
use regex_syntax::ast::{self, Ast, LiteralKind, Visitor};
use url::Url;
use vandelay_connect::plan::SecretRef;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use crate::text::ExactText;

use super::error::FieldError;
use super::msg::Msg;
use super::value::{Kind, UrlKind, Value};

const SECS_PER_MINUTE: u64 = 60;
const SECS_PER_HOUR: u64 = 3600;
const SECS_PER_DAY: u64 = 86_400;
const KIB: i64 = 1024;
const MAX_LIST_ITEMS: u32 = 10_000;
const SHA256_HEX: usize = 64;

impl Kind {
    pub const fn separator(self) -> char {
        match self {
            Kind::Regexes => '\n',
            _ => ',',
        }
    }

    pub const fn is_list(self) -> bool {
        matches!(self, Kind::Regexes | Kind::List { .. } | Kind::Domains)
    }

    pub fn parse(self, raw: &str) -> Result<Value, FieldError> {
        if self.is_list() {
            return self.parse_list(raw.split(self.separator()));
        }
        let raw = raw.trim();
        if raw.is_empty() {
            return Ok(Value::Absent);
        }
        match self {
            Kind::Text { max } => {
                if raw.chars().count() > usize::from(max) {
                    return Err(FieldError::TooLong { max });
                }
                Ok(Value::Text(raw.into()))
            }
            Kind::Url(kind) => kind.parse(raw),
            Kind::HostPort => {
                let (host, port) = raw.rsplit_once(':').ok_or(FieldError::HostPort)?;
                if host.is_empty() || port.parse::<u16>().is_err() {
                    return Err(FieldError::HostPort);
                }
                Ok(Value::Text(raw.into()))
            }
            Kind::Email => EmailAddress::parse(raw)
                .map(|address| Value::Text(address.as_str().into()))
                .map_err(|_| FieldError::Email),
            Kind::Secret => raw
                .parse::<SecretRef>()
                .map(Value::Secret)
                .map_err(|_| FieldError::SecretRef),
            Kind::Bool => parse_bool(raw).map(Value::Bool),
            Kind::Choice(choices) => choices
                .iter()
                .find(|choice| choice.name.eq_ignore_ascii_case(raw))
                .map(|choice| Value::Choice(choice.name.into()))
                .ok_or(FieldError::Choice),
            Kind::Number { min, max } => {
                let n = raw.parse::<i64>().map_err(|_| FieldError::Number)?;
                in_range(n, min, max).map(Value::Number)
            }
            Kind::Duration { min, max } => {
                let secs = parse_duration(raw)?;
                let n = i64::try_from(secs).map_err(|_| FieldError::Duration)?;
                in_range(n, i64::from(min), i64::from(max)).map(Value::Number)
            }
            Kind::Size => parse_size(raw).map(Value::Number),
            Kind::Path | Kind::Csv(_) => Ok(Value::Text(raw.into())),
            Kind::Sha256 => parse_sha256(raw).map(Value::Text),
            Kind::Regexes | Kind::List { .. } | Kind::Domains => Err(FieldError::WrongKind),
        }
    }

    pub fn accept(self, value: Value) -> Result<Value, FieldError> {
        match (self, value) {
            (_, Value::Absent) => Ok(Value::Absent),
            (Kind::Bool, value @ Value::Bool(_)) | (Kind::Secret, value @ Value::Secret(_)) => {
                Ok(value)
            }
            (Kind::Number { min, max }, Value::Number(n)) => {
                in_range(n, min, max).map(Value::Number)
            }
            (Kind::Duration { min, max }, Value::Number(n)) => {
                in_range(n, i64::from(min), i64::from(max)).map(Value::Number)
            }
            (Kind::Size, Value::Number(n)) if n >= 0 => Ok(Value::Number(n)),
            (Kind::Size, Value::Number(_)) => Err(FieldError::Size),
            (kind, Value::List(items)) if kind.is_list() => {
                kind.parse_list(items.iter().map(AsRef::as_ref))
            }
            (kind, Value::Text(text) | Value::Choice(text)) => kind.parse(&text),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn parse_list<'a>(self, items: impl Iterator<Item = &'a str>) -> Result<Value, FieldError> {
        let separator = self.separator();
        let mut out = Vec::new();
        for item in items.map(str::trim).filter(|item| !item.is_empty()) {
            if out.len() >= MAX_LIST_ITEMS as usize {
                return Err(FieldError::TooMany {
                    max: MAX_LIST_ITEMS,
                });
            }
            if item.contains(separator) {
                return Err(FieldError::Separator(separator));
            }
            match self {
                Kind::Regexes => {
                    check_regex(item)?;
                    out.push(item.into());
                }
                Kind::Domains => {
                    let domain = DomainName::parse(item).map_err(|_| FieldError::Domain)?;
                    out.push(domain.as_str().into());
                }
                Kind::List { max } => {
                    if item.chars().count() > usize::from(max) {
                        return Err(FieldError::TooLong { max });
                    }
                    out.push(item.into());
                }
                _ => return Err(FieldError::WrongKind),
            }
        }
        Ok(if out.is_empty() {
            Value::Absent
        } else {
            Value::List(out.into_boxed_slice())
        })
    }
}

impl Value {
    pub fn write_cli(&self, kind: Kind, out: &mut String) -> fmt::Result {
        match self {
            Value::Absent => Ok(()),
            Value::Text(text) | Value::Choice(text) => {
                out.push_str(text);
                Ok(())
            }
            Value::Bool(b) => write!(out, "{b}"),
            Value::Number(n) => match kind {
                Kind::Duration { .. } => write_duration(n.unsigned_abs(), out),
                _ => write!(out, "{n}"),
            },
            Value::Secret(secret) => write!(out, "{secret}"),
            Value::List(items) => {
                let separator = kind.separator();
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(separator);
                    }
                    out.push_str(item);
                }
                Ok(())
            }
        }
    }
}

impl UrlKind {
    pub const fn schemes(self) -> &'static str {
        match self {
            UrlKind::Web => "http or https",
            UrlKind::Imap => "imap or imaps",
            UrlKind::Sieve => "sieve or sieves",
            UrlKind::Ldap => "ldap or ldaps",
        }
    }

    pub const fn scheme_msg(self) -> Msg {
        match self {
            UrlKind::Web => Msg::FieldSchemeWeb,
            UrlKind::Imap => Msg::FieldSchemeImap,
            UrlKind::Sieve => Msg::FieldSchemeSieve,
            UrlKind::Ldap => Msg::FieldSchemeLdap,
        }
    }

    fn accepts(self, scheme: &str) -> bool {
        let scheme = scheme.as_bytes();
        match self {
            UrlKind::Web => hashify::set!(scheme, "https", "http"),
            UrlKind::Imap => hashify::set!(scheme, "imaps", "imap"),
            UrlKind::Sieve => hashify::set!(scheme, "sieves", "sieve"),
            UrlKind::Ldap => hashify::set!(scheme, "ldaps", "ldap"),
        }
    }

    fn parse(self, raw: &str) -> Result<Value, FieldError> {
        let url = Url::parse(raw).map_err(|e| FieldError::Url(ExactText::boxed(&e)))?;
        if !self.accepts(url.scheme()) {
            return Err(FieldError::Scheme(self));
        }
        if url.host_str().is_none_or(str::is_empty) {
            return Err(FieldError::Url(ExactText::boxed(
                &url::ParseError::EmptyHost,
            )));
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(FieldError::UrlCredentials);
        }
        Ok(Value::Text(raw.into()))
    }
}

fn parse_sha256(raw: &str) -> Result<Box<str>, FieldError> {
    let mut hex = String::with_capacity(SHA256_HEX);
    for c in raw.chars().filter(|&c| c != ':') {
        if !c.is_ascii_hexdigit() || hex.len() == SHA256_HEX {
            return Err(FieldError::Sha256);
        }
        hex.push(c.to_ascii_lowercase());
    }
    if hex.len() == SHA256_HEX {
        Ok(hex.into_boxed_str())
    } else {
        Err(FieldError::Sha256)
    }
}

fn parse_bool(raw: &str) -> Result<bool, FieldError> {
    hashify::map_ignore_case!(
        raw.as_bytes(),
        bool,
        "true" => true,
        "yes" => true,
        "on" => true,
        "1" => true,
        "false" => false,
        "no" => false,
        "off" => false,
        "0" => false,
    )
    .copied()
    .ok_or(FieldError::Bool)
}

fn in_range(n: i64, min: i64, max: i64) -> Result<i64, FieldError> {
    if (min..=max).contains(&n) {
        Ok(n)
    } else {
        Err(FieldError::OutOfRange { min, max })
    }
}

fn split_unit(raw: &str) -> (&str, &str) {
    let digits = raw.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    (digits, raw.strip_prefix(digits).unwrap_or_default())
}

fn parse_duration(raw: &str) -> Result<u64, FieldError> {
    let (digits, unit) = split_unit(raw);
    let n = digits
        .trim()
        .parse::<u64>()
        .map_err(|_| FieldError::Duration)?;
    let scale = hashify::map_ignore_case!(
        unit.as_bytes(),
        u64,
        "" => 1,
        "s" => 1,
        "m" => SECS_PER_MINUTE,
        "h" => SECS_PER_HOUR,
        "d" => SECS_PER_DAY,
    )
    .copied()
    .ok_or(FieldError::Duration)?;
    n.checked_mul(scale).ok_or(FieldError::Duration)
}

fn write_duration(secs: u64, out: &mut String) -> fmt::Result {
    match secs {
        0 => write!(out, "0s"),
        s if s % SECS_PER_DAY == 0 => write!(out, "{}d", s / SECS_PER_DAY),
        s if s % SECS_PER_HOUR == 0 => write!(out, "{}h", s / SECS_PER_HOUR),
        s if s % SECS_PER_MINUTE == 0 => write!(out, "{}m", s / SECS_PER_MINUTE),
        s => write!(out, "{s}s"),
    }
}

fn parse_size(raw: &str) -> Result<i64, FieldError> {
    let (digits, unit) = split_unit(raw);
    let n = digits.trim().parse::<i64>().map_err(|_| FieldError::Size)?;
    let scale = hashify::map_ignore_case!(
        unit.as_bytes(),
        i64,
        "" => 1,
        "b" => 1,
        "k" => KIB,
        "kb" => KIB,
        "m" => KIB * KIB,
        "mb" => KIB * KIB,
        "g" => KIB * KIB * KIB,
        "gb" => KIB * KIB * KIB,
        "t" => KIB * KIB * KIB * KIB,
        "tb" => KIB * KIB * KIB * KIB,
    )
    .copied()
    .ok_or(FieldError::Size)?;
    match n.checked_mul(scale) {
        Some(bytes) if bytes >= 0 => Ok(bytes),
        _ => Err(FieldError::Size),
    }
}

pub fn check_regex(item: &str) -> Result<(), FieldError> {
    Regex::new(item).map_err(|e| FieldError::Regex(ExactText::boxed(&e)))?;
    let parsed = Parser::new()
        .parse(item)
        .map_err(|e| FieldError::Regex(ExactText::boxed(&e)))?;
    ast::visit(&parsed, LiteralComma).map_err(|LiteralComma| FieldError::RegexComma)
}

struct LiteralComma;

impl Visitor for LiteralComma {
    type Output = ();
    type Err = LiteralComma;

    fn finish(self) -> Result<(), LiteralComma> {
        Ok(())
    }

    fn visit_pre(&mut self, ast: &Ast) -> Result<(), LiteralComma> {
        match ast {
            Ast::Literal(literal) if literal.c == ',' && literal.kind == LiteralKind::Verbatim => {
                Err(LiteralComma)
            }
            _ => Ok(()),
        }
    }
}
