/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{BufReader, Write};
use std::time::Instant;

use encodify::base64::STANDARD;

use super::command::{Command, Tags};
use super::error::ImapError;
use super::response::{Response, Status, StatusLine, Untagged};
use crate::logging::{Level, Logger};
use crate::net::budget::{Metered, Permit};
use crate::net::sasl::SaslPayload;
use crate::net::stream::{ConnectMode, Connector, Stream};

const CRLF: &[u8] = b"\r\n";
const GREETING_MAX_CHARS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    Imap4Rev2,
    StartTls,
    LoginDisabled,
    SaslIr,
    Enable,
    Utf8Accept,
    CompressDeflate,
    LiteralPlus,
    LiteralMinus,
    AuthPlain,
    AuthXoauth2,
    AuthOauthBearer,
    ListExtended,
    ListStatus,
    SpecialUse,
    Namespace,
    Esearch,
    GmailExt,
}

impl Capability {
    pub const fn name(self) -> &'static str {
        match self {
            Capability::Imap4Rev2 => "IMAP4REV2",
            Capability::StartTls => "STARTTLS",
            Capability::LoginDisabled => "LOGINDISABLED",
            Capability::SaslIr => "SASL-IR",
            Capability::Enable => "ENABLE",
            Capability::Utf8Accept => "UTF8=ACCEPT",
            Capability::CompressDeflate => "COMPRESS=DEFLATE",
            Capability::LiteralPlus => "LITERAL+",
            Capability::LiteralMinus => "LITERAL-",
            Capability::AuthPlain => "AUTH=PLAIN",
            Capability::AuthXoauth2 => "AUTH=XOAUTH2",
            Capability::AuthOauthBearer => "AUTH=OAUTHBEARER",
            Capability::ListExtended => "LIST-EXTENDED",
            Capability::ListStatus => "LIST-STATUS",
            Capability::SpecialUse => "SPECIAL-USE",
            Capability::Namespace => "NAMESPACE",
            Capability::Esearch => "ESEARCH",
            Capability::GmailExt => "X-GM-EXT-1",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Capabilities(BTreeSet<Box<str>>);

impl Capabilities {
    pub fn has(&self, capability: Capability) -> bool {
        self.0.contains(capability.name())
    }

    pub fn contains(&self, token: &str) -> bool {
        self.0.contains(token.to_ascii_uppercase().as_str())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn replace<'t>(&mut self, tokens: impl IntoIterator<Item = &'t str>) {
        self.0.clear();
        self.insert(tokens);
    }

    pub fn insert<'t>(&mut self, tokens: impl IntoIterator<Item = &'t str>) {
        self.0
            .extend(tokens.into_iter().map(|t| t.to_ascii_uppercase().into()));
    }
}

#[derive(Debug)]
pub struct CollectedResponse {
    pub line: StatusLine,
    pub untagged: Vec<Untagged>,
}

pub struct ImapClient {
    reader: BufReader<Stream>,
    tags: Tags,
    capabilities: Capabilities,
    greeting: Box<str>,
    host: String,
    closed: bool,
    utf8_accept: bool,
    logger: Logger,
    line: String,
    permit: Option<Permit>,
}

impl ImapClient {
    pub fn connect(
        connector: &Connector,
        host: &str,
        port: u16,
        mode: ConnectMode,
        logger: Logger,
    ) -> Result<ImapClient, ImapError> {
        let stream = match mode {
            ConnectMode::ImplicitTls => connector.connect_tls(host, port)?,
            ConnectMode::StartTls => connector.connect_starttls(host, port)?,
            ConnectMode::Plain => connector.connect_plain(host, port)?,
        };
        let mut client = ImapClient::over(stream, host, logger);
        client.read_greeting()?;
        client.refresh_capabilities()?;
        if mode == ConnectMode::StartTls {
            if !client.has(Capability::StartTls) {
                return Err(ImapError::Unsupported(
                    "server does not advertise STARTTLS but cleartext credentials are forbidden"
                        .into(),
                ));
            }
            client.starttls(connector)?;
            client.refresh_capabilities()?;
        }
        Ok(client)
    }

    fn over(stream: Stream, host: &str, logger: Logger) -> ImapClient {
        ImapClient {
            reader: BufReader::new(stream),
            tags: Tags::default(),
            capabilities: Capabilities::default(),
            greeting: Box::default(),
            host: host.to_owned(),
            closed: false,
            utf8_accept: false,
            logger,
            line: String::new(),
            permit: None,
        }
    }

    pub fn hold(&mut self, permit: Permit) {
        self.permit = Some(permit);
    }

