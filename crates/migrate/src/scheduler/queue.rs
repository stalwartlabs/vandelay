/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::jobs::{AccountId, TaskKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RunningAccount {
    id: AccountId,
    writes_principals: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Running {
    accounts: Vec<RunningAccount>,
    project: Option<TaskKind>,
}

impl Running {
    pub fn len(&self) -> usize {
        self.accounts.len() + usize::from(self.project.is_some())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn holds(&self, account: Option<AccountId>) -> bool {
        match account {
            Some(account) => self.accounts.iter().any(|running| running.id == account),
            None => self.project.is_some(),
        }
    }

    pub(super) fn holds_writer(&self, kind: TaskKind) -> bool {
        kind.writes_principals() && self.project == Some(TaskKind::Provision)
    }

    pub(super) fn alone(&self) -> bool {
        matches!(self.project, Some(TaskKind::Finish { .. }))
    }

    pub(super) fn reserves(&self, kind: TaskKind) -> bool {
        kind == TaskKind::Provision
            && self
                .accounts
                .iter()
                .any(|running| running.writes_principals)
    }

    pub fn start(&mut self, account: Option<AccountId>, kind: TaskKind) {
        match account {
            Some(account) if !self.holds(Some(account)) => self.accounts.push(RunningAccount {
                id: account,
                writes_principals: kind.writes_principals(),
            }),
            Some(_) => {}
            None => self.project = Some(kind),
        }
    }

    pub fn finish(&mut self, account: Option<AccountId>) {
        match account {
            Some(account) => self.accounts.retain(|running| running.id != account),
            None => self.project = None,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/scheduler/queue/tests.rs"]
mod tests;
