/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use rusqlite::Connection;

use crate::flow::id::{ActionId, DownloadKind, StepId, TableId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::SelectionSummary;
use crate::flow::view::{
    ActionView, Block, CheckRow, CheckStatus, Datum, DownloadTarget, DownloadView, Level, StepView,
    SummaryRow,
};
use crate::jobs::CutoverMode;
use crate::project::ProjectError;
use crate::scheduler::{self, ChecklistRow, ChecklistStatus};
use crate::state::audit::AuditAction;

use super::OpsCtx;
use super::tally::SECONDS_PER_MINUTE;

const DOMAINS: &str = "SELECT d.source, d.mx_confirmed_at IS NOT NULL, \
     s.at FROM domains d LEFT JOIN \
     (SELECT lower(json_extract(detail, '$.domain')) AS domain, max(at) AS at FROM audit \
     WHERE action = ?1 AND object = ?2 GROUP BY 1) s ON s.domain = lower(d.source) \
     ORDER BY d.source";
const SWITCHING: &str = "SELECT id FROM accounts WHERE state LIKE 'switching.%' ORDER BY id";

struct Domain {
    name: Box<str>,
    mx_confirmed: bool,
    swept_since: Option<i64>,
}

#[derive(Default)]
struct DomainCounts {
    stale: u64,
    blocking: u64,
    switching: u64,
    swept: u64,
    sweeping: u64,
}

impl OpsCtx<'_> {
    pub(super) fn cutover_domain_view(&self) -> Result<StepView, ProjectError> {
        let mut blocks = Vec::with_capacity(8);
        let elsewhere = match self.plan.cutover.mode {
            CutoverMode::Domain => None,
            CutoverMode::None => Some((Level::Info, Msg::NoticeCopyOnlyMode)),
            CutoverMode::Proxy => Some((Level::Warn, Msg::NoticeNotDomainMode)),
        };
        if let Some((level, msg)) = elsewhere {
            blocks.push(Block::notice(level, msg, Box::default()));
            return Ok(self.view(StepId::CutoverDomain, blocks));
        }
        let domains = domains(self.conn)?;
        if domains.is_empty() {
            blocks.push(Block::notice(
                Level::Info,
                Msg::NoticeNoDomains,
                Box::default(),
            ));
            return Ok(self.view(StepId::CutoverDomain, blocks));
        }
        let max_delta_age = self.plan.cutover.max_delta_age.duration();
        let rows = scheduler::domain_checklist(self.conn, None, self.now, max_delta_age)?;
        let switching = switching(self.conn)?;
        let max_minutes = Arg::Count(max_delta_age.as_secs().div_ceil(SECONDS_PER_MINUTE));
        let mut checks = Vec::with_capacity(domains.len() * 4);
        let mut progress = Vec::new();
        let mut mx_ready = false;
        let mut rest = rows.as_slice();
        for domain in &domains {
            let (mine, tail) =
                rest.split_at(rest.partition_point(|row| *row.domain <= *domain.name));
            rest = tail;
            let counts = DomainCounts::of(mine, &switching, domain.swept_since);
            let name = || Arg::Text(domain.name.clone());
            checks.push(CheckRow::new(
                if domain.mx_confirmed {
                    CheckStatus::Ok
                } else {
                    CheckStatus::Pending
                },
                Msg::CheckMxTtl,
                Box::new([name()]),
            ));
            checks.push(if counts.blocking > 0 {
                CheckRow::new(
                    CheckStatus::Error,
                    Msg::CheckDeltasBlocking,
                    Box::new([name(), Arg::Count(counts.blocking)]),
                )
            } else if counts.stale > 0 {
                CheckRow::new(
                    CheckStatus::Warn,
                    Msg::CheckDeltasStale,
                    Box::new([name(), Arg::Count(counts.stale), max_minutes.clone()]),
                )
            } else {
                CheckRow::new(
                    CheckStatus::Ok,
                    Msg::CheckDeltasFresh,
                    Box::new([name(), max_minutes.clone()]),
                )
            });
            checks.push(if domain.mx_confirmed {
                CheckRow::new(CheckStatus::Ok, Msg::CheckMxConfirmed, Box::new([name()]))
            } else {
                CheckRow::new(
                    CheckStatus::Pending,
                    Msg::CheckMxPending,
                    Box::new([name()]),
                )
            });
            if domain.mx_confirmed {
                checks.push(if counts.switching > 0 {
                    CheckRow::new(
                        CheckStatus::Pending,
                        Msg::CheckFinalDelta,
                        Box::new([name(), Arg::Count(counts.switching)]),
                    )
                } else {
                    CheckRow::new(
                        CheckStatus::Ok,
                        Msg::CheckFinalDeltaDone,
                        Box::new([name()]),
                    )
                });
            }
            if counts.blocking == 0 && !domain.mx_confirmed {
                mx_ready = true;
            }
            if counts.swept < counts.sweeping {
                progress.push(SummaryRow {
                    label: Msg::SummaryDeltaSweep,
                    value: Datum::Msg {
                        msg: Msg::SummarySweepProgress,
                        args: Box::new([Arg::Count(counts.swept), Arg::Count(counts.sweeping)]),
                    },
                });
            }
        }
        blocks.push(Block::Checks { rows: checks });
        blocks.push(Block::notice(
            Level::Info,
            Msg::NoticeAutodiscover,
            Box::default(),
        ));
        if !progress.is_empty() {
            blocks.push(Block::Summary { rows: progress });
        }
        let total = u64::try_from(rows.len()).unwrap_or(u64::MAX);
        blocks.push(Block::Table {
            table: TableId::DomainChecklist,
            selection: SelectionSummary {
                selected: 0,
                matching: total,
                total,
            },
            bulk: Vec::new(),
        });
        let pending_mx = domains.iter().any(|domain| !domain.mx_confirmed);
        blocks.push(Block::Actions {
            actions: vec![
                ActionView::new(ActionId::DeltaSweep, pending_mx),
                ActionView::new(ActionId::ConfirmMx, mx_ready),
            ],
        });
        blocks.push(Block::Downloads {
            items: [
                DownloadKind::TemporaryPasswords,
                DownloadKind::UsersCsv,
                DownloadKind::UsersJson,
                DownloadKind::UsersLdif,
            ]
            .into_iter()
            .map(|kind| DownloadView::from(DownloadTarget::File(kind)))
            .collect(),
        });
        Ok(self.view(StepId::CutoverDomain, blocks))
    }
}