    pub fn take_permit(&mut self) -> Option<Permit> {
        self.permit.take()
    }

    pub(crate) fn abandon(&mut self) {
        drop(self.reader.get_mut().take());
        self.closed = true;
    }

    fn read_response(&mut self) -> Result<Response, ImapError> {
        let response = Response::read(&mut Metered::new(&mut self.reader, self.permit.as_ref()));
        self.closed |= response.is_err();
        response
    }

    pub fn has(&self, capability: Capability) -> bool {
        self.capabilities.has(capability)
    }

    pub fn supports_namespace(&self) -> bool {
        self.has(Capability::Namespace) || self.has(Capability::Imap4Rev2)
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    pub fn greeting(&self) -> &str {
        &self.greeting
    }

    pub fn utf8_accept(&self) -> bool {
        self.utf8_accept
    }

    fn read_greeting(&mut self) -> Result<(), ImapError> {
        match self.read_response()? {
            Response::Untagged(Untagged::StatusLine(line))
                if matches!(line.status, Status::Ok | Status::PreAuth) =>
            {
                self.absorb_code(&line);
                self.greeting = line
                    .text
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(GREETING_MAX_CHARS)
                    .collect();
                Ok(())
            }
            Response::Untagged(Untagged::Bye(text)) => Err(ImapError::Bye(text)),
            other => Err(ImapError::Protocol(format!(
                "expected greeting, got {other:?}"
            ))),
        }
    }

    pub fn refresh_capabilities(&mut self) -> Result<(), ImapError> {
        self.run_collect(&Command::Capability)?;
        if self.capabilities.is_empty() {
            return Err(ImapError::Protocol(
                "server returned no CAPABILITY response".into(),
            ));
        }
        Ok(())
    }

    fn starttls(&mut self, connector: &Connector) -> Result<(), ImapError> {
        self.run_collect(&Command::StartTls)?;
        if self.reader.get_ref().is_tls() {
            return Err(ImapError::Protocol(
                "STARTTLS issued but stream already TLS".into(),
            ));
        }
        let stream = self.reader.get_mut().take();
        self.reader = BufReader::new(stream.upgrade_tls(connector, &self.host)?);
        Ok(())
    }

    pub fn enable(&mut self, extensions: &[&str]) -> Result<Vec<String>, ImapError> {
        if !self.has(Capability::Enable) {
            return Err(ImapError::Unsupported(
                "server does not advertise ENABLE".into(),
            ));
        }
        let mut enabled = Vec::new();
        for untagged in self.run_collect(&Command::Enable(extensions))?.untagged {
            if let Untagged::Enabled(exts) = untagged {
                enabled.extend(exts);
            }
        }
        if enabled
            .iter()
            .any(|e| e.eq_ignore_ascii_case(Capability::Utf8Accept.name()))
        {
            self.utf8_accept = true;
        }
        Ok(enabled)
    }

    pub fn compress_deflate(&mut self) -> Result<(), ImapError> {
        if !self.has(Capability::CompressDeflate) {
            return Err(ImapError::Unsupported(
                "server does not advertise COMPRESS=DEFLATE".into(),
            ));
        }
        self.run_collect(&Command::CompressDeflate)?;
        let primer = self.reader.buffer().to_vec();
        let stream = self.reader.get_mut().take();
        self.reader = BufReader::new(stream.compress(&primer));
        Ok(())
    }

    pub fn login(&mut self, user: &str, password: &str) -> Result<(), ImapError> {
        if self.has(Capability::LoginDisabled) {
            return Err(ImapError::Unsupported(
                "server advertises LOGINDISABLED".into(),
            ));
        }
        self.run_collect(&Command::Login { user, password })
            .map(drop)
            .map_err(ImapError::into_auth_failure)
    }

    pub fn authenticate(&mut self, payload: SaslPayload<'_>) -> Result<(), ImapError> {
        let mut sent = self.has(Capability::SaslIr);
        let tag = if sent {
            self.send(&Command::AuthenticateIr(payload))?
        } else {
            self.send(&Command::Authenticate(payload.mechanism()))?
        };
        let mut challenged = false;
        loop {
            match self.read_response()? {
                Response::Continuation(_) if sent => {
                    challenged = true;
                    let reply = payload.challenge_reply().as_bytes();
                    let mut line = Vec::with_capacity(reply.len() + CRLF.len());
                    line.extend_from_slice(reply);
                    line.extend_from_slice(CRLF);
                    self.write_all(&line)?;
                }
                Response::Continuation(_) => {
                    let response = payload.bytes();
                    let mut line =
                        Vec::with_capacity(STANDARD.encoded_len(response.len()) + CRLF.len());
                    STANDARD.encode_append(&response, &mut line);
                    line.extend_from_slice(CRLF);
                    self.write_all(&line)?;
                    sent = true;
                }
                Response::Tagged { tag: t, line } if t == tag => {
                    self.absorb_code(&line);
                    return match line.into_result() {
                        Ok(_) => Ok(()),
                        Err(ImapError::No(no)) if challenged => {
                            Err(ImapError::AuthFailed(no.to_string()))
                        }
                        Err(e) => Err(e.into_auth_failure()),
                    };
                }
                Response::Tagged { tag: other, .. } => {
                    self.closed = true;
                    return Err(ImapError::Protocol(format!(
                        "expected tag {tag}, got {other}"
                    )));
                }
                Response::Untagged(Untagged::Bye(text)) => {
                    self.closed = true;
                    return Err(ImapError::Bye(text));
                }
                Response::Untagged(Untagged::Capability(caps)) => {
                    self.capabilities.replace(caps.iter().map(String::as_str));
                }
                Response::Untagged(_) => {}
            }
        }
    }

    pub fn noop(&mut self) -> Result<CollectedResponse, ImapError> {
        self.run_collect(&Command::Noop)
    }

    pub fn logout(&mut self) -> Result<(), ImapError> {
        if self.closed {
            return Ok(());
        }
        let _ = self.run_collect(&Command::Logout);
        self.closed = true;
        Ok(())
    }

    pub fn run_streamed(
        &mut self,
        command: &Command<'_>,
        mut on_untagged: impl FnMut(Untagged),
    ) -> Result<StatusLine, ImapError> {
        let tag = self.send(command)?;
        let started = Instant::now();
        loop {
            match self.read_response()? {
                Response::Tagged { tag: t, line } if t == tag => {
                    self.absorb_code(&line);
                    if self.logger.enabled(Level::Method) {
                        let status = format!("{} {}", line.status, line.text);
                        self.logger
                            .trace_cmd("IMAP", &self.line, &status, started.elapsed());
                    }
                    return line.into_result();
                }
                Response::Tagged { tag: other, .. } => {
                    self.closed = true;
                    return Err(ImapError::Protocol(format!(
                        "expected tag {tag}, got {other}"
                    )));
                }
                Response::Untagged(Untagged::Bye(text)) => {
                    self.closed = true;
                    return Err(ImapError::Bye(text));
                }
                Response::Untagged(untagged) => {
                    if let Untagged::Capability(caps) = &untagged {
                        self.capabilities.replace(caps.iter().map(String::as_str));
                    }
                    on_untagged(untagged);
                }
                Response::Continuation(_) => {
                    self.closed = true;
                    return Err(ImapError::Protocol(
                        "unexpected continuation outside AUTHENTICATE".into(),
                    ));
                }
            }
        }
    }

    pub fn run_collect(&mut self, command: &Command<'_>) -> Result<CollectedResponse, ImapError> {
        let mut untagged = Vec::new();
        let line = self.run_streamed(command, |u| untagged.push(u))?;
        Ok(CollectedResponse { line, untagged })
    }

    fn send(&mut self, command: &Command<'_>) -> Result<String, ImapError> {
        if self.closed {
            return Err(ImapError::Disconnected);
        }
        self.line.clear();
        let _ = write!(self.line, "{command}");
        let tag = self.tags.issue();
        if Command::has_literal(&self.line)
            && !self.has(Capability::LiteralPlus)
            && !self.has(Capability::LiteralMinus)
        {
            return Err(ImapError::Unsupported(
                "command contains a non-ASCII literal but server does not advertise LITERAL+ or LITERAL-"
                    .into(),
            ));
        }
        let stream = self.reader.get_mut();
        stream.write_all(tag.as_bytes())?;
        stream.write_all(b" ")?;
        stream.write_all(self.line.as_bytes())?;
        stream.write_all(CRLF)?;
        stream.flush()?;
        Ok(tag)
    }

    fn absorb_code(&mut self, line: &StatusLine) {
        if line.code.as_deref() == Some("CAPABILITY")
            && let Some(args) = &line.code_args
        {
            self.capabilities.replace(args.split_ascii_whitespace());
        }
    }

    fn write_all(&mut self, bytes: &[u8]) -> Result<(), ImapError> {
        let stream = self.reader.get_mut();
        stream.write_all(bytes)?;
        stream.flush()?;
        Ok(())
    }
}

impl Drop for ImapClient {
    fn drop(&mut self) {
        let _ = self.logout();
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/imap/client/tests.rs"]
mod tests;
