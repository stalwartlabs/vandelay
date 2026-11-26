/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::io::{self, BufReader, Write};
use std::time::Instant;

use encodify::base64::STANDARD;

use crate::logging::Logger;
use crate::net::budget::{Metered, Permit};
use crate::net::sasl::SaslPayload;
use crate::net::stream::{Cleartext, ConnectMode, Connector, Stream};

use super::command::Command;
use super::error::SieveError;
use super::response::{Capabilities, ResponseBlock, Status, StatusLine, Token};

const LOGIN: &str = "LOGIN";

pub struct SieveClient {
    reader: BufReader<Stream>,
    host: String,
    capabilities: Capabilities,
    closed: bool,
    fresh_post_auth_caps: bool,
    logger: Logger,
    wire: String,
    permit: Option<Permit>,
}

impl SieveClient {
    pub fn connect(
        connector: &Connector,
        host: &str,
        port: u16,
        mode: ConnectMode,
        cleartext: Cleartext,
        logger: Logger,
    ) -> Result<SieveClient, SieveError> {
        let stream = match mode {
            ConnectMode::ImplicitTls => connector.connect_tls(host, port)?,
            ConnectMode::StartTls => connector.connect_starttls(host, port)?,
            ConnectMode::Plain => connector.connect_plain(host, port)?,
        };
        let mut client = SieveClient::from_stream(stream, host.to_owned(), logger);
        client.read_initial_capabilities()?;
        if mode == ConnectMode::StartTls {
            if client.capabilities.starttls {
                client.start_tls(connector)?;
                client.read_initial_capabilities()?;
            } else if cleartext == Cleartext::Forbid {
                return Err(SieveError::Unsupported(
                    "server does not advertise STARTTLS; pass --allow-cleartext to permit \
                     credentials over an unencrypted socket"
                        .into(),
                ));
            } else {
                connector.require_tls(host)?;
            }
        }
        Ok(client)
    }

    fn from_stream(stream: Stream, host: String, logger: Logger) -> SieveClient {
        SieveClient {
            reader: BufReader::new(stream),
            host,
            capabilities: Capabilities::default(),
            closed: false,
            fresh_post_auth_caps: false,
            logger,
            wire: String::with_capacity(64),
            permit: None,
        }
    }

    pub fn hold(&mut self, permit: Permit) {
        self.permit = Some(permit);
    }

    pub fn release(&mut self) {
        drop(self.reader.get_mut().take());
        self.closed = true;
        self.permit = None;
    }

