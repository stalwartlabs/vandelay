/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;

use rusqlite::{OptionalExtension, Row};
use time::OffsetDateTime;

use crate::flow::api::OverrideKey;
use crate::flow::id::{ActionId, StepId};
use crate::flow::msg::Msg;
use crate::flow::value::Value;
use crate::flow::view::{ActionView, Block, ChoiceView, Datum, OverrideView, StepView, SummaryRow};
use crate::jobs::{AccountId, JobEvent, JobState, SkipReason, TaskStatus};
use crate::plan::{CutoverMode, PasswordPolicy, Scope};
use crate::project::ProjectError;

use super::{Facts, OpsCtx};

const ACCOUNT: &str = "SELECT a.state, a.hold, a.mode, a.boundary_at IS NOT NULL, \
     a.target_address, a.target_id, \
     json_extract(a.failure, '$.text'), a.last_delta_at, p.address, p.size, \
     json_extract(p.item_counts, '$.total'), p.login_forms \
     FROM accounts a JOIN principals p ON p.id = a.principal WHERE a.id = ?1";
const ARCHIVES: &str = "SELECT path FROM archives WHERE account = ?1 ORDER BY n";
const RUNNING: &str = "SELECT EXISTS (SELECT 1 FROM tasks WHERE account_id = ?1 AND status = ?2)";
const PROVISIONED: &str = "SELECT EXISTS (SELECT 1 FROM provisioned WHERE lower(key) = lower(?1) \
     AND kind IN ('user', 'group', 'resource'))";
const ACTIONS: [ActionId; 7] = [
    ActionId::Delta,
    ActionId::Switch,
    ActionId::Rerun,
    ActionId::Skip,
    ActionId::Unskip,
    ActionId::Pause,
    ActionId::Resume,
];

struct Detail {
    facts: Facts,
    target: Box<str>,
    target_id: Option<Box<str>>,
    failure: Option<Box<str>>,
    last_delta: Option<i64>,
    source: Box<str>,
    size: Option<i64>,
    items: Option<i64>,
    login_forms: Box<str>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Idle,
    Running,
}

impl Detail {
    fn from_row(row: &Row<'_>) -> Result<Detail, ProjectError> {
        Ok(Detail {
            facts: Facts::read(row)?,
            target: row.get(4)?,
            target_id: row.get(5)?,
            failure: row.get(6)?,
            last_delta: row.get(7)?,
            source: row.get(8)?,
            size: row.get(9)?,
            items: row.get(10)?,
            login_forms: row.get(11)?,
        })
    }

    fn enabled(&self, action: ActionId, activity: Activity) -> bool {
        let facts = self.facts;
        let paused = facts.hold.paused;
        match action {
            ActionId::Delta => facts.takes_delta(),
            ActionId::Switch => facts.allows(JobEvent::SwitchRequested),
            ActionId::Rerun => activity == Activity::Idle && facts.allows(JobEvent::Rerun),
            ActionId::Skip => facts.allows(JobEvent::Skip(SkipReason::Operator)),
            ActionId::Unskip => facts.allows(JobEvent::Unskip),
            ActionId::Pause => !paused && !facts.state.is_closed(),
            ActionId::Resume => paused && !facts.state.is_closed(),
            _ => false,
        }
    }
}

