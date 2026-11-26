/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::io::{ErrorKind, Read, Write};
use std::mem;
use std::time::Instant;

use crate::error::Error;
use crate::logging::{Level, Logger};
use crate::net::stream::{Cleartext, Connector, Endpoint, Scheme, Stream, UrlTls};
use crate::net::token::Secret;
use crate::sync::cancel::{Cancel, CancelLevel};

use super::ber::{INTEGER, Reader, SEQUENCE, Writer};
use super::error::LdapError;
use super::proto::{Entry, Message, Op, Request, ResultCode, Search};

pub const LDAP: Scheme = Scheme {
    plain: "ldap",
    tls: "ldaps",
    plain_port: 389,
    tls_port: 636,
};

const READ_CHUNK: usize = 16 * 1024;
const MAX_READ: usize = 256 * 1024;
const MAX_MESSAGE_ID: u32 = i32::MAX as u32;
const UNSOLICITED: u32 = 0;
const BIND_OVERHEAD: usize = 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SearchSummary {
    pub entries: u64,
    pub references: u64,
    pub pages: u32,
}

pub struct LdapClient {
    stream: Stream,
    host: String,
    cleartext: Cleartext,
    rx: Vec<u8>,
    rx_start: usize,
    rx_pending: usize,
    tx: Writer,
    last_id: u32,
    logger: Logger,
    closed: bool,
}

impl LdapClient {
    pub fn connect(
        connector: &Connector,
        endpoint: &Endpoint,
        cleartext: Cleartext,
        logger: Logger,
    ) -> Result<LdapClient, LdapError> {
        let stream = match endpoint.tls {
            UrlTls::Implicit => connector.connect_tls(&endpoint.host, endpoint.port)?,
            UrlTls::Negotiated => connector.connect_starttls(&endpoint.host, endpoint.port)?,
        };
        let mut client = LdapClient::from_stream(stream, endpoint.host.clone(), cleartext, logger);
        if endpoint.tls == UrlTls::Negotiated {
            client.start_tls(connector)?;
        }
        Ok(client)
    }

    fn from_stream(stream: Stream, host: String, cleartext: Cleartext, logger: Logger) -> Self {
        LdapClient {
            stream,
            host,
            cleartext,
            rx: Vec::with_capacity(READ_CHUNK),
            rx_start: 0,
            rx_pending: 0,
            tx: Writer::default(),
            last_id: 0,
            logger,
            closed: false,
        }
    }

    pub fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    fn start_tls(&mut self, connector: &Connector) -> Result<(), LdapError> {
        let started = Instant::now();
        let id = self.send(Request::StartTls)?;
        let (code, diagnostic) = match self.receive(id)?.op {
            Op::Extended { result, .. } => (result.code, result.diagnostic_text()),
            _ => {
                return Err(LdapError::Protocol(
                    "StartTLS answered by a non-extended response",
                ));
            }
        };
        self.trace("STARTTLS", code, started);
        if code != ResultCode::SUCCESS {
            return match self.cleartext {
                Cleartext::Forbid => Err(LdapError::StartTlsRefused { code, diagnostic }),
                Cleartext::Allow => {
                    connector.require_tls(&self.host)?;
                    self.logger.warn(format_args!(
                        "StartTLS refused: {code}: {diagnostic}; continuing without TLS as --allow-cleartext permits"
                    ));
                    Ok(())
                }
            };
        }
        self.consume();
        if self.rx_start != self.rx.len() {
            return Err(LdapError::Protocol(
                "data buffered after the StartTLS response; possible response injection",
            ));
        }
        self.stream = Stream::take(&mut self.stream).upgrade_tls(connector, &self.host)?;
        Ok(())
    }

    pub fn bind(&mut self, dn: &str, password: &Secret) -> Result<(), LdapError> {
        if password.expose().is_empty() {
            return Err(LdapError::EmptyPassword);
        }
        if self.cleartext == Cleartext::Forbid && !self.stream.is_tls() {
            return Err(LdapError::CleartextBind);
        }
        let started = Instant::now();
        self.tx
            .reserve(BIND_OVERHEAD + dn.len() + password.expose().len());
        let sent = self.send(Request::SimpleBind { dn, password });
        self.tx.zeroize();
        let id = sent?;
        let Op::Bind(result) = self.receive(id)?.op else {
            return Err(LdapError::Protocol("bind answered by a non-bind response"));
        };
        let code = result.code;
        let outcome = if result.is_success() {
            Ok(())
        } else {
            Err(LdapError::result("bind", &result))
        };
        self.trace("BIND", code, started);
        outcome
    }

