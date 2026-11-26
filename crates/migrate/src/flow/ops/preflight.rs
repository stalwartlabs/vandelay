/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use rusqlite::{Error as SqlError, OptionalExtension};

use crate::flow::id::{ActionId, StepId, TableId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::SelectionSummary;
use crate::flow::view::{
    ActionView, Block, CheckRow, CheckStatus, Datum, Level, StepView, SummaryRow,
};
use crate::jobs::TaskKind;
use crate::plan::{CutoverMode, Scope};
use crate::preflight::report::{self, Check, CheckCode, PreflightReport, SampleRow};
use crate::project::ProjectError;
use crate::scheduler::{OPEN_ACCOUNT, ProjectRun, open_account, project_pending};
use crate::state::audit::AuditAction;

use super::OpsCtx;
use super::discovery::stamp;

const PROJECT_STAGES: [TaskKind; 3] =
    [TaskKind::Discover, TaskKind::Preflight, TaskKind::Provision];
const DISABLED_OPEN: &str = concat!(
    "SELECT p.address FROM accounts JOIN principals p ON p.id = accounts.principal WHERE ",
    open_account!(),
    " AND p.disabled = 1 ORDER BY accounts.id"
);
const LOSSES: &str = "SELECT count(*) FROM losses";
const DISABLED_SAMPLE: u64 = 5;
const PROVISIONED_SAMPLE: i64 = 5;
const PROVISIONED: &str = "SELECT kind, key, n, total FROM (SELECT kind, key, \
     row_number() OVER (PARTITION BY kind ORDER BY key) AS n, \
     count(*) OVER (PARTITION BY kind) AS total FROM provisioned WHERE origin <> 'intent') \
     WHERE n <= ?1 ORDER BY kind, n";
const LAST_PROVISION: &str = "SELECT detail FROM audit WHERE action = ?1 AND object = 'project' \
     ORDER BY id DESC LIMIT 1";

impl OpsCtx<'_> {
    fn provisioned(&self) -> Result<(Option<Block>, Option<Box<str>>), ProjectError> {
        let mut rows = Vec::new();
        let mut counts = String::new();
        let last: Option<String> = self
            .conn
            .prepare_cached(LAST_PROVISION)?
            .query_row([AuditAction::Provision.as_str()], |row| row.get(0))
            .optional()?;
        if let Some(last) = last {
            rows.push(SummaryRow {
                label: Msg::SummaryProvisionLast,
                value: Datum::Text(last.into_boxed_str()),
            });
        }
        let mut select = self.conn.prepare_cached(PROVISIONED)?;
        let mut found = select.query([PROVISIONED_SAMPLE])?;
        let mut current: Option<(Msg, u64, String)> = None;
        while let Some(row) = found.next()? {
            let kind = row.get_ref(0)?.as_str().map_err(SqlError::from)?;
            let key = row.get_ref(1)?.as_str().map_err(SqlError::from)?;
            let n: i64 = row.get(2)?;
            let total: i64 = row.get(3)?;
            let Some(&(label, one, many)) = provisioned_kind(kind) else {
                continue;
            };
            if n == 1 {
                rows.extend(current.take().map(provisioned_row));
                if !counts.is_empty() {
                    counts.push_str(", ");
                }
                let _ = write!(counts, "{total} {}", if total == 1 { one } else { many });
                current = Some((label, u64::try_from(total).unwrap_or(0), String::new()));
            }
            if let Some((_, total, sample)) = &mut current {
                if !sample.is_empty() {
                    sample.push_str(", ");
                }
                sample.push_str(key);
                if n == PROVISIONED_SAMPLE && *total > PROVISIONED_SAMPLE.cast_unsigned() {
                    sample.push_str(", ...");
                }
            }
        }
        rows.extend(current.map(provisioned_row));
        Ok((
            (!rows.is_empty()).then_some(Block::Summary { rows }),
            (!counts.is_empty()).then(|| counts.into_boxed_str()),
        ))
    }

    fn disabled_notice(&self) -> Result<Option<Block>, ProjectError> {
        let mut select = self.conn.prepare_cached(DISABLED_OPEN)?;
        let mut rows = select.query(OPEN_ACCOUNT)?;
        let mut count = 0_u64;
        let mut sample = String::new();
        while let Some(row) = rows.next()? {
            if count < DISABLED_SAMPLE {
                if count > 0 {
                    sample.push_str(", ");
                }
                sample.push_str(row.get_ref(0)?.as_str().map_err(SqlError::from)?);
            } else if count == DISABLED_SAMPLE {
                sample.push_str(", ...");
            }
            count += 1;
        }
        Ok((count > 0).then(|| {
            Block::notice(
                Level::Warn,
                if count == 1 {
                    Msg::NoticePreflightDisabledOne
                } else {
                    Msg::NoticePreflightDisabled
                },
                Box::new([Arg::Count(count), Arg::Text(sample.into_boxed_str())]),
            )
        }))
    }

    pub(super) fn preflight_view(&self) -> Result<StepView, ProjectError> {
        let report = PreflightReport::latest(self.conn)?;
        let current = report
            .as_ref()
            .is_some_and(|report| report.plan == self.fingerprint);
        let mut blocks = Vec::with_capacity(4);
        match &report {
            None => blocks.push(Block::notice(
                Level::Info,
                Msg::NoticePreflightNotRun,
                Box::default(),
            )),
            Some(_) if !current => blocks.push(Block::notice(
                Level::Warn,
                Msg::NoticePreflightStale,
                Box::default(),
            )),
            Some(_) => {}
        }
        let status = report
            .as_ref()
            .filter(|_| current)
            .and_then(PreflightReport::status);
        let passed = status.is_some_and(|status| status != report::CheckStatus::Error);
        let refused = status == Some(report::CheckStatus::Error);
        if let Some(report) = report {
            let unreachable = self.plan.scope == Scope::Server
                && report.checks.iter().any(|check| {
                    check.code == CheckCode::SourceAccess
                        && check.status == report::CheckStatus::Error
                });
            blocks.push(Block::Checks {
                rows: report.checks.into_iter().map(CheckRow::from).collect(),
            });
            if unreachable {
                blocks.push(Block::notice(
                    Level::Info,
                    Msg::NoticePreflightDropAccount,
                    Box::default(),
                ));
            }
            let mut rows = Vec::with_capacity(1 + report.sample.len());
            rows.push(SummaryRow {
                label: Msg::SummaryPreflightAt,
                value: Datum::Time(report.at),
            });
            rows.extend(report.sample.into_iter().map(SummaryRow::from));
            blocks.push(Block::Summary { rows });
        }
        blocks.extend(self.disabled_notice()?);
        let cutover = &self.plan.cutover;
        let asks = cutover.mode == CutoverMode::Proxy && cutover.auto_switch;
        let offer = |action: ActionId, enabled: bool| {
            if asks {
                ActionView::asking(action, enabled)
            } else {
                ActionView::new(action, enabled)
            }
        };
        let pipeline =
            self.plan.sides_ready() && !refused && !self.preflight_live && !self.project_busy()?;
        let provision = ProjectRun::read(self.conn, TaskKind::Provision, self.now)?;
        if !matches!(provision, ProjectRun::Never) {
            let (summary, counts) = self.provisioned()?;
            let notice = match (&provision, counts) {
                (ProjectRun::Ended { at, failed: None }, Some(counts)) => Some(Block::notice(
                    Level::Info,
                    Msg::ProjectRunProvisioned,
                    Box::new([
                        Arg::Msg(ActionId::Provision.label()),
                        stamp(*at),
                        Arg::Text(counts),
                    ]),
                )),
                _ => provision.notice(ActionId::Provision),
            };
            blocks.extend(notice);
            blocks.extend(summary);
        }
        blocks.push(Block::Actions {
            actions: vec![
                ActionView::new(ActionId::Preflight, true),
                ActionView::new(ActionId::Provision, passed),
                offer(ActionId::Run, passed),
                offer(ActionId::Pipeline, pipeline),
            ],
        });
        let losses = self.count_of(LOSSES)?;
        if losses > 0 {
            blocks.push(Block::Table {
                table: TableId::Losses,
                selection: SelectionSummary {
                    selected: 0,
                    matching: losses,
                    total: losses,
                },
                bulk: Vec::new(),
            });
        }
        Ok(self.view(StepId::Preflight, blocks))
    }

    fn project_busy(&self) -> Result<bool, ProjectError> {
        for kind in PROJECT_STAGES {
            if project_pending(self.conn, kind, self.now)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

impl From<Check> for CheckRow {
    fn from(check: Check) -> CheckRow {
        let title = check.code.title();
        let (one, many) = check.code.counted();
        let (msg, args): (Msg, Box<[Arg]>) = match check.affected {
            0 => (title, Box::default()),
            1 => (one, Box::new([Arg::Msg(title)])),
            affected => (many, Box::new([Arg::Msg(title), Arg::Count(affected)])),
        };
        CheckRow {
            status: match check.status {
                report::CheckStatus::Ok => CheckStatus::Ok,
                report::CheckStatus::Warn => CheckStatus::Warn,
                report::CheckStatus::Error => CheckStatus::Error,
            },
            msg,
            args,
            why: (!check.detail.is_empty()).then_some(check.detail),
        }
    }
}

fn provisioned_kind(kind: &str) -> Option<&'static (Msg, &'static str, &'static str)> {
    hashify::map!(
        kind.as_bytes(),
        (Msg, &'static str, &'static str),
        "domain" => (Msg::SummaryProvisionedDomains, "domain", "domains"),
        "dkim" => (Msg::SummaryProvisionedDkim, "DKIM key", "DKIM keys"),
        "group" => (Msg::SummaryProvisionedGroups, "group", "groups"),
        "list" => (Msg::SummaryProvisionedLists, "mailing list", "mailing lists"),
        "user" => (Msg::SummaryProvisionedUsers, "account", "accounts"),
        "resource" => (Msg::SummaryProvisionedResources, "resource", "resources"),
    )
}

fn provisioned_row((label, total, sample): (Msg, u64, String)) -> SummaryRow {
    SummaryRow {
        label,
        value: Datum::Msg {
            msg: Msg::SummaryProvisionedCount,
            args: Box::new([Arg::Count(total), Arg::Text(sample.into_boxed_str())]),
        },
    }
}

impl From<SampleRow> for SummaryRow {
    fn from(sample: SampleRow) -> SummaryRow {
        let mut counts = String::new();
        for count in &sample.counts {
            if !counts.is_empty() {
                counts.push_str(", ");
            }
            let _ = write!(counts, "{} {}", count.ty.0.label(), count.counts.new);
        }
        if let Some((first, rest)) = sample.named_roles.split_first() {
            let separator = if counts.is_empty() { "" } else { "; " };
            let _ = write!(
                counts,
                "{separator}folders matched to roles by name: {} ({})",
                first.folder, first.role
            );
            for named in rest {
                let _ = write!(counts, ", {} ({})", named.folder, named.role);
            }
        }
        if let Some(failed) = &sample.failed {
            let separator = if counts.is_empty() { "" } else { "; " };
            let _ = write!(counts, "{separator}failed: {failed}");
        }
        SummaryRow {
            label: Msg::SummaryPreflightSample,
            value: Datum::Msg {
                msg: Msg::PreflightSampleRow,
                args: Box::new([
                    Arg::Text(sample.address),
                    Arg::Text(counts.into_boxed_str()),
                ]),
            },
        }
    }
}

impl CheckCode {
    pub const fn counted(self) -> (Msg, Msg) {
        match self {
            CheckCode::Passwords => (
                Msg::PreflightCheckTemporaryOne,
                Msg::PreflightCheckTemporary,
            ),
            CheckCode::Disk => (Msg::PreflightCheckSizelessOne, Msg::PreflightCheckSizeless),
            _ => (Msg::PreflightCheckAccount, Msg::PreflightCheckAccounts),
        }
    }

    pub const fn title(self) -> Msg {
        match self {
            CheckCode::TargetReachable => Msg::PreflightTargetReachable,
            CheckCode::TargetVersion => Msg::PreflightTargetVersion,
            CheckCode::TargetPermissions => Msg::PreflightTargetPermissions,
            CheckCode::TargetSuperuser => Msg::PreflightTargetSuperuser,
            CheckCode::TargetLimits => Msg::PreflightTargetLimits,
            CheckCode::SourceAccess => Msg::PreflightSourceAccess,
            CheckCode::Disk => Msg::PreflightDisk,
            CheckCode::ProjectPermissions => Msg::PreflightProjectPermissions,
            CheckCode::Passwords => Msg::PreflightPasswords,
            CheckCode::Conflicts => Msg::PreflightConflicts,
            CheckCode::InventoryLosses => Msg::PreflightInventoryLosses,
            CheckCode::SharedMailboxes => Msg::PreflightSharedMailboxes,
            CheckCode::Proxy => Msg::PreflightProxy,
            CheckCode::CatchAll => Msg::PreflightCatchAll,
            CheckCode::DryRun => Msg::PreflightDryRun,
            CheckCode::Discovery => Msg::PreflightDiscovery,
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/preflight/tests.rs"]
mod tests;