fn domains(conn: &Connection) -> Result<Vec<Domain>, ProjectError> {
    let mut select = conn.prepare_cached(DOMAINS)?;
    let mut rows = select.query([AuditAction::Action.as_str(), ActionId::DeltaSweep.name()])?;
    let mut domains = Vec::new();
    while let Some(row) = rows.next()? {
        domains.push(Domain {
            name: row.get::<_, String>(0)?.into_boxed_str(),
            mx_confirmed: row.get(1)?,
            swept_since: row.get(2)?,
        });
    }
    Ok(domains)
}

fn switching(conn: &Connection) -> Result<Vec<i64>, ProjectError> {
    let mut select = conn.prepare_cached(SWITCHING)?;
    let mut rows = select.query([])?;
    let mut ids = Vec::new();
    while let Some(row) = rows.next()? {
        ids.push(row.get(0)?);
    }
    Ok(ids)
}

impl DomainCounts {
    fn of(rows: &[ChecklistRow], switching: &[i64], swept_since: Option<i64>) -> DomainCounts {
        let mut counts = DomainCounts::default();
        for row in rows {
            match row.status {
                ChecklistStatus::Stale => counts.stale += 1,
                ChecklistStatus::Blocking => counts.blocking += 1,
                ChecklistStatus::Ready | ChecklistStatus::Switched { .. } => {}
            }
            if let Some(since) = swept_since
                && matches!(
                    row.status,
                    ChecklistStatus::Ready | ChecklistStatus::Stale | ChecklistStatus::Blocking
                )
            {
                counts.sweeping += 1;
                if row
                    .last_delta
                    .is_some_and(|delta| delta.unix_timestamp() >= since)
                {
                    counts.swept += 1;
                }
            }
            if switching.binary_search(&row.account.get()).is_ok() {
                counts.switching += 1;
            }
        }
        counts
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/cutover_domain/tests.rs"]
mod tests;
