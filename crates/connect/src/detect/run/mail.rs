/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::Instant;

use smallvec::SmallVec;
use vandelay_engine::imap::session::IMAP;
use vandelay_engine::managesieve::session::SIEVE;
use vandelay_engine::net::stream::{ConnectMode, Connector};
use vandelay_engine::sync::cancel::Cancelled;

use super::{
    Candidate, Dns, HOST_PREFIXES, MAX_HOSTS, NO_BANNER, NO_GREETING, NO_IMPLEMENTATION,
    NO_SUBMISSION, Run, Secure, host_name, prefixed,
};
use crate::detect::autoconfig::{Socket, TcpServer};
use crate::detect::classify::Hint;
use crate::detect::greeting::{self, Dial};
use crate::detect::report::{DetectedField, Outcome};
use crate::detect::{Confidence, Evidence, Probe, ProbeError};

impl Run<'_> {
    pub(super) fn imap(
        &mut self,
        domain: &str,
        dns: &Dns,
        published: Option<&(TcpServer, u16)>,
    ) -> Result<Option<Box<str>>, Cancelled> {
        let mut candidates: SmallVec<[Candidate; MAX_HOSTS]> = SmallVec::new();
        if let Some((server, index)) = published {
            candidates.push(Candidate {
                host: server.host.clone(),
                endpoint: Some((server.port, server.socket)),
                confidence: Confidence::High,
                evidence: Some(*index),
            });
        }
        if let Some((srv, index)) = &dns.imaps {
            Candidate {
                host: host_name(&srv.target).into(),
                endpoint: Some((srv.port, Socket::Tls)),
                confidence: Confidence::High,
                evidence: Some(*index),
            }
            .push_unique(&mut candidates);
        }
        if !dns.cloud {
            if let Some((host, index)) = &dns.mx {
                Candidate::guessed(host.clone(), Some(*index)).push_unique(&mut candidates);
            }
            for prefix in HOST_PREFIXES {
                let host = prefixed(prefix, domain).into_boxed_str();
                Candidate::guessed(host, None).push_unique(&mut candidates);
            }
        }
        let connector = match Connector::new(&self.cx.tls) {
            Ok(connector) => Arc::new(connector.with_timeouts(self.endpoints.greeting_timeouts())),
            Err(error) => {
                self.record(
                    Probe::ImapGreeting,
                    domain,
                    Instant::now(),
                    Outcome::failed(error),
                );
                return Ok(None);
            }
        };
        let mut target = String::new();
        for candidate in candidates {
            let attempts: SmallVec<[(u16, ConnectMode); 2]> = match candidate.endpoint {
                Some((port, socket)) => SmallVec::from_slice(&[(port, socket.connect_mode())]),
                None => SmallVec::from_slice(&[
                    (self.endpoints.imaps_port, ConnectMode::ImplicitTls),
                    (self.endpoints.imap_port, ConnectMode::Plain),
                ]),
            };
            for (port, mode) in attempts {
                self.cx.cancel.poll()?;
                target.clear();
                let _ = write!(target, "{}:{port}", candidate.host);
                let started = Instant::now();
                let found = {
                    let connector = Arc::clone(&connector);
                    let host = candidate.host.clone();
                    let logger = self.cx.logger.clone();
                    greeting::bounded(
                        &target,
                        self.cx.cancel,
                        self.endpoints.deadline,
                        move || {
                            Dial {
                                connector: &connector,
                                host: &host,
                                port,
                                mode,
                                logger,
                            }
                            .imap()
                        },
                    )
                };
                let found = match found {
                    Ok(found) => found,
                    Err(ProbeError::Cancelled) => return Err(Cancelled),
                    Err(error) => {
                        self.record(
                            Probe::ImapGreeting,
                            &target,
                            started,
                            Outcome::failed(error.reason()),
                        );
                        continue;
                    }
                };
                let index = self.record(
                    Probe::ImapGreeting,
                    &target,
                    started,
                    Outcome::ok_or(&found.text, NO_GREETING),
                );
                self.hints
                    .extend(Hint::from_imap_greeting(&found.text, found.jmap_access));
                if let Some(evidence) = Evidence::migration_proxy(found.id, found.jmap_access) {
                    self.migration_proxy = Some(evidence);
                }
                if let Some(url) = Secure::of(mode).service_url(&IMAP, &candidate.host, port) {
                    let evidence = candidate.evidence.into_iter().chain([index]).collect();
                    self.field(DetectedField::ImapUrl, url, candidate.confidence, evidence);
                }
                return Ok(Some(candidate.host));
            }
        }
        Ok(None)
    }

    pub(super) fn smtp(&mut self, host: &str) -> Result<(), Cancelled> {
        let connector = match Connector::new(&self.cx.tls) {
            Ok(connector) => connector.with_timeouts(self.endpoints.greeting_timeouts()),
            Err(error) => {
                self.record(
                    Probe::SmtpGreeting,
                    host,
                    Instant::now(),
                    Outcome::failed(error),
                );
                return Ok(());
            }
        };
        self.cx.cancel.poll()?;
        let port = self.endpoints.smtp_port;
        let mut target = String::with_capacity(host.len() + 6);
        let _ = write!(target, "{host}:{port}");
        let started = Instant::now();
        let banner = {
            let host: Box<str> = host.into();
            let logger = self.cx.logger.clone();
            greeting::bounded(
                &target,
                self.cx.cancel,
                self.endpoints.deadline,
                move || {
                    Dial {
                        connector: &connector,
                        host: &host,
                        port,
                        mode: ConnectMode::Plain,
                        logger,
                    }
                    .smtp()
                },
            )
        };
        let outcome = match banner {
            Ok(banner) => {
                self.hints.extend(Hint::from_smtp_banner(&banner));
                Outcome::ok_or(&banner, NO_BANNER)
            }
            Err(ProbeError::Cancelled) => return Err(Cancelled),
            Err(error) => {
                let mut detail = String::with_capacity(NO_SUBMISSION.len() + 64);
                let _ = write!(detail, "{NO_SUBMISSION} ({})", error.reason());
                Outcome::absent(&detail)
            }
        };
        self.record(Probe::SmtpGreeting, &target, started, outcome);
        Ok(())
    }

    pub(super) fn sieve(
        &mut self,
        host: &str,
        port: u16,
        socket: Socket,
        evidence: Option<u16>,
    ) -> Result<(), Cancelled> {
        self.cx.cancel.poll()?;
        let mode = socket.connect_mode();
        let mut target = String::with_capacity(host.len() + 6);
        let _ = write!(target, "{host}:{port}");
        let started = Instant::now();
        let connector = Connector::new(&self.cx.tls)
            .map_err(|error| ProbeError::transport(&target, error))
            .map(|connector| connector.with_timeouts(self.endpoints.greeting_timeouts()))
            .and_then(|connector| {
                let host: Box<str> = host.into();
                let logger = self.cx.logger.clone();
                greeting::bounded(
                    &target,
                    self.cx.cancel,
                    self.endpoints.deadline,
                    move || {
                        Dial {
                            connector: &connector,
                            host: &host,
                            port,
                            mode,
                            logger,
                        }
                        .sieve()
                    },
                )
            });
        match connector {
            Err(ProbeError::Cancelled) => return Err(Cancelled),
            Ok(implementation) => {
                let index = self.record(
                    Probe::SieveImplementation,
                    &target,
                    started,
                    Outcome::ok_or(implementation.as_deref().unwrap_or(""), NO_IMPLEMENTATION),
                );
                self.hints
                    .extend(implementation.as_deref().and_then(Hint::from_sieve));
                if let Some(url) = Secure::of(mode).service_url(&SIEVE, host, port) {
                    let evidence = evidence.into_iter().chain([index]).collect();
                    self.field(DetectedField::SieveUrl, url, Confidence::Medium, evidence);
                }
            }
            Err(error) => {
                self.record(
                    Probe::SieveImplementation,
                    &target,
                    started,
                    Outcome::failed(error.reason()),
                );
            }
        }
        Ok(())
    }
}
