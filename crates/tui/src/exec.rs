/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::job::Job;
use crate::msg::Msg;
use std::collections::VecDeque;
use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::Sender;
use std::thread;
use vandelay_migrate::flow::id::TableId;

pub const MAX_JOBS: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    Projects,
    Bind,
    Step,
    Resolve,
    Runner,
    Refresh,
    Retire,
    Log,
    Preview,
    Table(TableId),
    Count(TableId),
    Select,
    Prompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub slot: Slot,
    pub generation: u32,
}

#[derive(Default)]
pub struct SlotTable {
    generations: Vec<(Slot, u32)>,
}

impl SlotTable {
    pub fn start(&mut self, slot: Slot) -> Ticket {
        let generation = match self.generations.iter_mut().find(|(s, _)| *s == slot) {
            Some((_, generation)) => {
                *generation = generation.wrapping_add(1);
                *generation
            }
            None => {
                self.generations.push((slot, 1));
                1
            }
        };
        Ticket { slot, generation }
    }

    pub fn bump(&mut self, slot: Slot) {
        if let Some((_, generation)) = self.generations.iter_mut().find(|(s, _)| *s == slot) {
            *generation = generation.wrapping_add(1);
        }
    }

    pub fn bump_all(&mut self) {
        for (_, generation) in &mut self.generations {
            *generation = generation.wrapping_add(1);
        }
    }

    pub fn is_current(&self, ticket: &Ticket) -> bool {
        self.generations
            .iter()
            .any(|&(slot, generation)| slot == ticket.slot && generation == ticket.generation)
    }
}

pub struct Executor {
    tx: Sender<Msg>,
    active: usize,
    queue: VecDeque<(Ticket, Job)>,
}

impl Executor {
    pub fn new(tx: Sender<Msg>) -> Self {
        Executor {
            tx,
            active: 0,
            queue: VecDeque::new(),
        }
    }

    pub fn submit(&mut self, ticket: Ticket, job: Job) -> io::Result<()> {
        if self.active < MAX_JOBS {
            self.spawn(ticket, job)
        } else {
            self.queue.push_back((ticket, job));
            Ok(())
        }
    }

    pub fn finished(&mut self, slots: &SlotTable) -> io::Result<()> {
        self.active = self.active.saturating_sub(1);
        while let Some((ticket, job)) = self.queue.pop_front() {
            if slots.is_current(&ticket) || !job.is_read_only() {
                return self.spawn(ticket, job);
            }
        }
        Ok(())
    }

    fn spawn(&mut self, ticket: Ticket, job: Job) -> io::Result<()> {
        let tx = self.tx.clone();
        thread::Builder::new()
            .name("tui-job".into())
            .spawn(move || {
                let msg = match panic::catch_unwind(AssertUnwindSafe(|| job.run())) {
                    Ok(output) => Msg::Done(ticket, output),
                    Err(_) => Msg::JobPanicked(ticket),
                };
                let _ = tx.send(msg);
            })?;
        self.active += 1;
        Ok(())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/tui/src/exec/tests.rs"]
mod tests;
