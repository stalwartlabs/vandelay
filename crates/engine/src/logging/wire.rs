/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::str;
use std::time::Duration;

use super::{Styled, Tone};

const HTTP_ERROR_STATUS: u16 = 400;
const JSON_MARKER: &[u8] = b"json";
const UTF8_CONTINUATION_MASK: u8 = 0xC0;
const UTF8_CONTINUATION: u8 = 0x80;

pub const TRACE_BODY_CAP: usize = 8192;

pub struct HttpCall<'a> {
    pub proto: &'a str,
    pub method: &'a str,
    pub url: &'a str,
    pub status: u16,
    pub elapsed: Duration,
    pub note: Option<&'a str>,
    pub request: Option<&'a [u8]>,
    pub request_type: Option<&'a str>,
    pub response: &'a [u8],
    pub response_type: Option<&'a str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyTrace {
    Show,
    Redact,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Bodies {
    Omit,
    Show,
    Redact,
}

pub(super) enum Trace<'a> {
    Http {
        call: &'a HttpCall<'a>,
        bodies: Bodies,
    },
    Cmd {
        proto: &'a str,
        command: &'a str,
        status: &'a str,
        elapsed: Duration,
    },
    HttpError {
        proto: &'a str,
        method: &'a str,
        url: &'a str,
        error: &'a str,
        elapsed: Duration,
    },
}

pub(super) struct Rendered<'t> {
    pub(super) trace: &'t Trace<'t>,
    pub(super) styled: Styled,
}

impl fmt::Display for Rendered<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let styled = self.styled;
        match *self.trace {
            Trace::Http { call, bodies } => {
                let status_tone = if call.status < HTTP_ERROR_STATUS {
                    Tone::Good
                } else {
                    Tone::Bad
                };
                write!(
                    f,
                    "{} {} {} {} {} {}{}",
                    styled.paint(Tone::Heading, call.proto),
                    call.method,
                    call.url,
                    styled.paint(Tone::Dim, "->"),
                    styled.paint(status_tone, call.status),
                    styled.paint(Tone::Dim, Millis(call.elapsed)),
                    Note(call.note),
                )?;
                match bodies {
                    Bodies::Omit => {}
                    Bodies::Show => {
                        if let Some(body) = call.request {
                            WireBody {
                                body,
                                content_type: call.request_type,
                            }
                            .trace(f, '>')?;
                        }
                        WireBody {
                            body: call.response,
                            content_type: call.response_type,
                        }
                        .trace(f, '<')?;
                    }
                    Bodies::Redact => {
                        if let Some(body) = call.request {
                            write!(f, "\n  > <{} bytes redacted>", body.len())?;
                        }
                        write!(f, "\n  < <{} bytes redacted>", call.response.len())?;
                    }
                }
                Ok(())
            }
            Trace::Cmd {
                proto,
                command,
                status,
                elapsed,
            } => {
                let redacted = WireCommand(command).to_string();
                let command = Capped {
                    text: &redacted,
                    total_bytes: command.len(),
                };
                write!(
                    f,
                    "{} {command} {} {status} {}",
                    styled.paint(Tone::Heading, proto),
                    styled.paint(Tone::Dim, "->"),
                    styled.paint(Tone::Dim, Millis(elapsed)),
                )
            }
            Trace::HttpError {
                proto,
                method,
                url,
                error,
                elapsed,
            } => write!(
                f,
                "{} {method} {url} {} {} {}",
                styled.paint(Tone::Heading, proto),
                styled.paint(Tone::Dim, "->"),
                styled.paint(Tone::Bad, format_args!("transport error: {error}")),
                styled.paint(Tone::Dim, Millis(elapsed)),
            ),
        }
    }
}

struct Millis(Duration);

impl fmt::Display for Millis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({} ms)", self.0.as_millis())
    }
}

struct Note<'a>(Option<&'a str>);

impl fmt::Display for Note<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(note) => write!(f, " {note}"),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
pub struct WireBody<'a> {
    pub body: &'a [u8],
    pub content_type: Option<&'a str>,
}

impl<'a> WireBody<'a> {
    fn trace(self, f: &mut fmt::Formatter<'_>, marker: char) -> fmt::Result {
        for line in self.to_string().lines() {
            write!(f, "\n  {marker} {line}")?;
        }
        Ok(())
    }

    fn is_json(self) -> bool {
        self.content_type.is_some_and(|c| {
            c.as_bytes()
                .windows(JSON_MARKER.len())
                .any(|w| w.eq_ignore_ascii_case(JSON_MARKER))
        })
    }

    fn head(self) -> &'a [u8] {
        let Some(prefix) = self.body.get(..=TRACE_BODY_CAP) else {
            return self.body;
        };
        prefix
            .iter()
            .rposition(|b| b & UTF8_CONTINUATION_MASK != UTF8_CONTINUATION)
            .and_then(|end| self.body.get(..end))
            .unwrap_or_default()
    }
}

impl fmt::Display for WireBody<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let body = self.body;
        if body.is_empty() {
            return f.write_str("<empty body>");
        }
        if self.is_json()
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(body)
            && let Ok(pretty) = serde_json::to_string_pretty(&value)
        {
            return Capped {
                text: &pretty,
                total_bytes: body.len(),
            }
            .fmt(f);
        }
        let head = self.head();
        match str::from_utf8(head) {
            Ok(text)
                if !text
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
            {
                f.write_str(text)?;
                if body.len() > head.len() {
                    write!(f, "\n... <{} bytes total>", body.len())?;
                }
                Ok(())
            }
            _ => write!(
                f,
                "<{} bytes, blake3={}>",
                body.len(),
                blake3::hash(body).to_hex()
            ),
        }
    }
}

struct Capped<'a> {
    text: &'a str,
    total_bytes: usize,
}

impl fmt::Display for Capped<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.text.len() <= TRACE_BODY_CAP {
            return f.write_str(self.text);
        }
        let end = self.text.floor_char_boundary(TRACE_BODY_CAP);
        f.write_str(self.text.get(..end).unwrap_or_default())?;
        write!(f, "\n... <{} bytes total>", self.total_bytes)
    }
}

#[derive(Clone, Copy)]
enum Redact {
    Arguments,
    InitialResponse,
}

#[derive(Clone, Copy)]
pub struct WireCommand<'a>(pub &'a str);

impl fmt::Display for WireCommand<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let trimmed = self.0.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.splitn(3, ' ');
        let first = parts.next().unwrap_or_default();
        let redact = hashify::map_ignore_case!(
            first.as_bytes(),
            Redact,
            "LOGIN" => Redact::Arguments,
            "AUTHENTICATE" => Redact::InitialResponse,
        );
        match redact {
            None => f.write_str(trimmed),
            Some(Redact::Arguments) => write!(f, "{first} <redacted>"),
            Some(Redact::InitialResponse) => {
                let mechanism = parts.next().unwrap_or_default();
                match parts.next() {
                    Some(_) => write!(f, "{first} {mechanism} <redacted>"),
                    None => f.write_str(trimmed.trim_end()),
                }
            }
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/logging/wire/tests.rs"]
mod tests;
