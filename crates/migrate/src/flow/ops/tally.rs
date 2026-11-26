/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Connection;

use crate::flow::id::{DownloadKind, ReportFormat};
use crate::flow::view::{DownloadTarget, DownloadView};
use crate::jobs::{CutoverMode, Decision, Hold, JobState, SwitchStep};
use crate::project::ProjectError;

use super::OpsCtx;

const STATES: &str = "SELECT state, hold, mode FROM accounts";
pub(super) const SECONDS_PER_MINUTE: u64 = 60;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Decisions {
    pub partial_export: u64,
    pub step_failed: u64,
    pub verify_failed: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Choices {
    pub continuable: u64,
    pub retryable: u64,
    pub acceptable: u64,
    pub skippable: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Tally {
    pub total: u64,
    pub selected: u64,
    pub open: u64,
    pub ready: u64,
    pub in_flow: u64,
    pub switched: u64,
    pub verifiable: u64,
    pub completable: u64,
    pub completed: u64,
    pub decisions: Decisions,
    pub choices: Choices,
}

impl Decisions {
    fn add(&mut self, decision: Decision) {
        let count = match decision {
            Decision::PartialExport { .. } => &mut self.partial_export,
            Decision::StepFailed => &mut self.step_failed,
            Decision::VerifyFailed => &mut self.verify_failed,
        };
        *count += 1;
    }
}

impl Choices {
    fn add(&mut self, state: JobState, decision: Decision, mode: CutoverMode) {
        if let (
            Decision::PartialExport { .. } | Decision::StepFailed,
            JobState::Switching { step },
        ) = (decision, state)
        {
            self.retryable += 1;
            if mode == CutoverMode::Proxy && step.before_map_logins() {
                self.skippable += 1;
            }
        }
        let count = match (decision, state) {
            (
                Decision::PartialExport { .. },
                JobState::Switching {
                    step: SwitchStep::ExportArchive,
                },
            )
            | (
                Decision::StepFailed,
                JobState::Switching {
                    step: SwitchStep::Kick | SwitchStep::CatchUp | SwitchStep::Verify,
                },
            ) => &mut self.continuable,
            (Decision::VerifyFailed, state) if !state.is_closed() => &mut self.acceptable,
            _ => return,
        };
        *count += 1;
    }
}

impl Tally {
    pub fn read(conn: &Connection) -> Result<Tally, ProjectError> {
        let mut select = conn.prepare_cached(STATES)?;
        let mut rows = select.query([])?;
        let mut tally = Tally::default();
        while let Some(row) = rows.next()? {
            let state = JobState::parse(
                row.get_ref(0)?
                    .as_str()
                    .map_err(|_| malformed("accounts.state"))?,
            )
            .map_err(|_| malformed("accounts.state"))?;
            let hold: Hold = serde_json::from_str(
                row.get_ref(1)?
                    .as_str()
                    .map_err(|_| malformed("accounts.hold"))?,
            )
            .map_err(|_| malformed("accounts.hold"))?;
            let mode: CutoverMode = row
                .get_ref(2)?
                .as_str()
                .map_err(|_| malformed("accounts.mode"))?
                .parse()
                .map_err(|_| malformed("accounts.mode"))?;
            tally.add(state, hold, mode);
        }
        Ok(tally)
    }

    fn add(&mut self, state: JobState, hold: Hold, mode: CutoverMode) {
        self.total += 1;
        if !matches!(state, JobState::Discovered | JobState::Skipped { .. }) {
            self.selected += 1;
        }
        if !state.is_closed() && state != JobState::Discovered {
            self.open += 1;
        }
        match state {
            JobState::Ready => self.ready += 1,
            JobState::Switching { .. } => self.in_flow += 1,
            JobState::Switched | JobState::Verified => self.switched += 1,
            JobState::Completed => self.completed += 1,
            _ => {}
        }
        let verifiable = match state {
            JobState::Synced => mode == CutoverMode::None,
            JobState::Switched => mode != CutoverMode::None,
            JobState::Verified => true,
            _ => false,
        };
        if verifiable {
            self.verifiable += 1;
            if hold.decision.is_none() && (state == JobState::Verified || mode != CutoverMode::None)
            {
                self.completable += 1;
            }
        }
        if let Some(decision) = hold.decision {
            self.decisions.add(decision);
            self.choices.add(state, decision, mode);
        }
    }

    pub const fn finished_any(&self) -> bool {
        self.completed > 0
    }
}

impl From<DownloadTarget> for DownloadView {
    fn from(target: DownloadTarget) -> DownloadView {
        match target {
            DownloadTarget::Report(ReportFormat::Json | ReportFormat::Html)
            | DownloadTarget::File(
                DownloadKind::Audit
                | DownloadKind::Plan
                | DownloadKind::TemporaryPasswords
                | DownloadKind::UsersCsv
                | DownloadKind::UsersJson
                | DownloadKind::UsersLdif,
            ) => DownloadView {
                target,
                enabled: true,
                reason: None,
            },
        }
    }
}

impl OpsCtx<'_> {
    pub(super) fn count_of(&self, sql: &str) -> Result<u64, ProjectError> {
        let count: i64 = self
            .conn
            .prepare_cached(sql)?
            .query_row([], |row| row.get(0))?;
        Ok(u64::try_from(count).unwrap_or(0))
    }
}

fn malformed(what: &'static str) -> ProjectError {
    ProjectError::StateMalformed { what }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/tally/tests.rs"]
pub(super) mod tests;
