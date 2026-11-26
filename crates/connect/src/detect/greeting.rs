/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use vandelay_engine::imap::client::ImapClient;
use vandelay_engine::imap::command::Command;
use vandelay_engine::imap::response::{Untagged, Value};
use vandelay_engine::logging::Logger;
use vandelay_engine::managesieve::client::SieveClient;
use vandelay_engine::net::stream::{Cleartext, ConnectMode, Connector};
use vandelay_engine::sync::cancel::Cancel;

use super::ProbeError;
use super::classify::{IdReply, JmapAccess};

const CAPABILITY_ID: &str = "ID";
const CAPABILITY_JMAPACCESS: &str = "JMAPACCESS";
const ID_NIL: Command<'static> = Command::Raw("ID NIL");
const POLL: Duration = Duration::from_millis(50);
const THREAD_NAME: &str = "detect-probe";
const MAX_BANNER: u64 = 2048;
const SMTP_CODE: usize = 3;
const SMTP_QUIT: &[u8] = b"QUIT\r\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapGreeting {
    pub text: Box<str>,
    pub jmap_access: JmapAccess,
    pub id: IdReply,
}

pub struct Dial<'a> {
    pub connector: &'a Connector,
    pub host: &'a str,
    pub port: u16,
    pub mode: ConnectMode,
    pub logger: Logger,
}

impl Dial<'_> {
    pub fn imap(self) -> Result<ImapGreeting, ProbeError> {
        let Dial {
            connector,
            host,
            port,
            mode,
            logger,
        } = self;
        let target = || format!("{host}:{port}");
        let mut client = ImapClient::connect(connector, host, port, mode, logger)
            .map_err(|error| ProbeError::transport(&target(), error))?;
        let jmap_access = match client.capabilities().contains(CAPABILITY_JMAPACCESS) {
            true => JmapAccess::Advertised,
            false => JmapAccess::Absent,
        };
        let id = match client.capabilities().contains(CAPABILITY_ID) {
            true => id_reply(&mut client),
            false => IdReply::Missing,
        };
        let text = client.greeting().into();
        let _ = client.logout();
        Ok(ImapGreeting {
            text,
            jmap_access,
            id,
        })
    }

    pub fn smtp(self) -> Result<Box<str>, ProbeError> {
        let Dial {
            connector,
            host,
            port,
            ..
        } = self;
        let failed =
            |error: &dyn fmt::Display| ProbeError::transport(&format!("{host}:{port}"), error);
        let stream = connector
            .connect_plain(host, port)
            .map_err(|error| failed(&error))?;
        let mut reader = BufReader::new(stream.take(MAX_BANNER));
        let mut banner = String::new();
        let mut line = Vec::new();
        loop {
            line.clear();
            if reader
                .read_until(b'\n', &mut line)
                .map_err(|error| failed(&error))?
                == 0
            {
                break;
            }
            let text = String::from_utf8_lossy(line.trim_ascii_end());
            let (more, rest) = match text.split_at_checked(SMTP_CODE) {
                Some((code, rest)) if code.bytes().all(|byte| byte.is_ascii_digit()) => {
                    match rest.strip_prefix('-') {
                        Some(rest) => (true, rest),
                        None => (false, rest.strip_prefix(' ').unwrap_or(rest)),
                    }
                }
                _ => (false, &*text),
            };
            if !banner.is_empty() && !rest.is_empty() {
                banner.push(' ');
            }
            banner.push_str(rest);
            if !more {
                break;
            }
        }
        let _ = reader.into_inner().into_inner().write_all(SMTP_QUIT);
        Ok(banner.into_boxed_str())
    }

    pub fn sieve(self) -> Result<Option<Box<str>>, ProbeError> {
        let Dial {
            connector,
            host,
            port,
            mode,
            logger,
        } = self;
        let mut client =
            SieveClient::connect(connector, host, port, mode, Cleartext::Allow, logger)
                .map_err(|error| ProbeError::transport(&format!("{host}:{port}"), error))?;
        let implementation = client
            .capabilities()
            .implementation
            .as_deref()
            .map(Box::from);
        client.logout();
        Ok(implementation)
    }
}

fn id_reply(client: &mut ImapClient) -> IdReply {
    let Ok(response) = client.run_collect(&ID_NIL) else {
        return IdReply::Missing;
    };
    response
        .untagged
        .iter()
        .find_map(|untagged| match untagged {
            Untagged::Id(Value::Nil) => Some(IdReply::Nil),
            Untagged::Id(Value::List(_)) => Some(IdReply::Fields),
            _ => None,
        })
        .unwrap_or(IdReply::Missing)
}

pub fn bounded<T: Send + 'static>(
    target: &str,
    cancel: &Cancel,
    deadline: Duration,
    probe: impl FnOnce() -> Result<T, ProbeError> + Send + 'static,
) -> Result<T, ProbeError> {
    let (sender, receiver) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name(THREAD_NAME.into())
        .spawn(move || {
            let _ = sender.send(probe());
        })
        .map_err(|error| ProbeError::transport(target, error))?;
    let started = Instant::now();
    loop {
        match receiver.recv_timeout(POLL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ProbeError::transport(target, THREAD_NAME));
            }
            Err(RecvTimeoutError::Timeout) => {
                cancel.poll().map_err(|_| ProbeError::Cancelled)?;
                if started.elapsed() >= deadline {
                    return Err(ProbeError::Deadline {
                        target: target.into(),
                        seconds: deadline.as_secs(),
                    });
                }
            }
        }
    }
}
