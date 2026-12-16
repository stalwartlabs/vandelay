/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};

use crate::error::Error;
use crate::imap::client::ImapClient;
use crate::imap::command::{Command, UidSet};
use crate::imap::error::ImapError;
use crate::imap::retry::Disposition;
use crate::imap::session::ImapSession;
use crate::net::backoff::BackoffState;
use crate::net::budget::Permit;
use crate::sync::cancel::{Cancel, CancelLevel, Cancelled};

use super::control::{Control, Selected};
use super::fetch::FetchAttrs;

pub const MAX_IMAP_CONNECTIONS: usize = 8;

const EVENTS_PER_WORKER: usize = 2;

pub const FETCH_ITEMS: &[&str] = &["UID", "FLAGS", "INTERNALDATE", "RFC822.SIZE", "BODY.PEEK[]"];

pub struct FetchJob {
    pub folder: Arc<str>,
    pub wire_name: Arc<str>,
    pub uidvalidity: u32,
    pub items: &'static [&'static str],
    pub uids: Vec<u32>,
}

impl FetchJob {
    pub(super) fn examine(&self, client: &mut ImapClient) -> Result<(), ImapError> {
        let resp = client.run_collect(&Command::Examine(&self.wire_name))?;
        match Selected::from_response(&resp).uidvalidity {
            found if found == self.uidvalidity => Ok(()),
            found => Err(ImapError::UidValidity {
                expected: self.uidvalidity,
                found,
            }),
        }
    }

    pub(super) fn forget(&mut self, forwarded: &mut Vec<u32>) -> bool {
        if !forwarded.is_empty() {
            forwarded.sort_unstable();
            self.uids
                .retain(|uid| forwarded.binary_search(uid).is_err());
            forwarded.clear();
        }
        self.uids.is_empty()
    }

    pub(super) fn stream(
        &self,
        client: &mut ImapClient,
        forwarded: &mut Vec<u32>,
        cancel: &Cancel,
        mut deliver: impl FnMut(FetchAttrs),
    ) -> Result<(), ImapError> {
        let set = UidSet::from_sorted(&self.uids);
        let first = forwarded.len();
        let mut bodiless: Vec<u32> = Vec::new();
        client.run_streamed(
            &Command::UidFetch {
                set: &set,
                items: self.items,
            },
            |u| {
                if cancel.level() == CancelLevel::Abort {
                    return;
                }
                let Some(attrs) = FetchAttrs::from_untagged(u) else {
                    return;
                };
                let Some(uid) = attrs.uid.filter(|uid| self.uids.binary_search(uid).is_ok()) else {
                    return;
                };
                if attrs.body.is_some() {
                    forwarded.push(uid);
                    deliver(attrs);
                } else {
                    bodiless.push(uid);
                }
            },
        )?;
        if bodiless.is_empty() || cancel.level() == CancelLevel::Abort {
            return Ok(());
        }
        bodiless.sort_unstable();
        bodiless.dedup();
        let streamed = forwarded.len();
        for uid in bodiless {
            if !forwarded
                .get(first..streamed)
                .unwrap_or_default()
                .contains(&uid)
            {
                forwarded.push(uid);
                deliver(FetchAttrs {
                    uid: Some(uid),
                    ..FetchAttrs::default()
                });
            }
        }
        Ok(())
    }
}

pub struct ChunkDone {
    pub folder: Arc<str>,
    pub unanswered: usize,
    pub outcome: Result<(), ImapError>,
}

enum FetchEvent {
    Item(FetchAttrs),
    ChunkDone(ChunkDone),
}

pub struct WorkerArgs {
    pub session: Arc<ImapSession>,
    pub max_retries: u32,
    pub backoff: BackoffState,
}

pub struct WorkerPool {
    args: Arc<WorkerArgs>,
    cap: usize,
    job_tx: Sender<FetchJob>,
    job_rx: Receiver<FetchJob>,
    event_tx: Sender<FetchEvent>,
    event_rx: Receiver<FetchEvent>,
    handles: Vec<JoinHandle<()>>,
}

