/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use thiserror::Error;
use time::OffsetDateTime;

use super::hold::{Decision, Hold, PaceReason, Suspension};
use super::state::{JobState, SkipReason, SwitchStep};
use crate::plan::CutoverMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    Continue,
    Retry,
    Accept,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobEvent {
    Select,
    Deselect,
    Skip(SkipReason),
    Unskip,
    ArchiveStarted,
    Archived,
    Provisioned,
    CopyStarted,
    Copied,
    SwitchRequested,
    MxConfirmed,
    StepDone,
    PartialExport {
        failed: u64,
    },
    StepFailed,
    VerifyPassed,
    VerifyFailed,
    Decide(Choice),
    Close,
    Pause,
    Resume,
    Suspend {
        until: OffsetDateTime,
        reason: PaceReason,
    },
    Unsuspend,
    Vanished,
    Reappeared,
    Rerun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum InvalidTransition {
    #[error("{event} is not allowed in state {state}")]
    NotAllowed {
        state: JobState,
        event: &'static str,
    },
    #[error("a decision is pending")]
    Pending(Decision),
    #[error("the account is paused")]
    Paused,
    #[error("the source account is gone")]
    SourceGone,
    #[error("the account never completed a copy")]
    NeverSynced,
    #[error("a task is still running; pause the account and wait for it to stop")]
    TaskRunning,
}

type Next = Result<(JobState, Hold), InvalidTransition>;

impl JobEvent {
    pub const fn name(self) -> &'static str {
        match self {
            JobEvent::Select => "select",
            JobEvent::Deselect => "deselect",
            JobEvent::Skip(_) => "skip",
            JobEvent::Unskip => "unskip",
            JobEvent::ArchiveStarted => "archiveStarted",
            JobEvent::Archived => "archived",
            JobEvent::Provisioned => "provisioned",
            JobEvent::CopyStarted => "copyStarted",
            JobEvent::Copied => "copied",
            JobEvent::SwitchRequested => "switchRequested",
            JobEvent::MxConfirmed => "mxConfirmed",
            JobEvent::StepDone => "stepDone",
            JobEvent::PartialExport { .. } => "partialExport",
            JobEvent::StepFailed => "stepFailed",
            JobEvent::VerifyPassed => "verifyPassed",
            JobEvent::VerifyFailed => "verifyFailed",
            JobEvent::Decide(_) => "decide",
            JobEvent::Close => "close",
            JobEvent::Pause => "pause",
            JobEvent::Resume => "resume",
            JobEvent::Suspend { .. } => "suspend",
            JobEvent::Unsuspend => "unsuspend",
            JobEvent::Vanished => "vanished",
            JobEvent::Reappeared => "reappeared",
            JobEvent::Rerun => "rerun",
        }
    }
}

impl SwitchStep {
    pub const fn before_map_logins(self) -> bool {
        matches!(
            self,
            SwitchStep::CreateAccount
                | SwitchStep::ExportArchive
                | SwitchStep::HoldLogins
                | SwitchStep::KickSource
                | SwitchStep::FinalDelta
        )
    }

    const fn after(self, mode: CutoverMode) -> Option<SwitchStep> {
        match (mode, self) {
            (CutoverMode::Proxy, SwitchStep::CreateAccount) => Some(SwitchStep::ExportArchive),
            (CutoverMode::Proxy, SwitchStep::ExportArchive) => Some(SwitchStep::HoldLogins),
            (CutoverMode::Proxy, SwitchStep::HoldLogins) => Some(SwitchStep::KickSource),
            (CutoverMode::Proxy, SwitchStep::KickSource) => Some(SwitchStep::FinalDelta),
            (CutoverMode::Proxy, SwitchStep::FinalDelta) => Some(SwitchStep::MapLogins),
            (CutoverMode::Proxy, SwitchStep::MapLogins) => Some(SwitchStep::Kick),
            (CutoverMode::Proxy, SwitchStep::Kick) => Some(SwitchStep::CatchUp),
            (CutoverMode::Proxy, SwitchStep::CatchUp) => Some(SwitchStep::Verify),
            (CutoverMode::Domain, SwitchStep::FinalDelta) => Some(SwitchStep::Verify),
            _ => None,
        }
    }