    pub fn search(
        &mut self,
        search: &Search<'_>,
        cancel: &Cancel,
        on_entry: &mut dyn FnMut(&Entry<'_>) -> Result<(), Error>,
    ) -> Result<SearchSummary, LdapError> {
        let mut summary = SearchSummary::default();
        let mut cookie = Vec::new();
        loop {
            if let Err(cancelled) = cancel.poll() {
                self.release(search, &cookie, cancel);
                return Err(cancelled.into());
            }
            let started = Instant::now();
            let id = self.send(Request::Search {
                search,
                cookie: &cookie,
            })?;
            summary.pages += 1;
            let entries_before = summary.entries;
            let mut failed = None;
            let code = loop {
                let message = self.receive(id)?;
                match message.op {
                    Op::SearchEntry(entry) => {
                        if failed.is_none() {
                            summary.entries += 1;
                            failed = on_entry(&entry).err();
                        }
                    }
                    Op::SearchReference => summary.references += 1,
                    Op::SearchDone(result) => {
                        if !result.is_success() {
                            return Err(match failed {
                                Some(error) => LdapError::Consumer(Box::new(error)),
                                None => LdapError::result("search", &result),
                            });
                        }
                        let next = message.paged.map_or(&[][..], |paged| paged.cookie);
                        if summary.entries == entries_before
                            && !next.is_empty()
                            && next == cookie.as_slice()
                        {
                            return Err(LdapError::Protocol(
                                "paged search returned no entries and repeated its cookie",
                            ));
                        }
                        cookie.clear();
                        cookie.extend_from_slice(next);
                        break result.code;
                    }
                    Op::Skipped(_) => {}
                    Op::Bind(_) | Op::Extended { .. } => {
                        return Err(LdapError::Protocol(
                            "search answered by a non-search response",
                        ));
                    }
                }
            };
            self.trace("SEARCH", code, started);
            if let Some(error) = failed {
                self.release(search, &cookie, cancel);
                return Err(LdapError::Consumer(Box::new(error)));
            }
            if cookie.is_empty() {
                return Ok(summary);
            }
        }
    }

    fn release(&mut self, search: &Search<'_>, cookie: &[u8], cancel: &Cancel) {
        if cookie.is_empty() || cancel.level() == CancelLevel::Abort {
            return;
        }
        if let Err(e) = self.abandon(search, cookie) {
            self.logger
                .warn(format_args!("could not abandon the paged search: {e}"));
        }
    }

    fn abandon(&mut self, search: &Search<'_>, cookie: &[u8]) -> Result<(), LdapError> {
        let id = self.send(Request::AbandonPaged { search, cookie })?;
        loop {
            match self.receive(id)?.op {
                Op::SearchDone(_) => return Ok(()),
                Op::SearchEntry(_) | Op::SearchReference | Op::Skipped(_) => {}
                Op::Bind(_) | Op::Extended { .. } => {
                    return Err(LdapError::Protocol(
                        "abandon answered by a non-search response",
                    ));
                }
            }
        }
    }

    pub fn unbind(&mut self) {
        if !mem::replace(&mut self.closed, true) {
            let _ = self.send(Request::Unbind);
        }
    }

    fn send(&mut self, request: Request<'_>) -> Result<u32, LdapError> {
        self.last_id = if self.last_id >= MAX_MESSAGE_ID {
            1
        } else {
            self.last_id + 1
        };
        request.encode(self.last_id, &mut self.tx);
        self.stream.write_all(self.tx.as_bytes())?;
        self.stream.flush()?;
        Ok(self.last_id)
    }

    fn trace(&self, command: &str, code: ResultCode, started: Instant) {
        if self.logger.enabled(Level::Method) {
            self.logger
                .trace_cmd("LDAP", command, &code.to_string(), started.elapsed());
        }
    }

    fn consume(&mut self) {
        self.rx_start += mem::take(&mut self.rx_pending);
    }

    fn receive(&mut self, expected: u32) -> Result<Message<'_>, LdapError> {
        loop {
            self.consume();
            let len = self.fill_frame()?;
            self.rx_pending = len;
            let frame = self.frame();
            let id = LdapClient::peek_id(frame)?;
            if id == expected {
                break;
            }
            if id != UNSOLICITED {
                return Err(LdapError::UnexpectedId {
                    expected,
                    found: id,
                });
            }
            if let Some(notice) = Message::decode(frame)?.disconnection() {
                self.closed = true;
                return Err(notice);
            }
        }
        Ok(Message::decode(self.frame())?)
    }

    fn frame(&self) -> &[u8] {
        self.rx
            .get(self.rx_start..self.rx_start + self.rx_pending)
            .unwrap_or_default()
    }

    fn peek_id(frame: &[u8]) -> Result<u32, LdapError> {
        let mut envelope = Reader::new(frame).constructed(SEQUENCE)?;
        Ok(envelope.unsigned(INTEGER)?)
    }

    fn fill_frame(&mut self) -> Result<usize, LdapError> {
        loop {
            let buffered = self.rx.get(self.rx_start..).unwrap_or_default();
            let available = buffered.len();
            match Reader::frame_len(buffered)? {
                Some(len) if len <= available => return Ok(len),
                Some(len) => self.read_more(len - available)?,
                None => self.read_more(READ_CHUNK)?,
            }
        }
    }

    fn read_more(&mut self, wanted: usize) -> Result<(), LdapError> {
        if self.rx_start > 0 {
            self.rx.drain(..self.rx_start);
            self.rx_start = 0;
        }
        let filled = self.rx.len();
        self.rx.reserve(wanted);
        self.rx
            .resize(filled + wanted.clamp(READ_CHUNK, MAX_READ), 0);
        let read = loop {
            match self
                .stream
                .read(self.rx.get_mut(filled..).unwrap_or_default())
            {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                other => break other,
            }
        };
        let read = match read {
            Ok(read) => read,
            Err(e) => {
                self.rx.truncate(filled);
                self.closed = true;
                return Err(e.into());
            }
        };
        self.rx.truncate(filled + read);
        if read == 0 {
            self.closed = true;
            return Err(LdapError::Closed);
        }
        Ok(())
    }
}

impl Drop for LdapClient {
    fn drop(&mut self) {
        self.unbind();
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/net/ldap/client/tests.rs"]
mod tests;
