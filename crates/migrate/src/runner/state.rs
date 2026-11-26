/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};

use crate::flow::msg::Msg;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RunnerState {
    Locked,
    Running,
    PlanChanged,
    Draining,
    Stopped,
}

impl RunnerState {
    pub const fn dequeues(self) -> bool {
        matches!(self, RunnerState::Running)
    }

    pub const fn is_stopping(self) -> bool {
        matches!(self, RunnerState::Draining | RunnerState::Stopped)
    }

    pub const fn label(self) -> Msg {
        match self {
            RunnerState::Locked => Msg::RunnerLocked,
            RunnerState::Running => Msg::RunnerRunning,
            RunnerState::PlanChanged => Msg::RunnerPlanChanged,
            RunnerState::Draining => Msg::RunnerDraining,
            RunnerState::Stopped => Msg::RunnerStopped,
        }
    }
}