impl WorkerPool {
    pub fn start(args: WorkerArgs, pool_size: usize) -> WorkerPool {
        let cap = pool_size.clamp(1, MAX_IMAP_CONNECTIONS);
        let (job_tx, job_rx) = unbounded::<FetchJob>();
        let (event_tx, event_rx) = bounded::<FetchEvent>(cap * EVENTS_PER_WORKER);
        let mut pool = WorkerPool {
            args: Arc::new(args),
            cap,
            job_tx,
            job_rx,
            event_tx,
            event_rx,
            handles: Vec::with_capacity(cap),
        };
        pool.grow();
        pool
    }

    pub fn grow(&mut self) {
        self.handles.retain(|h| !h.is_finished());
        while self.handles.len() < self.cap {
            let Some(permit) = self.args.session.try_permit() else {
                break;
            };
            let mut worker = Worker {
                args: self.args.clone(),
                permit: Some(permit),
                client: None,
                selected: None,
            };
            let job_rx = self.job_rx.clone();
            let event_tx = self.event_tx.clone();
            self.handles
                .push(thread::spawn(move || worker.run(&job_rx, &event_tx)));
        }
    }

    pub fn workers(&self) -> usize {
        self.handles.len()
    }

    pub fn submit(&self, job: FetchJob) {
        let _ = self.job_tx.send(job);
    }

    pub(super) fn recv(
        &self,
        control: &mut Control,
        timeout: Duration,
        sink: &mut dyn FnMut(FetchAttrs) -> Result<(), Error>,
    ) -> Result<Option<ChunkDone>, Error> {
        loop {
            let event = match self.event_rx.try_recv() {
                Ok(event) => event,
                Err(_) if self.handles.iter().all(JoinHandle::is_finished) => {
                    match self.job_rx.try_recv() {
                        Ok(mut job) => return self.fetch_inline(control, &mut job, sink).map(Some),
                        Err(_) => match self.event_rx.recv_timeout(timeout) {
                            Ok(event) => event,
                            Err(_) => return Ok(None),
                        },
                    }
                }
                Err(_) => match self.event_rx.recv_timeout(timeout) {
                    Ok(event) => event,
                    Err(_) => return Ok(None),
                },
            };
            match event {
                FetchEvent::Item(attrs) => sink(attrs)?,
                FetchEvent::ChunkDone(done) => return Ok(Some(done)),
            }
        }
    }

    fn fetch_inline(
        &self,
        control: &mut Control,
        job: &mut FetchJob,
        sink: &mut dyn FnMut(FetchAttrs) -> Result<(), Error>,
    ) -> Result<ChunkDone, Error> {
        let outcome = if self.args.session.cancel().is_running() {
            match control.fetch(job, sink) {
                Ok(outcome) => outcome,
                Err(e) => {
                    let _ = self.event_tx.send(FetchEvent::ChunkDone(ChunkDone {
                        folder: job.folder.clone(),
                        unanswered: job.uids.len(),
                        outcome: Ok(()),
                    }));
                    return Err(e);
                }
            }
        } else {
            Err(ImapError::Cancelled(Cancelled))
        };
        Ok(ChunkDone {
            folder: job.folder.clone(),
            unanswered: job.uids.len(),
            outcome,
        })
    }

    pub(super) fn discard_queued(&self) -> usize {
        self.job_rx.try_iter().count()
    }

    pub fn shutdown(self) {
        self.discard_queued();
        let WorkerPool {
            job_tx,
            event_tx,
            event_rx,
            handles,
            ..
        } = self;
        drop(job_tx);
        drop(event_tx);
        event_rx.iter().for_each(drop);
        for h in handles {
            let _ = h.join();
        }
    }
}

struct Worker {
    args: Arc<WorkerArgs>,
    permit: Option<Permit>,
    client: Option<ImapClient>,
    selected: Option<Arc<str>>,
}

