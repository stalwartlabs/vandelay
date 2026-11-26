/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;
use std::ops::RangeInclusive;

use crate::flow::id::{ActionId, StepId, TableId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::SelectionSummary;
use crate::flow::view::{ActionView, Block, Datum, Level, StepView, SummaryRow};
use crate::jobs::{JobState, TaskKind, TaskStatus};
use crate::plan::CutoverMode;
use crate::project::ProjectError;
use crate::scheduler::Discovery;
use crate::state::page::DASHBOARD_LISTED;

use super::discovery::stamp;
use super::verify::finished_at;
use super::{Facts, OpsCtx, STATE_LABELS};

const ACCOUNTS: &str = "SELECT a.state, a.hold, a.mode, a.boundary_at IS NOT NULL, p.size, \
     coalesce(m.bytes, 0) FROM accounts a JOIN principals p ON p.id = a.principal \
     LEFT JOIN (SELECT t.account_id, sum(x.meter_bytes) AS bytes FROM tasks t \
     JOIN attempts x ON x.task_id = t.id WHERE t.account_id IS NOT NULL \
     AND json_extract(t.kind, '$.type') IN ('archive', 'export', 'catchUp') \
     GROUP BY t.account_id) m ON m.account_id = a.id";
const FAILED_TASKS: &str = "SELECT a.state, a.hold, a.mode, a.boundary_at IS NOT NULL, \
     t.account_id, t.kind FROM tasks t JOIN accounts a ON a.id = t.account_id \
     WHERE t.status = ?1 ORDER BY t.account_id";
const STATES: usize = STATE_LABELS.len();
const COPY_PENDING: RangeInclusive<usize> = JobState::Selected.slot()..=JobState::Copying.slot();
const COPY_DONE: RangeInclusive<usize> = JobState::Synced.slot()..=JobState::Completed.slot();
const BULK: [ActionId; 5] = [
    ActionId::Pause,
    ActionId::Resume,
    ActionId::RetryFailed,
    ActionId::Delta,
    ActionId::Switch,
];

#[derive(Debug, Default)]
struct Counts {
    states: [u64; STATES],
    running: u64,
    pausable: u64,
    paused: u64,
    failed: u64,
    deltas: u64,
    switchable: u64,
    copied: u64,
    total: Option<u64>,
}

impl Counts {
    fn read(ctx: &OpsCtx<'_>) -> Result<Counts, ProjectError> {
        let mut counts = Counts {
            total: Some(0),
            ..Counts::default()
        };
        let mut select = ctx.conn.prepare_cached(ACCOUNTS)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let facts = Facts::read(row)?;
            let state = facts.state;
            if matches!(state, JobState::Discovered) {
                continue;
            }
            if let Some(count) = counts.states.get_mut(state.slot()) {
                *count += 1;
            }
            let size = row
                .get::<_, Option<i64>>(4)?
                .and_then(|size| u64::try_from(size).ok());
            if !matches!(state, JobState::Skipped { .. }) {
                counts.total = counts
                    .total
                    .zip(size)
                    .map(|(total, size)| total.saturating_add(size));
            }
            if matches!(
                state,
                JobState::Synced
                    | JobState::Switching { .. }
                    | JobState::Switched
                    | JobState::Verified
                    | JobState::Completed
            ) {
                let copied = match size {
                    Some(size) => size,
                    None => u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
                };
                counts.copied = counts.copied.saturating_add(copied);
            }
            counts.running += u64::from(matches!(
                state,
                JobState::Archiving | JobState::Copying | JobState::Switching { .. }
            ));
            counts.paused += u64::from(facts.hold.paused);
            counts.pausable += u64::from(!facts.hold.paused && !state.is_closed());
            counts.deltas += u64::from(facts.takes_delta());
            counts.switchable += u64::from(facts.switchable());
        }
        drop(rows);
        counts.failed = ctx.retryable_accounts()?;
        Ok(counts)
    }
}

