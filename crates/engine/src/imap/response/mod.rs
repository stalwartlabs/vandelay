/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::BTreeMap;
use std::fmt;
use std::io::BufRead;

use super::error::{ImapError, NoError};

mod lexer;
mod parser;

use lexer::Numeral;
use parser::Parser;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    No,
    Bad,
    Bye,
    PreAuth,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusLine {
    pub status: Status,
    pub code: Option<String>,
    pub code_args: Option<String>,
    pub text: String,
}

impl StatusLine {
    pub fn into_no_error(self) -> NoError {
        NoError::new(self.text, self.code)
    }

    pub fn into_result(self) -> Result<StatusLine, ImapError> {
        match self.status {
            Status::Ok => Ok(self),
            Status::No => Err(ImapError::No(self.into_no_error())),
            Status::Bad => Err(ImapError::Bad(self.text)),
            Status::Bye => Err(ImapError::Bye(self.text)),
            Status::PreAuth => Err(ImapError::Protocol(
                "unexpected PREAUTH on tagged response".into(),
            )),
        }
    }
}

impl fmt::Display for Status {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Status::Ok => "OK",
            Status::No => "NO",
            Status::Bad => "BAD",
            Status::Bye => "BYE",
            Status::PreAuth => "PREAUTH",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Atom(String),
    Str(String),
    Bytes(Vec<u8>),
    Number(u64),
    Nil,
    List(Vec<Value>),
}

impl Value {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Atom(s) | Value::Str(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_number(&self) -> Option<u64> {
        match self {
            Value::Number(n) => Some(*n),
            Value::Atom(s) => Numeral::parse(s),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[Value]> {
        match self {
            Value::List(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    fn into_name(self) -> Option<String> {
        match self {
            Value::Str(s) | Value::Atom(s) => Some(s),
            Value::Number(n) => Some(n.to_string()),
            Value::Bytes(b) => Some(String::from_utf8_lossy(&b).into_owned()),
            _ => None,
        }
    }

    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            Value::Bytes(b) => Some(b),
            Value::Str(s) => Some(s.into_bytes()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Untagged {
    Capability(Vec<String>),
    List {
        attributes: Vec<String>,
        delimiter: Option<char>,
        name: String,
    },
    Lsub {
        attributes: Vec<String>,
        delimiter: Option<char>,
        name: String,
    },
    Status {
        mailbox: String,
        items: BTreeMap<String, u64>,
    },
    Search(Vec<u32>),
    Esearch {
        tag: Option<String>,
        all: Vec<u32>,
        count: Option<u32>,
    },
    Exists(u32),
    Recent(u32),
    Expunge(u32),
    Fetch {
        seq: u32,
        items: Vec<(String, Value)>,
    },
    Flags(Vec<String>),
    Namespace {
        personal: Vec<NamespaceEntry>,
        others: Vec<NamespaceEntry>,
        shared: Vec<NamespaceEntry>,
    },
    Enabled(Vec<String>),
    StatusLine(StatusLine),
    Bye(String),
    Id(Value),
    Raw(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceEntry {
    pub prefix: String,
    pub delimiter: Option<char>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    Tagged { tag: String, line: StatusLine },
    Untagged(Untagged),
    Continuation(String),
}

impl Response {
    pub fn read<R: BufRead>(reader: &mut R) -> Result<Response, ImapError> {
        Parser::new(reader).parse_response()
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/imap/response/tests.rs"]
mod tests;