impl Worker {
    fn run(&mut self, job_rx: &Receiver<FetchJob>, event_tx: &Sender<FetchEvent>) {
        let args = self.args.clone();
        let cancel = args.session.cancel();
        while let Ok(mut job) = job_rx.recv() {
            let outcome = if cancel.is_running() {
                match catch_unwind(AssertUnwindSafe(|| self.run_with_retry(&mut job, event_tx))) {
                    Ok(r) => r,
                    Err(_) => {
                        self.disconnect();
                        Err(ImapError::Protocol("worker thread panicked".into()))
                    }
                }
            } else {
                Err(ImapError::Cancelled(Cancelled))
            };
            let _ = event_tx.send(FetchEvent::ChunkDone(ChunkDone {
                folder: job.folder,
                unanswered: job.uids.len(),
                outcome,
            }));
        }
    }

    fn disconnect(&mut self) {
        if let Some(permit) = self.client.take().and_then(|mut c| c.take_permit()) {
            self.permit = Some(permit);
        }
        self.selected = None;
    }

    fn run_with_retry(
        &mut self,
        job: &mut FetchJob,
        event_tx: &Sender<FetchEvent>,
    ) -> Result<(), ImapError> {
        let args = self.args.clone();
        let mut transient_attempts: u32 = 0;
        let mut transport_attempts: u32 = 0;
        let mut forwarded: Vec<u32> = Vec::new();
        loop {
            if self.client.is_none() {
                match args.session.reopen() {
                    Ok(mut c) => {
                        let Some(permit) = self.permit.take() else {
                            return Err(ImapError::Protocol(
                                "worker pool: connection permit missing".into(),
                            ));
                        };
                        c.hold(permit);
                        self.client = Some(c);
                        self.selected = None;
                    }
                    Err(e) => {
                        if e.disposition() == Disposition::TransportDrop
                            && transport_attempts < args.max_retries
                        {
                            transport_attempts += 1;
                            args.backoff
                                .wait(args.backoff.transport_delay(transport_attempts))?;
                            continue;
                        }
                        return Err(e);
                    }
                }
            }
            let Some(client) = self.client.as_mut() else {
                return Err(ImapError::Protocol(
                    "worker pool: client slot empty after connect".into(),
                ));
            };
            match Worker::fetch(
                client,
                &mut self.selected,
                job,
                event_tx,
                &mut forwarded,
                args.session.cancel(),
            ) {
                Ok(()) => {
                    args.backoff.reset();
                    job.forget(&mut forwarded);
                    return Ok(());
                }
                Err(e) => {
                    let disposition = e.disposition();
                    if disposition == Disposition::TransportDrop {
                        self.disconnect();
                    }
                    if job.forget(&mut forwarded) {
                        return Ok(());
                    }
                    match disposition {
                        Disposition::TransportDrop => {
                            if transport_attempts >= args.max_retries {
                                return Err(e);
                            }
                            transport_attempts += 1;
                            args.backoff
                                .wait(args.backoff.transport_delay(transport_attempts))?;
                        }
                        Disposition::Transient => {
                            if transient_attempts >= args.max_retries {
                                return Err(e);
                            }
                            transient_attempts += 1;
                            args.backoff.wait(args.backoff.next_shared_delay())?;
                        }
                        _ => return Err(e),
                    }
                }
            }
        }
    }

    fn fetch(
        client: &mut ImapClient,
        selected: &mut Option<Arc<str>>,
        job: &FetchJob,
        event_tx: &Sender<FetchEvent>,
        forwarded: &mut Vec<u32>,
        cancel: &Cancel,
    ) -> Result<(), ImapError> {
        if selected.as_deref() != Some(&*job.folder) {
            job.examine(client)?;
            *selected = Some(job.folder.clone());
        }
        job.stream(client, forwarded, cancel, |attrs| {
            let _ = event_tx.send(FetchEvent::Item(attrs));
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/engine/src/import/imap/pool/tests.rs"]
mod tests;
