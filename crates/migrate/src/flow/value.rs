/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::mem;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use vandelay_connect::detect::{Confidence, Probe};
use vandelay_connect::plan::SecretRef;

use crate::plan::Span;
use crate::text::ExactText;

use super::error::FieldError;
use super::fields::FieldId;
use super::msg::Msg;

const SSH_SCHEME: &str = "ssh://";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text { max: u16 },
    Url(UrlKind),
    HostPort,
    Email,
    Secret,
    Bool,
    Choice(&'static [ChoiceSpec]),
    Number { min: i64, max: i64 },
    Duration { min: u32, max: u32 },
    Size,
    Path,
    Sha256,
    Regexes,
    List { max: u16 },
    Csv(CsvSchema),
    Domains,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlKind {
    Web,
    Imap,
    Sieve,
    Ldap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChoiceSpec {
    pub name: &'static str,
    pub label: Msg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CsvSchema {
    Accounts,
    Selection,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum Value {
    Text(Box<str>),
    Bool(bool),
    Number(i64),
    Choice(Box<str>),
    Secret(SecretRef),
    List(Box<[Box<str>]>),
    #[default]
    Absent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Origin {
    Operator,
    Detected {
        probe: Probe,
        confidence: Confidence,
    },
    #[default]
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldEdit {
    pub field: FieldId,
    pub value: Value,
}

impl Value {
    pub fn text(leaf: &impl fmt::Display) -> Value {
        Value::Text(ExactText::boxed(leaf))
    }

    pub fn choice(leaf: &impl fmt::Display) -> Value {
        Value::Choice(ExactText::boxed(leaf))
    }

    pub fn flag(leaf: &bool) -> Value {
        Value::Bool(*leaf)
    }

    pub fn secret(leaf: &SecretRef) -> Value {
        Value::Secret(leaf.clone())
    }

    pub fn span(leaf: &Span) -> Value {
        i64::try_from(leaf.secs()).map_or(Value::Absent, Value::Number)
    }

    pub fn path(leaf: &impl AsRef<Path>) -> Value {
        Value::Text(leaf.as_ref().to_string_lossy().into())
    }

    pub fn number<T: Copy + Into<i64>>(leaf: &T) -> Value {
        Value::Number((*leaf).into())
    }

    pub fn list(leaf: &impl AsRef<[Box<str>]>) -> Value {
        Value::List(leaf.as_ref().into())
    }

    pub fn join_list(&mut self, next: Value) -> bool {
        match (self, next) {
            (Value::List(head), Value::List(tail)) => {
                let mut items = mem::take(head).into_vec();
                items.extend(tail);
                *head = items.into_boxed_slice();
                true
            }
            _ => false,
        }
    }

    pub fn to_parsed<T: FromStr>(&self) -> Result<T, FieldError> {
        match self {
            Value::Text(text) | Value::Choice(text) => {
                text.parse().map_err(|_| FieldError::Invalid)
            }
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_text(&self) -> Result<Box<str>, FieldError> {
        match self {
            Value::Text(text) => Ok(text.clone()),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_bool(&self) -> Result<bool, FieldError> {
        match self {
            Value::Bool(flag) => Ok(*flag),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_secret(&self) -> Result<SecretRef, FieldError> {
        match self {
            Value::Secret(secret) => Ok(secret.clone()),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_ssh_destination(&self) -> Result<Box<str>, FieldError> {
        let text = self.to_text()?;
        if text.starts_with(SSH_SCHEME) {
            return Ok(text);
        }
        let host = text.rsplit_once('@').map_or(&*text, |(_, host)| host);
        let Some((name, port)) = host.rsplit_once(':') else {
            return Ok(text);
        };
        let bracketed = name.starts_with('[') && name.ends_with(']');
        if name.is_empty()
            || port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || (name.contains(':') && !bracketed)
        {
            return Ok(text);
        }
        let mut uri = String::with_capacity(SSH_SCHEME.len() + text.len());
        uri.push_str(SSH_SCHEME);
        uri.push_str(&text);
        Ok(uri.into_boxed_str())
    }

    pub fn to_path(&self) -> Result<PathBuf, FieldError> {
        match self {
            Value::Text(text) => Ok(PathBuf::from(&**text)),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_number<T: TryFrom<i64>>(&self) -> Result<T, FieldError> {
        match self {
            Value::Number(n) => T::try_from(*n).map_err(|_| FieldError::Invalid),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_list(&self) -> Result<Vec<Box<str>>, FieldError> {
        match self {
            Value::List(items) => Ok(items.to_vec()),
            _ => Err(FieldError::WrongKind),
        }
    }

    pub fn to_span(&self) -> Result<Span, FieldError> {
        match self {
            Value::Number(secs) => u64::try_from(*secs)
                .map(Span::from_secs)
                .map_err(|_| FieldError::Invalid),
            _ => Err(FieldError::WrongKind),
        }
    }
}
