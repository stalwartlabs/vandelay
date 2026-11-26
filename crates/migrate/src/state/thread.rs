/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::project::ProjectError;

const THREAD_NAME: &str = "state";

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

#[derive(Debug, Clone)]
pub struct StateHandle {
    jobs: Sender<Job>,
}

#[derive(Debug)]
pub struct StateThread {
    handle: JoinHandle<()>,
}

impl StateThread {
    pub(super) fn spawn(conn: Connection) -> Result<(StateThread, StateHandle), ProjectError> {
        let (jobs, queue) = unbounded();
        let handle = thread::Builder::new()
            .name(THREAD_NAME.into())
            .spawn(move || serve(conn, queue))
            .map_err(|source| ProjectError::Spawn {
                what: THREAD_NAME,
                source,
            })?;
        Ok((StateThread { handle }, StateHandle { jobs }))
    }

    pub fn join(self) -> Result<(), ProjectError> {
        self.handle.join().map_err(|_| ProjectError::StatePanicked)
    }
}

impl StateHandle {
    pub fn write<R, F>(&self, write: F) -> Result<R, ProjectError>
    where
        R: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> Result<R, ProjectError> + Send + 'static,
    {
        let (reply, answer) = bounded(1);
        self.submit(Box::new(move |conn| {
            let _ = reply.send(run(conn, write));
        }))?;
        answer.recv().map_err(|_| ProjectError::StateClosed)?
    }

    fn submit(&self, job: Job) -> Result<(), ProjectError> {
        self.jobs.send(job).map_err(|_| ProjectError::StateClosed)
    }
}

fn serve(mut conn: Connection, queue: Receiver<Job>) {
    for job in queue {
        job(&mut conn);
    }
}

fn run<R, F>(conn: &mut Connection, write: F) -> Result<R, ProjectError>
where
    F: FnOnce(&Transaction<'_>) -> Result<R, ProjectError>,
{
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let result = catch_unwind(AssertUnwindSafe(|| write(&tx)))
        .map_err(|_| ProjectError::StatePanicked)??;
    tx.commit()?;
    Ok(result)
}
