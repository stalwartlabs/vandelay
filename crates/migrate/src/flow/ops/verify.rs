/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::{Connection, OptionalExtension, Params, params_from_iter};
use time::OffsetDateTime;

use crate::flow::api::{FinishStep, FinishSteps};
use crate::flow::id::{ActionId, DownloadKind, GuideId, ReportFormat, StepId, TableId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::SelectionSummary;
use crate::flow::view::{
    ActionView, Block, ChoiceView, Datum, DownloadTarget, DownloadView, Level, StepView, SummaryRow,
};
use crate::jobs::{CutoverMode, FinishReport, JobState, StepReport, TaskKind, VerifyDepth};
use crate::plan::Scope;
use crate::project::ProjectError;
use crate::report::temporary_issued;
use crate::scheduler::{AliasCarry, CatchAllDomain, ProjectRun, catch_all_domains};
use crate::state::audit::AuditAction;

use super::OpsCtx;
use super::discovery::stamp;
use super::tally::Tally;

const VERDICTS: &str = "SELECT count(DISTINCT t.account_id) FROM attempts a \
     JOIN tasks t ON t.id = a.task_id WHERE a.verdict IS NOT NULL AND t.account_id IS NOT NULL";
const LOSSES: &str = "SELECT count(*) FROM losses";
const ARCHIVES_CLOSED: &str = "SELECT EXISTS (SELECT 1 FROM archives r JOIN accounts c \
     ON c.id = r.account WHERE c.state = ?1)";
const ALLOWED_IP_HELD: &str = "SELECT EXISTS (SELECT 1 FROM server_changes WHERE kind = ?1 \
     AND reverted_at IS NULL AND (expires_at IS NULL OR expires_at > ?2))";
const CATCH_ALL_CURRENT: &str = "SELECT EXISTS (SELECT 1 FROM audit WHERE action = ?1 \
     AND object = ?2 AND json_extract(detail, '$.outcome') = 'done' \
     AND json_extract(detail, '$.plan') = ?3 \
     AND at >= coalesce((SELECT max(at) FROM transitions), 0))";
const LAST_FINISH: &str = "SELECT max(at) FROM audit \
     WHERE (action, object) IN (VALUES (?1, ?2), (?3, ?4), (?5, ?6), (?7, ?8))";
const LAST_TRANSITION: &str = "SELECT coalesce(max(at), 0) FROM transitions";
const LAST_FINISH_REPORT: &str = "SELECT a.summary FROM attempts a \
     JOIN tasks t ON t.id = a.task_id WHERE t.account_id IS NULL \
     AND json_extract(t.kind, '$.type') = ?1 AND a.ended_at IS NOT NULL \
     AND a.summary IS NOT NULL ORDER BY a.id DESC LIMIT 1";
const FINISH: TaskKind = TaskKind::Finish {
    steps: FinishSteps::NONE,
};
const _: () = assert!(FinishStep::ALL.len() == 4);

pub(crate) fn finished_at(
    conn: &Connection,
    now: OffsetDateTime,
) -> Result<Option<i64>, ProjectError> {
    let finish = ProjectRun::read(conn, FINISH, now)?;
    if !matches!(finish, ProjectRun::Ended { failed: None, .. }) {
        return Ok(None);
    }
    Tally::read(conn)?.finished_at(conn, &finish)
}

impl Tally {
    fn finished_at(
        &self,
        conn: &Connection,
        finish: &ProjectRun,
    ) -> Result<Option<i64>, ProjectError> {
        let ProjectRun::Ended { at, failed: None } = *finish else {
            return Ok(None);
        };
        if self.open > 0 || !self.finished_any() {
            return Ok(None);
        }
        let closed: i64 = conn
            .prepare_cached(LAST_TRANSITION)?
            .query_row([], |row| row.get(0))?;
        Ok((at >= closed).then_some(at))
    }
}

impl OpsCtx<'_> {
    pub(super) fn verify_view(&self) -> Result<StepView, ProjectError> {
        let tally = Tally::read(self.conn)?;
        let verdicts = self.count_of(VERDICTS)?;
        let losses = self.count_of(LOSSES)?;
        let mut blocks = Vec::with_capacity(10);
        blocks.push(Block::Summary {
            rows: vec![
                SummaryRow::count(Msg::SummaryVerdicts, verdicts),
                SummaryRow::count(Msg::SummaryLosses, losses),
                SummaryRow::count(Msg::SummaryCompleted, tally.completed),
                SummaryRow::count(Msg::SummaryOpenAccounts, tally.open),
            ],
        });
        if verdicts == 0 {
            blocks.push(Block::notice(
                Level::Info,
                Msg::NoticeNoVerdict,
                Box::default(),
            ));
        }
        let (domains, eligible) = if tally.finished_any() {
            let domains = match self.plan.scope {
                Scope::Server => catch_all_domains(self.conn, AliasCarry::of(self.plan))?,
                Scope::Account => Vec::new(),
            };
            let eligible = self.finish_eligible(&domains, tally.open == 0)?;
            (domains, eligible)
        } else {
            (Vec::new(), FinishSteps::NONE)
        };
        let finish = ProjectRun::read(self.conn, FINISH, self.now)?;
        let finished = tally.finished_at(self.conn, &finish)?;
        let eligible = match finished {
            Some(_) => FinishSteps::NONE,
            None => eligible,
        };
        match finish {
            ProjectRun::Ended { failed: None, .. } => {}
            run => blocks.extend(run.notice(ActionId::Finish)),
        }
        let mut actions = vec![
            ActionView::new(ActionId::Verify, tally.verifiable > 0).with_choice(
                ChoiceView::Depth {
                    default: VerifyDepth::Sample,
                },
            ),
            ActionView::new(ActionId::AcceptVerify, tally.choices.acceptable > 0),
            ActionView::new(ActionId::Complete, tally.completable > 0),
        ];
        if tally.open == 0 && tally.finished_any() {
            for action in &mut actions {
                *action = action.with_hint(Msg::HintAllCompleted);
            }
        }
        actions.push(match finished {
            Some(_) => {
                ActionView::new(ActionId::Finish, false).with_hint(Msg::HintMigrationFinished)
            }
            None => ActionView::new(ActionId::Finish, !eligible.is_empty())
                .with_choice(ChoiceView::finish(FinishSteps::DEFAULT, eligible)),
        });
        blocks.push(Block::Actions { actions });
        let ran = match finished {
            Some(at) => Some((at, Msg::NoticeMigrationFinished)),
            None => self.last_finish()?.map(|at| {
                (
                    at,
                    if eligible.is_empty() {
                        Msg::NoticeFinished
                    } else {
                        Msg::NoticeFinishedPartly
                    },
                )
            }),
        };
        if let Some((at, msg)) = ran {
            blocks.push(Block::notice(Level::Info, msg, Box::new([stamp(at)])));
        }
        if finished.is_some() && self.dir.vault().exists() {
            blocks.push(Block::notice(
                Level::Warn,
                Msg::NoticeFinishedVaultKept,
                Box::default(),
            ));
        }
        if let Some(report) = self
            .last_finish_report()?
            .filter(|report| !report.steps.is_empty())
        {
            blocks.push(Block::Summary {
                rows: report.steps.iter().map(StepReport::summary_row).collect(),
            });
        }
        if eligible.contains(FinishStep::Archives) {
            blocks.push(Block::notice(
                Level::Warn,
                Msg::NoticeFinishArchives,
                Box::default(),
            ));
        }
        if eligible.contains(FinishStep::Vault) {
            blocks.push(Block::notice(
                Level::Warn,
                if temporary_issued(self.conn)? {
                    Msg::NoticeFinishVault
                } else {
                    Msg::NoticeFinishVaultKeys
                },
                Box::default(),
            ));
        }
        blocks.extend(
            domains
                .iter()
                .filter(|domain| domain.held > 0)
                .map(held_back),
        );
        if domains.iter().any(CatchAllDomain::wanted) {
            blocks.push(Block::notice(
                Level::Warn,
                Msg::NoticeCatchAllUnlisted,
                Box::default(),
            ));
        }
        blocks.push(Block::Table {
            table: TableId::Verify,
            selection: SelectionSummary {
                selected: 0,
                matching: verdicts,
                total: verdicts,
            },
            bulk: vec![ActionId::AcceptVerify, ActionId::Complete],
        });
        blocks.push(Block::Table {
            table: TableId::Losses,
            selection: SelectionSummary {
                selected: 0,
                matching: losses,
                total: losses,
            },
            bulk: Vec::new(),
        });
        blocks.push(Block::Downloads {
            items: [
                DownloadTarget::Report(ReportFormat::Json),
                DownloadTarget::Report(ReportFormat::Html),
                DownloadTarget::File(DownloadKind::TemporaryPasswords),
                DownloadTarget::File(DownloadKind::UsersCsv),
                DownloadTarget::File(DownloadKind::UsersJson),
                DownloadTarget::File(DownloadKind::UsersLdif),
                DownloadTarget::File(DownloadKind::Audit),
            ]
            .into_iter()
            .map(|target| match (target, finished) {
                (DownloadTarget::File(DownloadKind::TemporaryPasswords), Some(_)) => DownloadView {
                    target,
                    enabled: false,
                    reason: Some(Msg::ErrorFinishedTempPasswords),
                },
                _ => DownloadView::from(target),
            })
            .collect(),
        });
        if self.plan.cutover.mode == CutoverMode::Proxy {
            blocks.push(Block::Guide {
                guide: GuideId::Proxy,
            });
        }
        Ok(self.view(StepId::Verify, blocks))
    }

    fn finish_eligible(
        &self,
        domains: &[CatchAllDomain],
        all_closed: bool,
    ) -> Result<FinishSteps, ProjectError> {
        let mut steps = FinishSteps::NONE;
        let catch_all = domains.iter().any(CatchAllDomain::eligible)
            && !self.exists(
                CATCH_ALL_CURRENT,
                (
                    AuditAction::CatchAll.as_str(),
                    FinishStep::CatchAll.name(),
                    self.fingerprint.to_string(),
                ),
            )?;
        let allowed_ip = all_closed
            && self.exists(
                ALLOWED_IP_HELD,
                (AuditAction::AllowedIp.as_str(), self.now.unix_timestamp()),
            )?;
        for (step, eligible) in [
            (FinishStep::CatchAll, catch_all),
            (FinishStep::AllowedIp, allowed_ip),
            (
                FinishStep::Archives,
                self.exists(ARCHIVES_CLOSED, [JobState::Completed.name()])?,
            ),
            (FinishStep::Vault, all_closed && self.dir.vault().exists()),
        ] {
            if eligible {
                steps = steps.with(step);
            }
        }
        Ok(steps)
    }

    fn last_finish(&self) -> Result<Option<i64>, ProjectError> {
        let steps = FinishStep::ALL
            .iter()
            .flat_map(|&step| [AuditAction::from(step).as_str(), step.name()]);
        Ok(self
            .conn
            .prepare_cached(LAST_FINISH)?
            .query_row(params_from_iter(steps), |row| row.get(0))?)
    }

    fn last_finish_report(&self) -> Result<Option<FinishReport>, ProjectError> {
        let summary: Option<String> = self
            .conn
            .prepare_cached(LAST_FINISH_REPORT)?
            .query_row([FINISH.name()], |row| row.get(0))
            .optional()?;
        summary
            .map(|summary| {
                serde_json::from_str(&summary).map_err(|_| ProjectError::StateMalformed {
                    what: "attempts.summary",
                })
            })
            .transpose()
    }

    fn exists(&self, sql: &str, params: impl Params) -> Result<bool, ProjectError> {
        Ok(self
            .conn
            .prepare_cached(sql)?
            .query_row(params, |row| row.get(0))?)
    }
}