impl OpsCtx<'_> {
    fn retryable_accounts(&self) -> Result<u64, ProjectError> {
        let mut select = self.conn.prepare_cached(FAILED_TASKS)?;
        let mut rows = select.query([TaskStatus::Failed.as_str()])?;
        let mut counted = None;
        let mut accounts = 0;
        while let Some(row) = rows.next()? {
            let account: i64 = row.get(4)?;
            if counted == Some(account) {
                continue;
            }
            let kind: TaskKind = row
                .get_ref(5)?
                .as_str()
                .ok()
                .and_then(|kind| serde_json::from_str(kind).ok())
                .ok_or(ProjectError::StateMalformed { what: "tasks.kind" })?;
            let facts = Facts::read(row)?;
            if !matches!(facts.state, JobState::Discovered)
                && !facts.state.is_closed()
                && facts.retries(kind)
            {
                counted = Some(account);
                accounts += 1;
            }
        }
        Ok(accounts)
    }

    pub(super) fn dashboard_view(&self) -> Result<StepView, ProjectError> {
        let counts = Counts::read(self)?;
        let accounts: u64 = counts.states.iter().sum();
        let listed = self.count_of(DASHBOARD_LISTED)?;
        let mut rows = Vec::with_capacity(STATES + 1);
        rows.extend(
            STATE_LABELS
                .iter()
                .zip(counts.states)
                .filter(|(_, count)| *count > 0)
                .map(|(label, count)| SummaryRow::count(*label, count)),
        );
        rows.push(SummaryRow {
            label: Msg::SummaryCopied,
            value: match counts.total {
                Some(total) => Datum::Msg {
                    msg: Msg::SummaryCopiedOf,
                    args: Box::new([Arg::Bytes(counts.copied), Arg::Bytes(total)]),
                },
                None => Datum::Bytes(counts.copied),
            },
        });
        let proxy = self.plan.cutover.mode == CutoverMode::Proxy;
        let enabled = |action: ActionId| match action {
            ActionId::Pause => counts.pausable > 0,
            ActionId::Stop => counts.running > 0,
            ActionId::Resume => counts.paused > 0,
            ActionId::RetryFailed => counts.failed > 0,
            ActionId::Delta => counts.deltas > 0,
            ActionId::Switch => proxy && counts.switchable > 0,
            _ => accounts > 0,
        };
        let discover = self
            .plan
            .discover_action(Discovery::pending(self.conn, self.now)?);
        let bulk = BULK
            .iter()
            .copied()
            .filter(|&action| action != ActionId::Switch || proxy)
            .collect();
        let mut blocks = Vec::with_capacity(5);
        blocks.push(Block::Summary { rows });
        let waiting: u64 = counts
            .states
            .get(COPY_PENDING)
            .map_or(0, |s| s.iter().sum());
        let copied: u64 = counts.states.get(COPY_DONE).map_or(0, |s| s.iter().sum());
        if waiting == 0 && copied > 0 {
            blocks.push(Block::notice(
                Level::Info,
                Msg::NoticeCopyDone,
                Box::new([Arg::Count(copied), Arg::Bytes(counts.copied)]),
            ));
        }
        if let Some(at) = finished_at(self.conn, self.now)? {
            blocks.push(Block::notice(
                Level::Info,
                Msg::NoticeMigrationFinishedDashboard,
                Box::new([stamp(at)]),
            ));
        }
        blocks.extend([
            Block::Table {
                table: TableId::Dashboard,
                selection: SelectionSummary {
                    selected: 0,
                    matching: listed,
                    total: listed,
                },
                bulk,
            },
            Block::Actions {
                actions: iter::once(discover)
                    .chain(
                        [
                            ActionId::Pause,
                            ActionId::Resume,
                            ActionId::Stop,
                            ActionId::RetryFailed,
                            ActionId::Delta,
                            ActionId::Switch,
                        ]
                        .into_iter()
                        .filter(|&action| action != ActionId::Switch || proxy)
                        .map(|action| ActionView::new(action, enabled(action))),
                    )
                    .collect(),
            },
        ]);
        Ok(self.view(StepId::Dashboard, blocks))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/dashboard/tests.rs"]
mod tests;
