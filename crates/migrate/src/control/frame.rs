/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant};

use memchr::memchr;
use serde::{Deserialize, Serialize};

use crate::flow::api::{Actor, PROTOCOL_VERSION, Request};
use crate::project::runner_file::{ControlNonce, ControlProof, ControlToken};

use super::EventFilter;

pub const MAX_CONTROL_CLIENTS: usize = 32;
pub const MAX_PENDING_CLIENTS: usize = 8;
pub const PREAMBLE_MAX: usize = 256;
pub const PREAMBLE_DEADLINE: Duration = Duration::from_secs(5);
pub const FRAME_MAX: usize = 16 * 1024 * 1024;
pub const IDLE: Duration = Duration::from_secs(60);
pub(crate) const READ_BUFFER: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    Until(Instant),
    Idle(Duration),
    Forever,
    Current,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Line {
    Complete,
    Closed,
    TooLong,
}

pub(crate) fn read_line(
    reader: &mut BufReader<TcpStream>,
    cap: usize,
    wait: Wait,
    line: &mut Vec<u8>,
) -> io::Result<Line> {
    line.clear();
    match wait {
        Wait::Idle(idle) => reader.get_ref().set_read_timeout(Some(idle))?,
        Wait::Forever => reader.get_ref().set_read_timeout(None)?,
        Wait::Until(_) | Wait::Current => {}
    }
    loop {
        if let Wait::Until(deadline) = wait {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            reader.get_ref().set_read_timeout(Some(left))?;
        }
        let available = match reader.fill_buf() {
            Ok([]) => return Ok(Line::Closed),
            Ok(available) => available,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        let (taken, complete) =
            match memchr(b'\n', available).and_then(|end| available.split_at_checked(end)) {
                Some((taken, _)) => (taken, true),
                None => (available, false),
            };
        if line.len() + taken.len() > cap {
            return Ok(Line::TooLong);
        }
        line.extend_from_slice(taken);
        let used = taken.len() + usize::from(complete);
        reader.consume(used);
        if complete {
            return Ok(Line::Complete);
        }
    }
}

#[derive(Debug)]
pub(crate) struct StreamCloser(pub TcpStream);

impl Drop for StreamCloser {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}

pub(crate) fn push_line(out: &mut Vec<u8>, value: &impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(io::Error::from)?;
    out.push(b'\n');
    Ok(())
}

pub(crate) fn write_lines(stream: &mut TcpStream, out: &[u8]) -> io::Result<()> {
    stream.write_all(out)?;
    stream.flush()
}

#[derive(Serialize)]
pub(crate) struct PreambleOut<'a> {
    pub token: &'a ControlToken,
    pub protocol: u32,
    pub nonce: &'a ControlNonce,
}

impl<'a> PreambleOut<'a> {
    pub fn new(token: &'a ControlToken, nonce: &'a ControlNonce) -> PreambleOut<'a> {
        PreambleOut {
            token,
            protocol: PROTOCOL_VERSION,
            nonce,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preamble<'a> {
    #[serde(borrow)]
    token: &'a str,
    protocol: u32,
    #[serde(borrow)]
    nonce: &'a str,
}

impl Preamble<'_> {
    pub fn admit(line: &[u8], token: &ControlToken) -> Option<ControlNonce> {
        let Preamble {
            token: presented,
            protocol,
            nonce,
        } = serde_json::from_slice(line).ok()?;
        let admitted = protocol == PROTOCOL_VERSION
            && ControlToken::parse(presented)
                .is_some_and(|presented| token.verify(presented.as_bytes()));
        if !admitted {
            return None;
        }
        ControlNonce::parse(nonce)
    }
}

#[derive(Serialize)]
pub(crate) struct ProofOut {
    pub proof: ControlProof,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Proof<'a> {
    #[serde(borrow)]
    proof: &'a str,
}

impl Proof<'_> {
    pub fn proves(line: &[u8], token: &ControlToken, nonce: &ControlNonce) -> bool {
        serde_json::from_slice::<Proof<'_>>(line)
            .ok()
            .and_then(|Proof { proof }| ControlProof::parse(proof))
            .is_some_and(|proof| token.proves(nonce, &proof))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubscribeFrame {
    pub filter: EventFilter,
    pub after: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Subscribed {
    pub subscribed: Registered,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registered {
    pub seq: u64,
}

impl Subscribed {
    pub fn at(seq: u64) -> Subscribed {
        Subscribed {
            subscribed: Registered { seq },
        }
    }
}

#[derive(Serialize)]
pub(crate) struct RequestOut<'a> {
    pub actor: &'a Actor,
    pub request: &'a Request,
}

#[derive(Serialize)]
pub(crate) struct SubscribeOut<'a> {
    pub subscribe: &'a SubscribeFrame,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FrameIn {
    actor: Option<Actor>,
    request: Option<Request>,
    subscribe: Option<SubscribeFrame>,
}

#[derive(Debug)]
pub(crate) enum Frame {
    Request { actor: Actor, request: Request },
    Subscribe(SubscribeFrame),
}

impl Frame {
    pub fn parse(line: &[u8]) -> Option<Frame> {
        match serde_json::from_slice(line).ok()? {
            FrameIn {
                actor: Some(actor),
                request: Some(request),
                subscribe: None,
            } => Some(Frame::Request { actor, request }),
            FrameIn {
                actor: None,
                request: None,
                subscribe: Some(subscribe),
            } => Some(Frame::Subscribe(subscribe)),
            FrameIn { .. } => None,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/control/frame/tests.rs"]
mod tests;