impl StepReport {
    fn summary_row(&self) -> SummaryRow {
        let one = self.count == 1;
        let msg = match self.step {
            FinishStep::CatchAll if one => Msg::FinishResultCatchAllOne,
            FinishStep::CatchAll => Msg::FinishResultCatchAll,
            FinishStep::AllowedIp if one => Msg::FinishResultAllowedIpOne,
            FinishStep::AllowedIp => Msg::FinishResultAllowedIp,
            FinishStep::Archives if one => Msg::FinishResultArchivesOne,
            FinishStep::Archives => Msg::FinishResultArchives,
            FinishStep::Vault => Msg::FinishResultVault,
        };
        let mut notes = String::new();
        for note in &self.notes {
            notes.push_str("; ");
            notes.push_str(note);
        }
        SummaryRow {
            label: self.step.label(),
            value: Datum::Msg {
                msg,
                args: Box::new([
                    Arg::Text(self.outcome.as_str().into()),
                    Arg::Count(self.count.into()),
                    Arg::Text(notes.into_boxed_str()),
                ]),
            },
        }
    }
}

fn held_back(domain: &CatchAllDomain) -> Block {
    let mut sample = domain.held_sample.join(", ");
    if domain.held_sample.len() < domain.held as usize {
        sample.push_str(", ...");
    }
    Block::notice(
        Level::Warn,
        if domain.held == 1 {
            Msg::NoticeCatchAllHeldOne
        } else {
            Msg::NoticeCatchAllHeld
        },
        Box::new([
            Arg::Text(domain.name.as_str().into()),
            Arg::Count(domain.held.into()),
            Arg::Text(sample.into_boxed_str()),
        ]),
    )
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/verify/tests.rs"]
mod tests;