    fn read<T>(
        &mut self,
        read: impl FnOnce(&mut Metered<'_, &mut BufReader<Stream>>) -> Result<T, SieveError>,
    ) -> Result<T, SieveError> {
        let result = read(&mut Metered::new(&mut self.reader, self.permit.as_ref()));
        self.closed |= result.is_err();
        result
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    fn read_initial_capabilities(&mut self) -> Result<(), SieveError> {
        let block = self.read(|incoming| ResponseBlock::read(incoming))?;
        match block.status.status {
            Status::Ok => {
                self.capabilities = Capabilities::parse(&block.data);
                Ok(())
            }
            Status::Bye => {
                self.closed = true;
                Err(SieveError::Bye(block.status.text))
            }
            Status::No => Err(SieveError::No(block.status.into_no_error())),
        }
    }

    pub fn refresh_capabilities(&mut self) -> Result<(), SieveError> {
        let block = self.run(Command::Capability)?;
        self.capabilities = Capabilities::parse(&block.data);
        self.fresh_post_auth_caps = true;
        Ok(())
    }

    pub fn had_fresh_post_auth_caps(&self) -> bool {
        self.fresh_post_auth_caps
    }

    fn consume_post_auth_caps(&mut self, data: &[Vec<Token>]) {
        if data.is_empty() {
            return;
        }
        let parsed = Capabilities::parse(data);
        if !parsed.sasl.is_empty() || parsed.implementation.is_some() || parsed.version.is_some() {
            self.capabilities = parsed;
            self.fresh_post_auth_caps = true;
        }
    }

    fn start_tls(&mut self, connector: &Connector) -> Result<(), SieveError> {
        self.run(Command::StartTls)?;
        if self.reader.get_ref().is_tls() {
            return Err(SieveError::Protocol(
                "STARTTLS issued but stream already TLS".into(),
            ));
        }
        if !self.reader.buffer().is_empty() {
            return Err(SieveError::Protocol(
                "buffered data found after STARTTLS OK; possible response injection".into(),
            ));
        }
        let upgraded = self
            .reader
            .get_mut()
            .take()
            .upgrade_tls(connector, &self.host)?;
        self.reader = BufReader::new(upgraded);
        Ok(())
    }

    fn run(&mut self, command: Command<'_>) -> Result<ResponseBlock, SieveError> {
        let started = Instant::now();
        self.send(command)?;
        let block = self.read(|incoming| ResponseBlock::read(incoming))?;
        self.logger.trace_cmd(
            "SIEVE",
            &self.wire,
            &block.status.to_string(),
            started.elapsed(),
        );
        self.finish(block)
    }

    pub fn listscripts(&mut self) -> Result<ResponseBlock, SieveError> {
        self.run(Command::ListScripts)
    }

    pub fn getscript(&mut self, name: &str) -> Result<Vec<u8>, SieveError> {
        self.run(Command::GetScript(name))?.into_script()
    }

    pub fn logout(&mut self) {
        if !self.closed {
            let _ = self.send(Command::Logout);
            self.closed = true;
        }
    }

    pub fn authenticate(&mut self, payload: SaslPayload<'_>) -> Result<(), SieveError> {
        self.fresh_post_auth_caps = false;
        let initial = payload.base64();
        self.send(Command::Authenticate {
            mechanism: payload.mechanism(),
            initial: Some(&initial),
        })?;
        let mut challenged = false;
        let mut data = Vec::new();
        loop {
            let line = self.read(|incoming| Token::read_line(incoming))?;
            match line.as_slice() {
                [] => {}
                [Token::QStr(_) | Token::Literal(_)] if data.is_empty() => {
                    challenged = true;
                    self.send(Command::Continuation(payload.challenge_reply()))?;
                }
                _ => {
                    let Some(status) = StatusLine::parse(&line) else {
                        data.push(line);
                        continue;
                    };
                    return match self.finish_authentication(ResponseBlock { data, status }) {
                        Err(SieveError::No(no)) if challenged => {
                            Err(SieveError::AuthFailed(no.to_string()))
                        }
                        other => other,
                    };
                }
            }
        }
    }

    pub fn authenticate_login(&mut self, authcid: &str, password: &str) -> Result<(), SieveError> {
        self.fresh_post_auth_caps = false;
        self.send(Command::Authenticate {
            mechanism: LOGIN,
            initial: None,
        })?;
        for secret in [authcid, password] {
            self.expect_continuation()?;
            self.send(Command::Continuation(&STANDARD.encode(secret)))?;
        }
        let block = self.read(|incoming| ResponseBlock::read(incoming))?;
        self.finish_authentication(block)
    }

    fn finish_authentication(&mut self, block: ResponseBlock) -> Result<(), SieveError> {
        match self.finish(block) {
            Ok(block) => {
                self.consume_post_auth_caps(&block.data);
                Ok(())
            }
            Err(SieveError::No(no)) if no.is_referral() => {
                Err(SieveError::Referral(no.to_string()))
            }
            Err(other) => Err(other),
        }
    }

    fn expect_continuation(&mut self) -> Result<(), SieveError> {
        let mut line = Vec::new();
        loop {
            if self.read(|incoming| Token::read_capped(incoming, &mut line))? == 0 {
                return Err(SieveError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "expected continuation",
                )));
            }
            while matches!(line.last(), Some(b'\n') | Some(b'\r')) {
                line.pop();
            }
            let start = line
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .unwrap_or(line.len());
            let trimmed = line.get(start..).unwrap_or_default();
            if line.is_empty() {
                continue;
            }
            if trimmed.starts_with(b"\"") || trimmed.starts_with(b"{") {
                return Ok(());
            }
            if trimmed.starts_with(b"NO") || trimmed.starts_with(b"BYE") {
                let status = StatusLine::from_line(&line)?.ok_or_else(|| {
                    SieveError::Parse(format!("bad status: {:?}", String::from_utf8_lossy(&line)))
                })?;
                return self
                    .finish(ResponseBlock {
                        data: Vec::new(),
                        status,
                    })
                    .map(drop);
            }
            return Err(SieveError::Parse(format!(
                "unexpected line during AUTHENTICATE LOGIN: {:?}",
                String::from_utf8_lossy(&line)
            )));
        }
    }

    fn finish(&mut self, block: ResponseBlock) -> Result<ResponseBlock, SieveError> {
        match block.status.status {
            Status::Ok => Ok(block),
            Status::No => Err(SieveError::No(block.status.into_no_error())),
            Status::Bye => {
                self.closed = true;
                Err(SieveError::Bye(block.status.text))
            }
        }
    }

    fn send(&mut self, command: Command<'_>) -> Result<(), SieveError> {
        if self.closed {
            return Err(SieveError::Io(io::ErrorKind::NotConnected.into()));
        }
        self.wire.clear();
        let _ = write!(self.wire, "{command}");
        let stream = self.reader.get_mut();
        stream.write_all(self.wire.as_bytes())?;
        stream.flush()?;
        Ok(())
    }
}

impl Drop for SieveClient {
    fn drop(&mut self) {
        self.logout();
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/managesieve/client/tests.rs"]
mod tests;
