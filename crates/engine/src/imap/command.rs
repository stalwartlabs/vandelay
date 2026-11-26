/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};

use encodify::base64::STANDARD;

use crate::net::sasl::SaslPayload;

#[derive(Clone, Copy)]
pub enum Command<'a> {
    Capability,
    StartTls,
    CompressDeflate,
    Noop,
    Logout,
    Namespace,
    UidSearchAll,
    UidSearchEsearchAll,
    UidFetchAllUids,
    Enable(&'a [&'a str]),
    Login {
        user: &'a str,
        password: &'a str,
    },
    Authenticate(&'static str),
    AuthenticateIr(SaslPayload<'a>),
    List {
        reference: &'a str,
        patterns: &'a [&'a str],
        selection: &'a [&'a str],
        returns: &'a [&'a str],
    },
    Lsub {
        reference: &'a str,
        pattern: &'a str,
    },
    Examine(&'a str),
    Status {
        mailbox: &'a str,
        items: &'a [&'a str],
    },
    UidFetch {
        set: &'a UidSet,
        items: &'a [&'a str],
    },
    Raw(&'a str),
}

impl Command<'_> {
    pub fn has_literal(text: &str) -> bool {
        let bytes = text.as_bytes();
        text.match_indices('{').any(|(pos, _)| {
            let Some(after) = bytes.get(pos + 1..).filter(|after| after.len() >= 2) else {
                return false;
            };
            let digits = after.iter().take_while(|b| b.is_ascii_digit()).count();
            let rest = after.get(digits..).unwrap_or_default();
            let rest = rest.strip_prefix(b"+").unwrap_or(rest);
            rest.first() == Some(&b'}')
        })
    }

    fn write_list(f: &mut fmt::Formatter<'_>, items: &[&str], quoted: Quote) -> fmt::Result {
        f.write_char('(')?;
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                f.write_char(' ')?;
            }
            match quoted {
                Quote::Astring => write!(f, "{}", Astring(item))?,
                Quote::Bare => f.write_str(item)?,
            }
        }
        f.write_char(')')
    }
}

#[derive(Clone, Copy)]
enum Quote {
    Astring,
    Bare,
}

impl fmt::Display for Command<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Command::Capability => f.write_str("CAPABILITY"),
            Command::StartTls => f.write_str("STARTTLS"),
            Command::CompressDeflate => f.write_str("COMPRESS DEFLATE"),
            Command::Noop => f.write_str("NOOP"),
            Command::Logout => f.write_str("LOGOUT"),
            Command::Namespace => f.write_str("NAMESPACE"),
            Command::UidSearchAll => f.write_str("UID SEARCH ALL"),
            Command::UidSearchEsearchAll => f.write_str("UID SEARCH RETURN (ALL) ALL"),
            Command::UidFetchAllUids => f.write_str("UID FETCH 1:* (UID)"),
            Command::Enable(extensions) => {
                f.write_str("ENABLE")?;
                extensions.iter().try_for_each(|ext| write!(f, " {ext}"))
            }
            Command::Login { user, password } => {
                write!(f, "LOGIN {} {}", Astring(user), Astring(password))
            }
            Command::Authenticate(mechanism) => write!(f, "AUTHENTICATE {mechanism}"),
            Command::AuthenticateIr(payload) => {
                let mut encoded = String::new();
                STANDARD.encode_append(payload.bytes(), &mut encoded);
                write!(f, "AUTHENTICATE {} {encoded}", payload.mechanism())
            }
            Command::List {
                reference,
                patterns,
                selection,
                returns,
            } => {
                f.write_str("LIST")?;
                if !selection.is_empty() {
                    f.write_char(' ')?;
                    Command::write_list(f, selection, Quote::Bare)?;
                }
                write!(f, " {}", Astring(reference))?;
                match patterns {
                    [single] => write!(f, " {}", Astring(single))?,
                    many => {
                        f.write_char(' ')?;
                        Command::write_list(f, many, Quote::Astring)?;
                    }
                }
                if !returns.is_empty() {
                    f.write_str(" RETURN ")?;
                    Command::write_list(f, returns, Quote::Bare)?;
                }
                Ok(())
            }
            Command::Lsub { reference, pattern } => {
                write!(f, "LSUB {} {}", Astring(reference), Astring(pattern))
            }
            Command::Examine(mailbox) => write!(f, "EXAMINE {}", Astring(mailbox)),
            Command::Status { mailbox, items } => {
                write!(f, "STATUS {} ", Astring(mailbox))?;
                Command::write_list(f, items, Quote::Bare)
            }
            Command::UidFetch { set, items } => {
                write!(f, "UID FETCH {} ", set.0)?;
                Command::write_list(f, items, Quote::Bare)
            }
            Command::Raw(text) => f.write_str(text),
        }
    }
}

pub struct Astring<'a>(pub &'a str);

impl fmt::Display for Astring<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = self.0;
        if s.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
            return write!(f, "{{{}+}}\r\n{s}", s.len());
        }
        f.write_char('"')?;
        for chunk in s.split_inclusive(['"', '\\']) {
            match chunk.split_at_checked(chunk.len() - 1) {
                Some((head, last @ ("\"" | "\\"))) => {
                    f.write_str(head)?;
                    f.write_char('\\')?;
                    f.write_str(last)?;
                }
                _ => f.write_str(chunk)?,
            }
        }
        f.write_char('"')
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UidSet(String);

impl UidSet {
    pub fn from_sorted(uids: &[u32]) -> UidSet {
        let mut out = String::with_capacity(uids.len() * 8);
        let mut iter = uids.iter().copied().peekable();
        while let Some(start) = iter.next() {
            let mut end = start;
            while let Some(&next) = iter.peek() {
                if Some(next) != end.checked_add(1) {
                    break;
                }
                end = next;
                iter.next();
            }
            if !out.is_empty() {
                out.push(',');
            }
            let _ = if start == end {
                write!(out, "{start}")
            } else {
                write!(out, "{start}:{end}")
            };
        }
        UidSet(out)
    }

    pub fn from_unsorted(uids: &[u32]) -> UidSet {
        let mut sorted = uids.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        UidSet::from_sorted(&sorted)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

pub struct Tags {
    next: u32,
}

impl Default for Tags {
    fn default() -> Tags {
        Tags { next: 1 }
    }
}

impl Tags {
    pub fn issue(&mut self) -> String {
        let tag = format!("A{:04}", self.next);
        self.next = self.next.wrapping_add(1).max(1);
        tag
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/imap/command/tests.rs"]
mod tests;
