/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::state::{JobState, SwitchStep};
use super::task::TaskKind;

named_enum!(PaceReason {
    Meter => "meter",
    SourceSignal => "sourceSignal",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Decision {
    PartialExport { failed: u64 },
    StepFailed,
    VerifyFailed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Suspension {
    #[serde(with = "super::utc")]
    pub until: OffsetDateTime,
    pub reason: PaceReason,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Hold {
    pub paused: bool,
    pub suspended: Option<Suspension>,
    pub source_gone: bool,
    pub decision: Option<Decision>,
}

const _: () = assert!(size_of::<Hold>() <= 40);

impl Decision {
    pub const fn blocks(self) -> bool {
        !matches!(self, Decision::VerifyFailed)
    }
}

impl Hold {
    pub const CLEAR: Hold = Hold {
        paused: false,
        suspended: None,
        source_gone: false,
        decision: None,
    };

    pub const fn is_clear(self) -> bool {
        !self.paused && self.suspended.is_none() && !self.source_gone && self.decision.is_none()
    }

    pub fn stops(self, state: JobState, task: TaskKind, now: OffsetDateTime) -> bool {
        let copy_work = match task {
            TaskKind::Archive | TaskKind::Export { .. } | TaskKind::CatchUp => true,
            TaskKind::Switch => !matches!(state, JobState::Switching { .. }),
            _ => false,
        };
        let paced = copy_work
            || matches!(
                (task, state),
                (
                    TaskKind::Switch,
                    JobState::Switching {
                        step: SwitchStep::ExportArchive,
                    },
                )
            );
        let login_hold = matches!(task, TaskKind::Switch) && state.in_login_hold();
        self.decision.is_some_and(Decision::blocks)
            || (self.paused && !login_hold)
            || (paced && self.suspended.is_some_and(|s| s.until > now))
            || (self.source_gone && (copy_work || matches!(task, TaskKind::Provision)))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/hold/tests.rs"]
mod tests;
