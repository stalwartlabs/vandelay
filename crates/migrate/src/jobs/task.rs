/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use vandelay_engine::export::{ExportMode, UpdateMatched};

use super::machine::JobEvent;
use super::state::{Boundary, JobState, SwitchStep};
use crate::flow::api::FinishSteps;
use crate::flow::msg::Msg;
use crate::plan::CutoverMode;

named_enum!(ExportKind {
    Full => "full",
    FullKeywords => "fullKeywords",
    CreateOnly => "createOnly",
});

named_enum!(VerifyDepth {
    Sample => "sample",
    Full => "full",
});

impl VerifyDepth {
    pub const fn label(self) -> Msg {
        match self {
            VerifyDepth::Sample => Msg::DepthSample,
            VerifyDepth::Full => Msg::DepthFull,
        }
    }
}

named_enum!(Requester {
    Operator => "operator",
    Pipeline => "pipeline",
    Schedule => "schedule",
});

named_enum!(TaskStatus {
    Queued => "queued",
    Running => "running",
    Done => "done",
    Failed => "failed",
    Cancelled => "cancelled",
});

named_enum!(AttemptOutcome {
    Ok => "ok",
    Partial => "partial",
    Failed => "failed",
    Drained => "drained",
    Interrupted => "interrupted",
    Panicked => "panicked",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[repr(u8)]
pub enum Priority {
    Scheduled = 10,
    Copy = 20,
    CatchUp = 30,
    Cutover = 40,
    Operator = 50,
}

impl Priority {
    pub const fn rank(self) -> u8 {
        self as u8
    }

    pub const fn from_rank(rank: u8) -> Option<Priority> {
        match rank {
            10 => Some(Priority::Scheduled),
            20 => Some(Priority::Copy),
            30 => Some(Priority::CatchUp),
            40 => Some(Priority::Cutover),
            50 => Some(Priority::Operator),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TaskKind {
    Discover,
    Preflight,
    Archive,
    Export { mode: ExportKind },
    Provision,
    Switch,
    CatchUp,
    Verify { depth: VerifyDepth },
    Finish { steps: FinishSteps },
}

impl ExportKind {
    pub fn engine_mode(self, received_after: OffsetDateTime) -> ExportMode {
        match self {
            ExportKind::Full => ExportMode::Full {
                update_matched: UpdateMatched::Keep,
            },
            ExportKind::FullKeywords => ExportMode::Full {
                update_matched: UpdateMatched::Keywords,
            },
            ExportKind::CreateOnly => ExportMode::CreateOnly { received_after },
        }
    }
}

impl TaskKind {
    pub const fn name(self) -> &'static str {
        match self {
            TaskKind::Discover => "discover",
            TaskKind::Preflight => "preflight",
            TaskKind::Archive => "archive",
            TaskKind::Export { .. } => "export",
            TaskKind::Provision => "provision",
            TaskKind::Switch => "switch",
            TaskKind::CatchUp => "catchUp",
            TaskKind::Verify { .. } => "verify",
            TaskKind::Finish { .. } => "finish",
        }
    }

    pub const fn priority(self, by: Requester) -> Priority {
        match (by, self) {
            (Requester::Operator, _) => Priority::Operator,
            (_, TaskKind::Switch) => Priority::Cutover,
            (_, TaskKind::CatchUp) => Priority::CatchUp,
            (Requester::Schedule, _) => Priority::Scheduled,
            (Requester::Pipeline, _) => Priority::Copy,
        }
    }

    pub const fn writes_principals(self) -> bool {
        matches!(self, TaskKind::Switch)
    }

    pub const fn yields_to_provision(self) -> bool {
        matches!(self, TaskKind::Switch)
    }

    pub const fn is_cutover(self) -> bool {
        matches!(self, TaskKind::Switch)
    }

    pub const fn admits(self, mode: CutoverMode, state: JobState, boundary: Boundary) -> bool {
        let proxy = matches!(mode, CutoverMode::Proxy);
        let crossed = boundary.crossed();
        match self {
            TaskKind::Discover
            | TaskKind::Preflight
            | TaskKind::Provision
            | TaskKind::Finish { .. } => true,
            TaskKind::Archive => {
                proxy
                    && !crossed
                    && matches!(
                        state,
                        JobState::Selected | JobState::Archiving | JobState::Ready
                    )
            }
            TaskKind::Export {
                mode: ExportKind::CreateOnly,
            }
            | TaskKind::CatchUp => {
                crossed && matches!(state, JobState::Switched | JobState::Verified)
            }
            TaskKind::Export { .. } => {
                !proxy
                    && !crossed
                    && matches!(
                        state,
                        JobState::Provisioned
                            | JobState::Copying
                            | JobState::Synced
                            | JobState::Verified
                    )
            }
            TaskKind::Verify { .. } => matches!(
                state,
                JobState::Synced | JobState::Switched | JobState::Verified
            ),
            TaskKind::Switch => state.is_switching(),
        }
    }

    pub const fn flows_in(self, state: JobState) -> bool {
        matches!(self, TaskKind::Switch) && state.is_switching()
    }

    pub const fn is_delta(self) -> bool {
        matches!(
            self,
            TaskKind::Archive | TaskKind::Export { .. } | TaskKind::CatchUp
        )
    }

    pub const fn stamps_delta(self) -> bool {
        matches!(
            self,
            TaskKind::Archive
                | TaskKind::Export {
                    mode: ExportKind::Full | ExportKind::FullKeywords,
                }
        )
    }

    pub const fn start_event(self, state: JobState) -> Option<JobEvent> {
        match (self, state) {
            (TaskKind::Archive, JobState::Selected) => Some(JobEvent::ArchiveStarted),
            (TaskKind::Export { .. }, JobState::Provisioned) => Some(JobEvent::CopyStarted),
            _ => None,
        }
    }

    pub const fn ladder(self, state: Option<JobState>) -> bool {
        match self {
            TaskKind::Switch => matches!(
                state,
                Some(JobState::Switching {
                    step: SwitchStep::CreateAccount
                        | SwitchStep::ExportArchive
                        | SwitchStep::MapLogins,
                })
            ),
            _ => true,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/task/tests.rs"]
mod tests;