    const fn valid_in(self, mode: CutoverMode) -> bool {
        match mode {
            CutoverMode::Proxy => true,
            CutoverMode::Domain => matches!(self, SwitchStep::FinalDelta | SwitchStep::Verify),
            CutoverMode::None => false,
        }
    }

    fn progress(self, mode: CutoverMode, hold: Hold, event: JobEvent) -> Next {
        let step = self;
        let state = JobState::Switching { step };
        match (event, step) {
            (JobEvent::StepFailed, _) => Ok((state, hold.raise(Decision::StepFailed)?)),
            (JobEvent::PartialExport { failed }, SwitchStep::ExportArchive) if failed > 0 => {
                Ok((state, hold.raise(Decision::PartialExport { failed })?))
            }
            (JobEvent::VerifyFailed, SwitchStep::Verify) => {
                Ok((JobState::Switched, hold.raise(Decision::VerifyFailed)?))
            }
            (JobEvent::StepDone | JobEvent::PartialExport { .. }, _) => match step.after(mode) {
                Some(step) => Ok((JobState::Switching { step }, hold)),
                None => Ok((JobState::Switched, hold)),
            },
            _ => Err(InvalidTransition::not_allowed(state, event)),
        }
    }
}

impl JobState {
    pub fn next(self, mode: CutoverMode, hold: Hold, event: JobEvent) -> Next {
        let state = self;
        match event {
            JobEvent::Pause => Ok((
                state,
                Hold {
                    paused: true,
                    ..hold
                },
            )),
            JobEvent::Resume => Ok((
                state,
                Hold {
                    paused: false,
                    ..hold
                },
            )),
            JobEvent::Suspend { until, reason } => Ok((
                state,
                Hold {
                    suspended: Some(match hold.suspended {
                        Some(current) if current.until >= until => current,
                        _ => Suspension { until, reason },
                    }),
                    ..hold
                },
            )),
            JobEvent::Unsuspend => Ok((
                state,
                Hold {
                    suspended: None,
                    ..hold
                },
            )),
            JobEvent::Vanished => Ok((
                state,
                Hold {
                    source_gone: true,
                    ..hold
                },
            )),
            JobEvent::Reappeared => Ok((
                state,
                Hold {
                    source_gone: false,
                    ..hold
                },
            )),
            JobEvent::Decide(choice) => state.decide(mode, hold, choice),
            JobEvent::StepDone
            | JobEvent::PartialExport { .. }
            | JobEvent::StepFailed
            | JobEvent::VerifyFailed
            | JobEvent::Archived
            | JobEvent::Copied => {
                hold.blocking()?;
                state.progress(mode, hold, event)
            }
            JobEvent::MxConfirmed => state.mx_confirmed(mode, hold),
            JobEvent::Rerun => state.rerun(mode, hold),
            JobEvent::Select
            | JobEvent::Deselect
            | JobEvent::Skip(_)
            | JobEvent::Unskip
            | JobEvent::ArchiveStarted
            | JobEvent::Provisioned
            | JobEvent::CopyStarted
            | JobEvent::SwitchRequested
            | JobEvent::VerifyPassed
            | JobEvent::Close => state.request(mode, hold, event),
        }
    }
}

impl Hold {
    fn blocking(self) -> Result<(), InvalidTransition> {
        match self.decision {
            Some(decision) if decision.blocks() => Err(InvalidTransition::Pending(decision)),
            _ => Ok(()),
        }
    }

    fn raise(self, decision: Decision) -> Result<Hold, InvalidTransition> {
        match self.decision {
            None | Some(Decision::VerifyFailed) if decision == Decision::VerifyFailed => {}
            None => {}
            Some(pending) => return Err(InvalidTransition::Pending(pending)),
        }
        Ok(Hold {
            decision: Some(decision),
            ..self
        })
    }

