/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, RecvError, Sender, bounded, unbounded};

use crate::logging::Logger;
use crate::sync::SummaryType;
use crate::sync::cancel::{Cancel, CancelLevel};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Weight {
    pub items: u64,
    pub bytes: u64,
}

impl Weight {
    pub fn of(items: u64, bytes: usize) -> Weight {
        Weight {
            items,
            bytes: u64::try_from(bytes).unwrap_or(u64::MAX),
        }
    }
}

struct Meter<R> {
    logger: Logger,
    ty: SummaryType,
    weigh: fn(&R) -> Weight,
}

impl<R> Meter<R> {
    fn count(&self, result: &R) {
        let weight = (self.weigh)(result);
        if weight != Weight::default() {
            self.logger
                .progress_add(self.ty, weight.items, weight.bytes);
        }
    }
}

pub struct Pool<J, R>
where
    J: Send + 'static,
    R: Send + 'static,
{
    job_tx: Option<Sender<J>>,
    result_rx: Receiver<R>,
    workers: Vec<JoinHandle<()>>,
    cancel: Cancel,
    meter: Option<Meter<R>>,
}

impl<J, R> Pool<J, R>
where
    J: Send + 'static,
    R: Send + 'static,
{
    pub fn new<F>(threads: usize, cancel: &Cancel, worker: F) -> Pool<J, R>
    where
        F: Fn(J) -> R + Send + Sync + 'static,
    {
        let threads = threads.max(1);
        let (job_tx, job_rx) = unbounded::<J>();
        let (result_tx, result_rx) = bounded::<R>(threads);
        let worker = Arc::new(worker);
        let mut workers = Vec::with_capacity(threads);
        for _ in 0..threads {
            let job_rx = job_rx.clone();
            let result_tx = result_tx.clone();
            let worker = worker.clone();
            let cancel = cancel.clone();
            workers.push(thread::spawn(move || {
                while cancel.is_running()
                    && let Ok(job) = job_rx.recv()
                {
                    let result = worker(job);
                    if result_tx.send(result).is_err() || cancel.level() == CancelLevel::Abort {
                        break;
                    }
                }
            }));
        }
        Pool {
            job_tx: Some(job_tx),
            result_rx,
            workers,
            cancel: cancel.clone(),
            meter: None,
        }
    }

    pub fn metered(mut self, logger: &Logger, ty: SummaryType, weigh: fn(&R) -> Weight) -> Self {
        self.meter = Some(Meter {
            logger: logger.clone(),
            ty,
            weigh,
        });
        self
    }

    pub fn submit(&self, job: J) {
        if let Some(tx) = &self.job_tx {
            let _ = tx.send(job);
        }
    }

    pub fn recv(&self) -> Result<R, RecvError> {
        if self.cancel.level() == CancelLevel::Abort {
            return Err(RecvError);
        }
        let result = self.result_rx.recv()?;
        if self.cancel.level() == CancelLevel::Abort {
            return Err(RecvError);
        }
        if let Some(meter) = &self.meter
            && self.cancel.is_running()
        {
            meter.count(&result);
        }
        Ok(result)
    }

    pub fn iter(&self) -> impl Iterator<Item = R> + '_ {
        iter::from_fn(|| self.recv().ok())
    }

    pub fn finish(mut self) -> Vec<R> {
        drop(self.job_tx.take());
        let mut out: Vec<R> = self.result_rx.iter().collect();
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
        if self.cancel.level() == CancelLevel::Abort {
            out.clear();
        } else if let Some(meter) = &self.meter
            && self.cancel.is_running()
        {
            out.iter().for_each(|result| meter.count(result));
        }
        out
    }
}

impl<J, R> Drop for Pool<J, R>
where
    J: Send + 'static,
    R: Send + 'static,
{
    fn drop(&mut self) {
        drop(self.job_tx.take());
        for _ in self.result_rx.iter() {}
        for handle in self.workers.drain(..) {
            let _ = handle.join();
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/sync/pool/tests.rs"]
mod tests;
