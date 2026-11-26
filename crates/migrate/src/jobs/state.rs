/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::{Deserialize, Serialize};

named_enum!(SwitchStep {
    CreateAccount => "createAccount",
    ExportArchive => "exportArchive",
    HoldLogins => "holdLogins",
    KickSource => "kickSource",
    FinalDelta => "finalDelta",
    MapLogins => "mapLogins",
    Kick => "kick",
    CatchUp => "catchUp",
    Verify => "verify",
});

named_enum!(SkipReason {
    Operator => "operator",
    Conflict => "conflict",
    ExistingAccount => "existingAccount",
    Disabled => "disabled",
    Empty => "empty",
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum JobState {
    Discovered,
    Selected,
    Archiving,
    Ready,
    Provisioned,
    Copying,
    Synced,
    Switching { step: SwitchStep },
    Switched,
    Verified,
    Completed,
    Skipped { reason: SkipReason },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    Before,
    After,
}

impl Boundary {
    pub const fn of(crossed: bool) -> Boundary {
        if crossed {
            Boundary::After
        } else {
            Boundary::Before
        }
    }

    pub const fn crossed(self) -> bool {
        matches!(self, Boundary::After)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown job state code")]
pub struct StateCodeError;

impl JobState {
    pub const fn name(self) -> &'static str {
        match self {
            JobState::Discovered => "discovered",
            JobState::Selected => "selected",
            JobState::Archiving => "archiving",
            JobState::Ready => "ready",
            JobState::Provisioned => "provisioned",
            JobState::Copying => "copying",
            JobState::Synced => "synced",
            JobState::Switching { .. } => "switching",
            JobState::Switched => "switched",
            JobState::Verified => "verified",
            JobState::Completed => "completed",
            JobState::Skipped { .. } => "skipped",
        }
    }

    pub const fn detail(self) -> Option<&'static str> {
        match self {
            JobState::Switching { step } => Some(step.as_str()),
            JobState::Skipped { reason } => Some(reason.as_str()),
            _ => None,
        }
    }

    pub fn parse(code: &str) -> Result<JobState, StateCodeError> {
        let (name, detail) = match code.split_once('.') {
            Some((name, detail)) => (name, Some(detail)),
            None => (code, None),
        };
        let state = hashify::fnc_map!(name.as_bytes(),
            "discovered" => detail.is_none().then_some(JobState::Discovered),
            "selected" => detail.is_none().then_some(JobState::Selected),
            "archiving" => detail.is_none().then_some(JobState::Archiving),
            "ready" => detail.is_none().then_some(JobState::Ready),
            "provisioned" => detail.is_none().then_some(JobState::Provisioned),
            "copying" => detail.is_none().then_some(JobState::Copying),
            "synced" => detail.is_none().then_some(JobState::Synced),
            "switching" => detail.and_then(SwitchStep::parse).map(|step| JobState::Switching { step }),
            "switched" => detail.is_none().then_some(JobState::Switched),
            "verified" => detail.is_none().then_some(JobState::Verified),
            "completed" => detail.is_none().then_some(JobState::Completed),
            "skipped" => detail.and_then(SkipReason::parse).map(|reason| JobState::Skipped { reason }),
            _ => None
        );
        state.ok_or(StateCodeError)
    }

    pub const fn is_closed(self) -> bool {
        matches!(self, JobState::Completed | JobState::Skipped { .. })
    }

    pub const fn holds_target(self) -> bool {
        matches!(
            self,
            JobState::Switching { .. }
                | JobState::Switched
                | JobState::Verified
                | JobState::Completed
        )
    }

    pub const fn is_switching(self) -> bool {
        matches!(self, JobState::Switching { .. })
    }

    pub const fn holds_logins(self) -> bool {
        matches!(
            self,
            JobState::Switching {
                step: SwitchStep::KickSource | SwitchStep::FinalDelta,
            }
        )
    }

    pub const fn in_login_hold(self) -> bool {
        matches!(
            self,
            JobState::Switching {
                step: SwitchStep::KickSource | SwitchStep::FinalDelta | SwitchStep::MapLogins,
            }
        )
    }

    pub const fn takes_part(self) -> bool {
        !matches!(
            self,
            JobState::Discovered | JobState::Completed | JobState::Skipped { .. }
        )
    }

    pub const fn seeds_on_entry(self) -> bool {
        matches!(
            self,
            JobState::Ready | JobState::Synced | JobState::Switched | JobState::Verified
        )
    }

    #[cfg(vandelay_tests)]
    pub const fn failpoint(self) -> Option<&'static str> {
        Some(match self {
            JobState::Switching { step } => match step {
                SwitchStep::CreateAccount => "switch.after_create_account",
                SwitchStep::ExportArchive => "switch.after_export_archive",
                SwitchStep::HoldLogins => "switch.after_hold_logins",
                SwitchStep::KickSource => "switch.after_kick_source",
                SwitchStep::FinalDelta => "switch.after_final_delta",
                SwitchStep::MapLogins => "switch.after_map_logins",
                SwitchStep::Kick => "switch.after_kick",
                SwitchStep::CatchUp => "switch.after_catch_up",
                SwitchStep::Verify => "switch.after_verify",
            },
            _ => return None,
        })
    }
}

impl fmt::Display for JobState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())?;
        match self.detail() {
            Some(detail) => write!(f, ".{detail}"),
            None => Ok(()),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/state/tests.rs"]
mod tests;
