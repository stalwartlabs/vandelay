/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cmp::Reverse;
#[cfg(unix)]
use std::fs;
use std::io::{self, Read, Write};
use std::mem;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use hickory_proto::op::{Edns, Message, MessageType, Query, ResponseCode};
use hickory_proto::rr::{Name, RData, Record, RecordType};
use smallvec::SmallVec;
use vandelay_engine::sync::cancel::Cancel;

pub mod resolv;

pub use resolv::{MAX_NAMESERVERS, ResolvConf};

const DNS_PORT: u16 = 53;
const UDP_PAYLOAD: u16 = 1232;
const UDP_BUFFER: usize = 4096;
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const RESOLV_CONF: &str = "/etc/resolv.conf";

#[derive(Debug, thiserror::Error)]
pub enum DnsError {
    #[error("invalid domain name {0:?}")]
    Name(Box<str>),

    #[error("{RESOLV_CONF}: {0}")]
    Config(io::Error),

    #[error("no nameserver is known on this platform")]
    Unsupported,

    #[error("nameserver {server}: {error}")]
    Transport {
        server: SocketAddr,
        error: io::Error,
    },

    #[error("nameserver {server}: malformed response")]
    Malformed { server: SocketAddr },

    #[error("nameserver {server}: {code}")]
    Failed {
        server: SocketAddr,
        code: ResponseCode,
    },

