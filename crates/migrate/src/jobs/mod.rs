/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

#[macro_use]
mod names;
mod adopt;
mod allow_ip;
mod archive;
pub(crate) mod discover;
mod exec;
mod execute;
mod export;
mod failure;
mod finish;
mod flow;
mod hold;
mod ids;
mod machine;
mod provision;
mod refusal;
mod settings;
mod state;
mod summary;
mod task;
mod utc;
mod verify;

pub(crate) use adopt::AdoptError;
pub(crate) use archive::import_account;
pub use exec::TaskOutcome;
pub use execute::execute;
pub use failure::{Failure, FailureKind};
pub use hold::{Decision, Hold, PaceReason, Suspension};
pub use ids::{AccountId, AttemptId, Owner, TaskId};
pub use machine::{Choice, InvalidTransition, JobEvent};
pub(crate) use provision::stalwart_error;
pub(crate) use refusal::RefusedRow;
pub use refusal::{Server, SignedIn};
pub use state::{Boundary, JobState, SkipReason, StateCodeError, SwitchStep};
pub use summary::{
    AttemptSummary, CopyPhase, CopyRow, CopySummary, FinishReport, StepOutcome, StepReport,
};
pub use task::{
    AttemptOutcome, ExportKind, Priority, Requester, TaskKind, TaskStatus, VerifyDepth,
};
pub use verify::{
    CheckFailure, CheckFailures, CheckNames, NotChecked, TypeIssues, Verdict, VerifyDetail,
    VerifyRow, VerifyStatus,
};

pub use crate::plan::CutoverMode;