    const fn settled(self) -> Hold {
        Hold {
            decision: None,
            ..self
        }
    }

    const fn clear_verify(self) -> Hold {
        match self.decision {
            Some(Decision::VerifyFailed) => self.settled(),
            _ => self,
        }
    }
}

impl InvalidTransition {
    const fn not_allowed(state: JobState, event: JobEvent) -> InvalidTransition {
        InvalidTransition::NotAllowed {
            state,
            event: event.name(),
        }
    }
}

impl JobState {
    fn decide(self, mode: CutoverMode, hold: Hold, choice: Choice) -> Next {
        let state = self;
        let event = JobEvent::Decide(choice);
        let Some(decision) = hold.decision else {
            return Err(InvalidTransition::not_allowed(state, event));
        };
        let clear = hold.settled();
        match (choice, decision, state) {
            (
                Choice::Continue,
                Decision::PartialExport { .. },
                JobState::Switching {
                    step: SwitchStep::ExportArchive,
                },
            ) => Ok((
                JobState::Switching {
                    step: SwitchStep::HoldLogins,
                },
                clear,
            )),
            (
                Choice::Retry,
                Decision::StepFailed,
                JobState::Switching {
                    step: SwitchStep::KickSource | SwitchStep::FinalDelta,
                },
            ) if mode == CutoverMode::Proxy => Ok((
                JobState::Switching {
                    step: SwitchStep::HoldLogins,
                },
                clear,
            )),
            (
                Choice::Retry,
                Decision::PartialExport { .. } | Decision::StepFailed,
                JobState::Switching { .. },
            ) => Ok((state, clear)),
            (
                Choice::Continue,
                Decision::StepFailed,
                JobState::Switching {
                    step: step @ (SwitchStep::Kick | SwitchStep::CatchUp | SwitchStep::Verify),
                },
            ) => match step.after(mode) {
                Some(step) => Ok((JobState::Switching { step }, clear)),
                None => Ok((JobState::Switched, clear)),
            },
            (Choice::Accept, Decision::VerifyFailed, JobState::Synced)
                if mode == CutoverMode::None =>
            {
                Ok((JobState::Verified, clear))
            }
            (Choice::Accept, Decision::VerifyFailed, state) if !state.is_closed() => {
                Ok((state, clear))
            }
            _ => Err(InvalidTransition::not_allowed(state, event)),
        }
    }

    fn progress(self, mode: CutoverMode, hold: Hold, event: JobEvent) -> Next {
        let state = self;
        match (state, event) {
            (JobState::Archiving | JobState::Ready, JobEvent::Archived)
                if mode == CutoverMode::Proxy =>
            {
                Ok((JobState::Ready, hold))
            }
            (JobState::Copying, JobEvent::Copied) if mode != CutoverMode::Proxy => {
                Ok((JobState::Synced, hold))
            }
            (JobState::Synced | JobState::Switched | JobState::Verified, JobEvent::Copied) => {
                Ok((state, hold))
            }
            (JobState::Switching { step }, _) if step.valid_in(mode) => {
                step.progress(mode, hold, event)
            }
            (JobState::Switched | JobState::Verified, JobEvent::VerifyFailed)
                if mode != CutoverMode::None =>
            {
                Ok((JobState::Switched, hold.raise(Decision::VerifyFailed)?))
            }
            (JobState::Synced | JobState::Verified, JobEvent::VerifyFailed)
                if mode == CutoverMode::None =>
            {
                Ok((JobState::Synced, hold.raise(Decision::VerifyFailed)?))
            }
            _ => Err(InvalidTransition::not_allowed(state, event)),
        }
    }

