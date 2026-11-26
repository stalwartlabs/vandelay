/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */
use std::time::Duration;

use crate::project::runner_file::RunnerKind;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunnerMode {
    Foreground,
    Detached { idle: Duration },
    Embedded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activity {
    pub served: bool,
    pub busy: bool,
    pub scheduled: bool,
    pub watchers: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuietStop {
    Stopped,
    Busy(Activity),
}

impl Activity {
    pub const fn is_quiet(self) -> bool {
        !self.busy && !self.scheduled
    }

    pub const fn is_unwatched(self) -> bool {
        self.is_quiet() && self.watchers == 0
    }
}

impl RunnerMode {
    pub const fn kind(self) -> RunnerKind {
        match self {
            RunnerMode::Foreground => RunnerKind::Foreground,
            RunnerMode::Detached { .. } => RunnerKind::Detached,
            RunnerMode::Embedded => RunnerKind::Embedded,
        }
    }

    pub const fn waits_for_request(self) -> bool {
        matches!(self, RunnerMode::Foreground)
    }

    pub fn exits(self, activity: Activity, idle_for: Duration) -> bool {
        match self {
            RunnerMode::Foreground => activity.served && activity.is_quiet(),
            RunnerMode::Detached { idle } => activity.is_unwatched() && idle_for >= idle,
            RunnerMode::Embedded => false,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/runner/mode/tests.rs"]
mod tests;
