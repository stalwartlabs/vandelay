/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::sync::Arc;

use crossbeam_channel::Sender;
use vandelay_engine::inspect::{InspectReply, InspectRequest};
use vandelay_engine::logging::RunTag;
use vandelay_engine::net::budget::AccountMeter;
use vandelay_engine::sync::cancel::Cancel;
use vandelay_engine::sync::{SUMMARY_TYPES, SummaryType};

use crate::flow::id::TestId;
use crate::jobs::{AccountId, TaskKind};
use crate::project::ProjectError;
use crate::scheduler::Task;

const PROJECT_LEVEL: u32 = 0;
pub const RUNNER_TAG: RunTag = RunTag {
    account: PROJECT_LEVEL,
    run: u32::MAX,
};

pub type TapSender = Sender<(InspectRequest, InspectReply)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    Task(Task),
    Preflight,
    Test(TestId),
}

impl Job {
    pub fn account(&self) -> Option<AccountId> {
        match self {
            Job::Task(task) => task.account,
            Job::Preflight | Job::Test(_) => None,
        }
    }
}

pub fn tag_account(account: Option<AccountId>) -> Result<u32, ProjectError> {
    account.map_or(Ok(PROJECT_LEVEL), |account| {
        u32::try_from(account.get())
            .ok()
            .filter(|tag| *tag != PROJECT_LEVEL)
            .ok_or(ProjectError::AccountIdRange { id: account.get() })
    })
}

pub fn account_of(tag: RunTag) -> Option<AccountId> {
    (tag.account != PROJECT_LEVEL).then(|| AccountId::new(i64::from(tag.account)))
}

#[derive(Debug)]
struct Live {
    run: u32,
    job: Job,
    cancel: Cancel,
    meter: Option<Arc<AccountMeter>>,
    tap: Option<TapSender>,
    bytes: [u64; SUMMARY_TYPES],
}

#[derive(Debug, Default)]
pub struct Attempts {
    next_run: u32,
    live: Vec<Live>,
}

impl Attempts {
    pub fn begin(&mut self, job: Job, cancel: Cancel) -> Result<RunTag, ProjectError> {
        let tag = RunTag {
            account: tag_account(job.account())?,
            run: self.next_run,
        };
        self.next_run = self.next_run.wrapping_add(1);
        let meter = job.account().map(|_| Arc::default());
        self.live.push(Live {
            run: tag.run,
            job,
            cancel,
            meter,
            tap: None,
            bytes: [0; SUMMARY_TYPES],
        });
        Ok(tag)
    }

    pub fn end(&mut self, run: u32) -> Option<Job> {
        let index = self.live.iter().position(|live| live.run == run)?;
        Some(self.live.swap_remove(index).job)
    }

    pub fn meter(&self, run: u32) -> Option<&Arc<AccountMeter>> {
        self.live
            .iter()
            .find(|live| live.run == run)
            .and_then(|live| live.meter.as_ref())
    }

    pub fn set_tap(&mut self, run: u32, tap: TapSender) {
        if let Some(live) = self.live.iter_mut().find(|live| live.run == run) {
            live.tap = Some(tap);
        }
    }

    pub fn holder(&self, account: AccountId) -> Option<Option<&TapSender>> {
        let mut held = self
            .live
            .iter()
            .filter(|live| live.job.account() == Some(account))
            .peekable();
        held.peek()?;
        Some(held.find_map(|live| live.tap.as_ref()))
    }

    pub fn has_preflight(&self) -> bool {
        self.live.iter().any(|live| match &live.job {
            Job::Preflight => true,
            Job::Task(task) => task.kind == TaskKind::Preflight,
            Job::Test(_) => false,
        })
    }

    pub fn jobs(&self) -> impl Iterator<Item = (&Job, &Cancel)> {
        self.live.iter().map(|live| (&live.job, &live.cancel))
    }

    pub fn len(&self) -> usize {
        self.live.len()
    }

    pub fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    pub fn bytes_delta(&mut self, run: u32, ty: SummaryType, bytes: u64) -> u64 {
        self.live
            .iter_mut()
            .find(|live| live.run == run)
            .and_then(|live| live.bytes.get_mut(ty.index()))
            .map_or(0, |last| {
                let delta = bytes.saturating_sub(*last);
                *last = (*last).max(bytes);
                delta
            })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/attempt/tests.rs"]
mod tests;
