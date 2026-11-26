/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};

use crate::flow::event::ApiEvent;
use crate::jobs::AccountId;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventFilter {
    pub accounts: Option<Box<[AccountId]>>,
}

impl EventFilter {
    pub fn matches(&self, event: &ApiEvent) -> bool {
        if self.accounts.is_none() {
            return true;
        }
        self.covers(match event {
            ApiEvent::Account { id, .. } | ApiEvent::Progress { id, .. } => Some(*id),
            ApiEvent::Alert { account, .. } => Some(*account),
            ApiEvent::Finished { id, .. } => *id,
            ApiEvent::Log { account, .. } => *account,
            ApiEvent::Prompt { prompt, .. } => prompt.account,
            ApiEvent::PreflightDone { .. }
            | ApiEvent::Totals { .. }
            | ApiEvent::Runner { .. }
            | ApiEvent::Resync { .. }
            | ApiEvent::PromptClosed { .. } => None,
        })
    }

    pub fn covers(&self, account: Option<AccountId>) -> bool {
        match (&self.accounts, account) {
            (Some(accounts), Some(account)) => accounts.contains(&account),
            (None, _) | (_, None) => true,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/control/filter/tests.rs"]
mod tests;