impl OpsCtx<'_> {
    pub(super) fn detail_view(&self, id: AccountId) -> Result<StepView, ProjectError> {
        let detail = self
            .conn
            .prepare_cached(ACCOUNT)?
            .query_row([id.get()], |row| Ok(Detail::from_row(row)))
            .optional()?
            .ok_or(ProjectError::UnknownAccount { id: id.get() })??;
        let running: bool = self
            .conn
            .prepare_cached(RUNNING)?
            .query_row((id.get(), TaskStatus::Running.as_str()), |row| row.get(0))?;
        let activity = if running {
            Activity::Running
        } else {
            Activity::Idle
        };
        let mut rows = vec![
            SummaryRow::text(Msg::ColAddress, &detail.source),
            SummaryRow {
                label: Msg::ColState,
                value: Datum::Msg {
                    msg: detail.facts.state.label(),
                    args: Box::default(),
                },
            },
            SummaryRow::text(Msg::SummaryTargetAccount, &detail.target),
            SummaryRow {
                label: Msg::SummaryTargetId,
                value: detail
                    .target_id
                    .as_deref()
                    .map_or(Datum::Absent, |target| Datum::Text(target.into())),
            },
            SummaryRow {
                label: Msg::ColSize,
                value: count(detail.size).map_or(Datum::Absent, Datum::Bytes),
            },
            SummaryRow {
                label: Msg::ColItems,
                value: count(detail.items).map_or(Datum::Absent, Datum::Count),
            },
        ];
        self.archives(id, &mut rows)?;
        rows.push(SummaryRow {
            label: Msg::ColLastDelta,
            value: detail
                .last_delta
                .and_then(|at| OffsetDateTime::from_unix_timestamp(at).ok())
                .map_or(Datum::Absent, Datum::Time),
        });
        if let Some(failure) = &detail.failure {
            rows.push(SummaryRow::text(Msg::ColFailure, failure));
        }
        let blocks = vec![
            Block::Summary { rows },
            Block::TypeCounts {
                rows: self.type_counts(id)?,
            },
            Block::Overrides {
                account: id,
                rows: self.overrides(&detail)?,
            },
            Block::Actions {
                actions: ACTIONS
                    .into_iter()
                    .filter(|&action| {
                        action != ActionId::Switch || detail.facts.mode == CutoverMode::Proxy
                    })
                    .map(|action| {
                        let view = ActionView::new(action, detail.enabled(action, activity));
                        match action {
                            ActionId::Switch => {
                                view.with_choice(ChoiceView::PasswordsDelivered { required: false })
                            }
                            _ => view,
                        }
                    })
                    .collect(),
            },
        ];
        Ok(self.view(StepId::AccountDetail, blocks))
    }

    fn archives(&self, id: AccountId, rows: &mut Vec<SummaryRow>) -> Result<(), ProjectError> {
        let mut select = self.conn.prepare_cached(ARCHIVES)?;
        let mut paths = select.query([id.get()])?;
        let mut size = None;
        let mut measured = true;
        while let Some(row) = paths.next()? {
            let path: Box<str> = row.get(0)?;
            match fs::metadata(self.dir.root().join(&*path)) {
                Ok(meta) => size = Some(size.unwrap_or(0_u64).saturating_add(meta.len())),
                Err(_) => measured = false,
            }
            rows.push(SummaryRow {
                label: Msg::SummaryArchive,
                value: Datum::Text(path),
            });
        }
        if let Some(size) = size.filter(|_| measured) {
            rows.push(SummaryRow {
                label: Msg::SummaryArchiveSize,
                value: Datum::Bytes(size),
            });
        }
        Ok(())
    }

    fn overrides(&self, detail: &Detail) -> Result<Vec<OverrideView>, ProjectError> {
        let entry = self
            .plan
            .accounts
            .iter()
            .find(|entry| entry.address.as_str() == &*detail.source);
        let chosen = self.plan.scope == Scope::Account
            && self
                .plan
                .target
                .as_ref()
                .is_some_and(|target| target.account.is_some());
        let fixed = chosen
            || detail.facts.state.holds_target()
            || self
                .conn
                .prepare_cached(PROVISIONED)?
                .query_row([&*detail.target], |row| row.get::<_, bool>(0))?;
        let mut rows = Vec::with_capacity(OverrideKey::ALL.len());
        for &key in OverrideKey::ALL {
            let set = entry.map_or(Value::Absent, |entry| entry.get(key));
            let overridden = set != Value::Absent;
            let value = if overridden {
                set
            } else {
                self.effective(key, detail)?
            };
            let locked = match (key, chosen, fixed) {
                (OverrideKey::Target, true, _) => Some(Msg::OverrideTargetChosen),
                (OverrideKey::Target, false, true) => Some(Msg::OverrideTargetFixed),
                _ => None,
            };
            rows.push(OverrideView {
                key,
                value,
                overridden,
                enabled: locked.is_none(),
                reason: locked,
            });
        }
        Ok(rows)
    }

    fn effective(&self, key: OverrideKey, detail: &Detail) -> Result<Value, ProjectError> {
        let folders = &self.plan.data.folders;
        Ok(match key {
            OverrideKey::Target => Value::Text(detail.target.clone()),
            OverrideKey::LoginForms => {
                Value::List(serde_json::from_str(&detail.login_forms).map_err(|_| {
                    ProjectError::StateMalformed {
                        what: "principals.login_forms",
                    }
                })?)
            }
            OverrideKey::FoldersInclude => Value::list(&folders.include),
            OverrideKey::FoldersExclude => Value::list(&folders.exclude),
            OverrideKey::TemporaryPassword => {
                Value::Bool(self.plan.provisioning.passwords == PasswordPolicy::Temporary)
            }
            OverrideKey::Skip => {
                Value::Bool(matches!(detail.facts.state, JobState::Skipped { .. }))
            }
        })
    }
}

fn count(value: Option<i64>) -> Option<u64> {
    value.and_then(|value| u64::try_from(value).ok())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/flow/ops/detail/tests.rs"]
mod tests;
