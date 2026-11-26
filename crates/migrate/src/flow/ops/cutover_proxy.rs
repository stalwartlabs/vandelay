/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use crate::flow::id::{ActionId, DownloadKind, GuideId, StepId, TableId};
use crate::flow::msg::{Arg, Msg};
use crate::flow::table::SelectionSummary;
use crate::flow::view::{
    ActionView, Block, ChoiceView, DownloadTarget, DownloadView, Level, StepView, SummaryRow,
};
use crate::jobs::CutoverMode;
use crate::project::ProjectError;

use super::OpsCtx;
use super::tally::{Choices, Decisions, SECONDS_PER_MINUTE, Tally};

const SWITCH_ROWS: &str = "SELECT count(DISTINCT account_id) FROM switch_steps";

impl OpsCtx<'_> {
    pub(super) fn cutover_proxy_view(&self) -> Result<StepView, ProjectError> {
        let mut blocks = Vec::with_capacity(12);
        let elsewhere = match self.plan.cutover.mode {
            CutoverMode::Proxy => None,
            CutoverMode::None => Some((Level::Info, Msg::NoticeCopyOnlyMode)),
            CutoverMode::Domain => Some((Level::Warn, Msg::NoticeNotProxyMode)),
        };
        if let Some((level, msg)) = elsewhere {
            blocks.push(Block::notice(level, msg, Box::default()));
            return Ok(self.view(StepId::CutoverProxy, blocks));
        }
        let tally = Tally::read(self.conn)?;
        let hold_minutes = self
            .plan
            .cutover
            .hold_logins
            .duration()
            .as_secs()
            .div_ceil(SECONDS_PER_MINUTE);
        blocks.push(Block::notice(
            Level::Info,
            Msg::NoticeCutoverProxyIntro,
            Box::default(),
        ));
        blocks.push(Block::notice(
            Level::Info,
            Msg::NoticeHoldLogins,
            Box::new([Arg::Count(hold_minutes)]),
        ));
        blocks.push(Block::Summary {
            rows: vec![
                SummaryRow::count(Msg::SummaryReadyToSwitch, tally.ready),
                SummaryRow::count(Msg::SummaryInFlow, tally.in_flow),
                SummaryRow::count(Msg::SummarySwitched, tally.switched),
            ],
        });
        blocks.push(Block::Table {
            table: TableId::Accounts,
            selection: SelectionSummary {
                selected: tally.selected,
                matching: tally.total,
                total: tally.total,
            },
            bulk: vec![ActionId::Switch],
        });
        blocks.push(Block::Actions {
            actions: vec![
                ActionView::new(ActionId::Switch, tally.ready > 0)
                    .with_choice(ChoiceView::PasswordsDelivered { required: false }),
            ],
        });
        blocks.push(Block::Downloads {
            items: vec![DownloadView::from(DownloadTarget::File(
                DownloadKind::TemporaryPasswords,
            ))],
        });
        let journaled = self.count_of(SWITCH_ROWS)?;
        blocks.push(Block::Table {
            table: TableId::Switch,
            selection: SelectionSummary {
                selected: 0,
                matching: journaled,
                total: journaled,
            },
            bulk: vec![ActionId::ContinueAnyway, ActionId::RetryStep],
        });
        decisions(tally.decisions, tally.choices, &mut blocks);
        blocks.push(Block::Guide {
            guide: GuideId::Proxy,
        });
        Ok(self.view(StepId::CutoverProxy, blocks))
    }
}

fn decisions(decisions: Decisions, choices: Choices, blocks: &mut Vec<Block>) {
    let Decisions {
        partial_export,
        step_failed,
        verify_failed,
    } = decisions;
    let mut waiting_any = false;
    for (waiting, msg) in [
        (partial_export, Msg::DecisionPartialExport),
        (step_failed, Msg::DecisionStepFailed),
        (verify_failed, Msg::DecisionVerifyFailed),
    ] {
        if waiting > 0 {
            waiting_any = true;
            blocks.push(Block::notice(
                Level::Warn,
                msg,
                Box::new([Arg::Count(waiting)]),
            ));
        }
    }
    if !waiting_any {
        return;
    }
    if choices.skippable > 0 {
        blocks.push(Block::notice(
            Level::Info,
            Msg::DecisionSkip,
            Box::default(),
        ));
    }
    blocks.push(Block::Actions {
        actions: vec![
            ActionView::new(ActionId::ContinueAnyway, choices.continuable > 0),
            ActionView::new(ActionId::RetryStep, choices.retryable > 0),
            ActionView::new(ActionId::AcceptVerify, choices.acceptable > 0),
        ],
    });
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/cutover_proxy/tests.rs"]
mod tests;
