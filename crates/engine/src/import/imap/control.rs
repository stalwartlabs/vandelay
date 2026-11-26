/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use crate::error::Error;
use crate::imap::client::{CollectedResponse, ImapClient};
use crate::imap::command::Command;
use crate::imap::error::ImapError;
use crate::imap::name::NameEncoding;
use crate::imap::response::Untagged;
use crate::imap::session::ImapSession;
use crate::logging::Logger;
use crate::net::backoff::{BackoffState, Fault, RetryError};
use crate::net::http::RetryStats;

use super::fetch::FetchAttrs;
use super::folders::{NamespacePrefixes, ResolvedFolder};
use super::messages::{MessageCount, UidSearch};
use super::pool::FetchJob;

struct InlineFetch<'c> {
    client: &'c mut ImapClient,
    selected: bool,
    forwarded: Vec<u32>,
    failed: Option<Error>,
}

pub(super) struct Control {
    client: ImapClient,
    session: Arc<ImapSession>,
    max_retries: u32,
    backoff: BackoffState,
    logger: Logger,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Selected {
    pub uidvalidity: u32,
    pub uidnext: u32,
    pub count: MessageCount,
}

#[derive(Clone, Copy)]
enum SelectCode {
    UidValidity,
    UidNext,
}

impl Selected {
    pub(super) fn from_response(resp: &CollectedResponse) -> Selected {
        let mut out = Selected::default();
        out.count.observe(&resp.untagged);
        for u in &resp.untagged {
            let Untagged::StatusLine(line) = u else {
                continue;
            };
            let (Some(code), Some(args)) = (&line.code, &line.code_args) else {
                continue;
            };
            let slot = match hashify::map!(code.as_bytes(), SelectCode,
                "UIDVALIDITY" => SelectCode::UidValidity,
                "UIDNEXT" => SelectCode::UidNext,
            ) {
                Some(SelectCode::UidValidity) => &mut out.uidvalidity,
                Some(SelectCode::UidNext) => &mut out.uidnext,
                None => continue,
            };
            if let Ok(n) = args.parse() {
                *slot = n;
            }
        }
        out
    }
}

impl Control {
    pub fn new(
        client: ImapClient,
        session: Arc<ImapSession>,
        max_retries: u32,
        backoff: BackoffState,
    ) -> Control {
        let logger = session.logger().clone();
        Control {
            client,
            session,
            max_retries,
            backoff,
            logger,
        }
    }

    pub fn client(&self) -> &ImapClient {
        &self.client
    }

    pub fn name_encoding(&self) -> NameEncoding {
        self.client.name_encoding()
    }

    pub fn stats(&self) -> RetryStats {
        self.backoff.stats()
    }

    pub fn run_collect(&mut self, command: &Command<'_>) -> Result<CollectedResponse, Error> {
        let session = &self.session;
        let logger = &self.logger;
        self.backoff
            .run(
                self.max_retries,
                &mut self.client,
                |client| client.run_collect(command),
                |client, _| {
                    session.reconnect(client)?;
                    logger.info(format_args!("Reconnected the IMAP control connection"));
                    Ok(())
                },
                |_| {},
            )
            .map_err(|e| match e {
                RetryError::Reconnect(ImapError::Cancelled(_)) => Error::Cancelled,
                RetryError::Exhausted {
                    error,
                    fault: Fault::TransportDrop,
                } => Error::Connection(format!("control connection lost: {error}")),
                RetryError::Exhausted { error, .. } => Error::Partial(format!(
                    "{:?}: {error} (max retries exhausted)",
                    command.to_string()
                )),
                RetryError::Fatal(error) => {
                    Error::Partial(format!("{:?}: {error}", command.to_string()))
                }
                RetryError::Reconnect(error) => {
                    Error::Connection(format!("control reconnect failed: {error}"))
                }
            })
    }

    pub fn select(&mut self, folder: &ResolvedFolder) -> Result<Selected, Error> {
        self.run_collect(&Command::Examine(&folder.wire_name))
            .map(|resp| Selected::from_response(&resp))
    }

    pub fn noop(&mut self) {
        let _ = self.run_collect(&Command::Noop);
    }

    pub fn uids(&mut self, count: &mut MessageCount) -> Result<Vec<u32>, ImapError> {
        let session = &self.session;
        self.backoff
            .run(
                self.max_retries,
                &mut self.client,
                |client| UidSearch::all(client, count),
                |client, _| {
                    session.reconnect(client)?;
                    Ok(())
                },
                |_| {},
            )
            .map_err(RetryError::into_inner)
    }

    pub fn fetch(
        &mut self,
        job: &mut FetchJob,
        sink: &mut dyn FnMut(FetchAttrs) -> Result<(), Error>,
    ) -> Result<Result<(), ImapError>, Error> {
        let session = &self.session;
        let mut target = InlineFetch {
            client: &mut self.client,
            selected: false,
            forwarded: Vec::new(),
            failed: None,
        };
        let result = self.backoff.run(
            self.max_retries,
            &mut target,
            |t| {
                if t.failed.is_some() || job.forget(&mut t.forwarded) {
                    return Ok(());
                }
                if !t.selected {
                    job.examine(t.client)?;
                    t.selected = true;
                }
                let failed = &mut t.failed;
                job.stream(t.client, &mut t.forwarded, session.cancel(), |attrs| {
                    if failed.is_none()
                        && let Err(e) = sink(attrs)
                    {
                        *failed = Some(e);
                    }
                })
            },
            |t, _| {
                session.reconnect(t.client)?;
                t.selected = false;
                Ok(())
            },
            |_| {},
        );
        if let Some(e) = target.failed {
            return Err(e);
        }
        let answered = job.forget(&mut target.forwarded);
        match result {
            Ok(()) => Ok(Ok(())),
            Err(_) if answered => Ok(Ok(())),
            Err(RetryError::Exhausted {
                error,
                fault: Fault::TransportDrop,
            }) => Err(Error::Connection(format!(
                "control connection lost: {error}"
            ))),
            Err(RetryError::Reconnect(ImapError::Cancelled(c))) => Ok(Err(ImapError::Cancelled(c))),
            Err(RetryError::Reconnect(error)) => Err(Error::Connection(format!(
                "control reconnect failed: {error}"
            ))),
            Err(e) => Ok(Err(e.into_inner())),
        }
    }

    pub fn namespaces(&mut self) -> Result<Option<NamespacePrefixes>, Error> {
        if !self.client.supports_namespace() {
            return Ok(None);
        }
        NamespacePrefixes::from_untagged(self.run_collect(&Command::Namespace)?.untagged)
            .map(Some)
            .ok_or_else(|| Error::Partial("NAMESPACE returned no namespace list".into()))
    }

    pub fn logout(&mut self) {
        let _ = self.client.logout();
    }
}