    #[error("cancelled")]
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    Imaps,
    Submissions,
    Caldavs,
    Carddavs,
    Jmap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mx {
    pub preference: u16,
    pub exchange: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Srv {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolver {
    servers: SmallVec<[SocketAddr; MAX_NAMESERVERS]>,
    timeout: Duration,
    attempts: u8,
}

impl Service {
    pub const ALL: &[Service] = &[
        Service::Imaps,
        Service::Submissions,
        Service::Caldavs,
        Service::Carddavs,
        Service::Jmap,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Service::Imaps => "_imaps._tcp",
            Service::Submissions => "_submissions._tcp",
            Service::Caldavs => "_caldavs._tcp",
            Service::Carddavs => "_carddavs._tcp",
            Service::Jmap => "_jmap._tcp",
        }
    }
}

impl Resolver {
    #[cfg(unix)]
    pub fn system() -> Result<Resolver, DnsError> {
        match fs::read_to_string(RESOLV_CONF) {
            Ok(text) => Ok(Resolver::from_conf(&ResolvConf::parse(&text))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Ok(Resolver::from_conf(&ResolvConf::parse("")))
            }
            Err(error) => Err(DnsError::Config(error)),
        }
    }

    #[cfg(not(unix))]
    pub fn system() -> Result<Resolver, DnsError> {
        Err(DnsError::Unsupported)
    }

    pub fn from_conf(conf: &ResolvConf) -> Resolver {
        Resolver {
            servers: conf
                .nameservers
                .iter()
                .map(|&address| SocketAddr::new(address, DNS_PORT))
                .collect(),
            timeout: conf.timeout.min(PROBE_TIMEOUT),
            attempts: conf.attempts,
        }
    }

    pub fn new(servers: &[SocketAddr], timeout: Duration, attempts: u8) -> Resolver {
        Resolver {
            servers: servers.iter().copied().take(MAX_NAMESERVERS).collect(),
            timeout,
            attempts,
        }
    }

    pub fn mx(&self, domain: &str, cancel: &Cancel) -> Result<Vec<Mx>, DnsError> {
        let mut found: Vec<Mx> = self
            .lookup(domain, RecordType::MX, cancel)?
            .into_iter()
            .filter_map(|record| match record.data {
                RData::MX(mx) => Some(Mx {
                    preference: mx.preference,
                    exchange: mx.exchange.to_ascii().into_boxed_str(),
                }),
                _ => None,
            })
            .collect();
        found
            .sort_unstable_by(|a, b| (a.preference, &a.exchange).cmp(&(b.preference, &b.exchange)));
        Ok(found)
    }

    pub fn srv(
        &self,
        service: Service,
        domain: &str,
        cancel: &Cancel,
    ) -> Result<Vec<Srv>, DnsError> {
        let label = service.label();
        let mut name = String::with_capacity(label.len() + 1 + domain.len());
        name.push_str(label);
        name.push('.');
        name.push_str(domain);
        let mut found: Vec<Srv> = self
            .lookup(&name, RecordType::SRV, cancel)?
            .into_iter()
            .filter_map(|record| match record.data {
                RData::SRV(srv) => Some(Srv {
                    priority: srv.priority,
                    weight: srv.weight,
                    port: srv.port,
                    target: srv.target.to_ascii().into_boxed_str(),
                }),
                _ => None,
            })
            .collect();
        found.sort_unstable_by(|a, b| {
            (a.priority, Reverse(a.weight), &a.target).cmp(&(
                b.priority,
                Reverse(b.weight),
                &b.target,
            ))
        });
        Ok(found)
    }

    pub fn txt(&self, domain: &str, cancel: &Cancel) -> Result<Vec<Box<str>>, DnsError> {
        Ok(self
            .lookup(domain, RecordType::TXT, cancel)?
            .into_iter()
            .filter_map(|record| match record.data {
                RData::TXT(txt) => {
                    let mut text =
                        String::with_capacity(txt.txt_data.iter().map(|part| part.len()).sum());
                    for part in &txt.txt_data {
                        text.push_str(&String::from_utf8_lossy(part));
                    }
                    Some(text.into_boxed_str())
                }
                _ => None,
            })
            .collect())
    }

    fn lookup(
        &self,
        domain: &str,
        kind: RecordType,
        cancel: &Cancel,
    ) -> Result<Vec<Record>, DnsError> {
        let mut name = Name::from_utf8(domain).map_err(|_| DnsError::Name(domain.into()))?;
        name.set_fqdn(true);
        let mut query = Message::query();
        query.metadata.recursion_desired = true;
        query.add_query(Query::query(name, kind));
        let mut edns = Edns::new();
        edns.set_max_payload(UDP_PAYLOAD);
        query.set_edns(edns);
        let request = query.to_vec().map_err(|_| DnsError::Name(domain.into()))?;
        let mut last = DnsError::Unsupported;
        for _ in 0..self.attempts.max(1) {
            for &server in &self.servers {
                cancel.poll().map_err(|_| DnsError::Cancelled)?;
                match self.exchange(server, &query, &request) {
                    Ok(response) => match response.metadata.response_code {
                        ResponseCode::NoError | ResponseCode::NXDomain => {
                            return Ok(response.answers);
                        }
                        code => last = DnsError::Failed { server, code },
                    },
                    Err(error) => last = error,
                }
            }
        }
        Err(last)
    }

    fn exchange(
        &self,
        server: SocketAddr,
        query: &Message,
        request: &[u8],
    ) -> Result<Message, DnsError> {
        let response = self.udp(server, query, request)?;
        match response.metadata.truncation {
            true => self.tcp(server, query, request),
            false => Ok(response),
        }
    }

    fn udp(
        &self,
        server: SocketAddr,
        query: &Message,
        request: &[u8],
    ) -> Result<Message, DnsError> {
        let transport = |error| DnsError::Transport { server, error };
        let local = match server {
            SocketAddr::V4(_) => SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            SocketAddr::V6(_) => SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
        };
        let socket = UdpSocket::bind(local).map_err(transport)?;
        socket.connect(server).map_err(transport)?;
        socket.send(request).map_err(transport)?;
        let deadline = Instant::now() + self.timeout;
        let mut buffer = [0u8; UDP_BUFFER];
        loop {
            socket
                .set_read_timeout(Some(remaining(deadline).map_err(transport)?))
                .map_err(transport)?;
            let received = socket.recv(&mut buffer).map_err(transport)?;
            if let Some(response) = buffer
                .get(..received)
                .and_then(|datagram| Message::from_vec(datagram).ok())
                .filter(|response| answers(query, response))
            {
                return Ok(response);
            }
        }
    }

    fn tcp(
        &self,
        server: SocketAddr,
        query: &Message,
        request: &[u8],
    ) -> Result<Message, DnsError> {
        let transport = |error| DnsError::Transport { server, error };
        let deadline = Instant::now() + self.timeout;
        let length = u16::try_from(request.len()).map_err(|_| DnsError::Malformed { server })?;
        let mut stream = TcpStream::connect_timeout(&server, self.timeout).map_err(transport)?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(transport)?;
        let mut framed = Vec::with_capacity(request.len() + 2);
        framed.extend_from_slice(&length.to_be_bytes());
        framed.extend_from_slice(request);
        stream.write_all(&framed).map_err(transport)?;
        let mut prefix = [0u8; 2];
        read_by(&mut stream, &mut prefix, deadline).map_err(transport)?;
        let mut body = vec![0u8; usize::from(u16::from_be_bytes(prefix))];
        read_by(&mut stream, &mut body, deadline).map_err(transport)?;
        Message::from_vec(&body)
            .ok()
            .filter(|response| answers(query, response))
            .ok_or(DnsError::Malformed { server })
    }
}

fn answers(query: &Message, response: &Message) -> bool {
    response.metadata.id == query.metadata.id
        && response.metadata.message_type == MessageType::Response
        && response.queries == query.queries
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
}

fn read_by(stream: &mut TcpStream, mut buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
    while !buffer.is_empty() {
        stream.set_read_timeout(Some(remaining(deadline)?))?;
        match stream.read(buffer) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(read) => buffer = mem::take(&mut buffer).get_mut(read..).unwrap_or_default(),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/connect/src/detect/dns/tests.rs"]
mod tests;