    fn mx_confirmed(self, mode: CutoverMode, hold: Hold) -> Next {
        let state = self;
        if mode != CutoverMode::Domain {
            return Err(InvalidTransition::not_allowed(state, JobEvent::MxConfirmed));
        }
        match state {
            JobState::Synced => Ok((
                JobState::Switching {
                    step: SwitchStep::FinalDelta,
                },
                hold,
            )),
            JobState::Switching { .. }
            | JobState::Switched
            | JobState::Verified
            | JobState::Completed
            | JobState::Skipped { .. } => Ok((state, hold)),
            JobState::Selected | JobState::Provisioned | JobState::Copying => {
                Err(InvalidTransition::NeverSynced)
            }
            _ => Err(InvalidTransition::not_allowed(state, JobEvent::MxConfirmed)),
        }
    }

    fn rerun(self, mode: CutoverMode, hold: Hold) -> Next {
        let state = self;
        let proxy = mode == CutoverMode::Proxy;
        let next = match state {
            JobState::Selected => JobState::Selected,
            JobState::Archiving | JobState::Ready if proxy => JobState::Archiving,
            JobState::Provisioned | JobState::Copying | JobState::Synced if !proxy => {
                JobState::Provisioned
            }
            JobState::Verified if mode == CutoverMode::None => JobState::Provisioned,
            _ => return Err(InvalidTransition::not_allowed(state, JobEvent::Rerun)),
        };
        hold.blocking()?;
        Ok((next, hold.clear_verify()))
    }

    fn request(self, mode: CutoverMode, hold: Hold, event: JobEvent) -> Next {
        let state = self;
        let next = match (event, state) {
            (JobEvent::Select, JobState::Discovered) => JobState::Selected,
            (JobEvent::Deselect, JobState::Selected) => JobState::Discovered,
            (JobEvent::Skip(reason), JobState::Discovered | JobState::Selected) => {
                return Ok((JobState::Skipped { reason }, hold));
            }
            (JobEvent::Skip(reason), JobState::Archiving | JobState::Ready)
                if mode == CutoverMode::Proxy =>
            {
                return Ok((JobState::Skipped { reason }, hold));
            }
            (JobEvent::Skip(reason @ SkipReason::Operator), JobState::Switching { step })
                if mode == CutoverMode::Proxy
                    && step.before_map_logins()
                    && matches!(
                        hold.decision,
                        Some(Decision::StepFailed | Decision::PartialExport { .. })
                    ) =>
            {
                return Ok((JobState::Skipped { reason }, hold.settled()));
            }
            (JobEvent::Unskip, JobState::Skipped { .. }) => return Ok((JobState::Selected, hold)),
            (JobEvent::ArchiveStarted, JobState::Selected) if mode == CutoverMode::Proxy => {
                JobState::Archiving
            }
            (JobEvent::Provisioned, JobState::Selected) if mode != CutoverMode::Proxy => {
                JobState::Provisioned
            }
            (JobEvent::CopyStarted, JobState::Provisioned) if mode != CutoverMode::Proxy => {
                JobState::Copying
            }
            (JobEvent::SwitchRequested, JobState::Ready) if mode == CutoverMode::Proxy => {
                if hold.paused {
                    return Err(InvalidTransition::Paused);
                }
                if hold.source_gone {
                    return Err(InvalidTransition::SourceGone);
                }
                JobState::Switching {
                    step: SwitchStep::CreateAccount,
                }
            }
            (JobEvent::VerifyPassed, JobState::Switched) if mode != CutoverMode::None => {
                return Ok((JobState::Verified, hold.clear_verify()));
            }
            (JobEvent::VerifyPassed, JobState::Synced) if mode == CutoverMode::None => {
                return Ok((JobState::Verified, hold.clear_verify()));
            }
            (JobEvent::Close, JobState::Verified) => JobState::Completed,
            (JobEvent::Close, JobState::Switched) if mode != CutoverMode::None => {
                JobState::Completed
            }
            _ => return Err(InvalidTransition::not_allowed(state, event)),
        };
        if let Some(decision) = hold.decision
            && (decision.blocks() || event == JobEvent::Close)
        {
            return Err(InvalidTransition::Pending(decision));
        }
        Ok((next, hold))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/jobs/machine/tests.rs"]
mod tests;
