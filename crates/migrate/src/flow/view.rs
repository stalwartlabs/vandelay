/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::api::{FinishSteps, OverrideKey};
use super::fields::FieldId;
use super::id::{ActionId, DownloadKind, GuideId, ReportFormat, StepId, TableId, TestId};
use super::msg::{Args, Msg};
use super::table::SelectionSummary;
use super::value::{Origin, Value};
use super::wire::TypeKey;
use crate::jobs::{AccountId, VerifyDepth};
use crate::plan::CutoverMode;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StepView {
    pub step: StepId,
    pub title: Msg,
    pub blocks: Vec<Block>,
    pub issues: Vec<Issue>,
    pub nav: Nav,
    pub cli: Box<str>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Block {
    Fields {
        section: Msg,
        advanced: bool,
        fields: Vec<FieldView>,
    },
    Overrides {
        account: AccountId,
        rows: Vec<OverrideView>,
    },
    Table {
        table: TableId,
        selection: SelectionSummary,
        bulk: Vec<ActionId>,
    },
    Checks {
        rows: Vec<CheckRow>,
    },
    Summary {
        rows: Vec<SummaryRow>,
    },
    TypeCounts {
        rows: Vec<TypeCountRow>,
    },
    Notice {
        level: Level,
        msg: Msg,
        args: Args,
    },
    Actions {
        actions: Vec<ActionView>,
    },
    Guide {
        guide: GuideId,
    },
    Downloads {
        items: Vec<DownloadView>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldView {
    pub id: FieldId,
    pub value: Value,
    pub origin: Origin,
    pub issue: Option<Issue>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverrideView {
    pub key: OverrideKey,
    pub value: Value,
    pub overridden: bool,
    pub enabled: bool,
    pub reason: Option<Msg>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    pub field: Option<FieldId>,
    pub level: Level,
    pub msg: Msg,
    pub args: Args,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Nav {
    pub back: Option<StepId>,
    pub next: Option<StepId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum CheckStatus {
    Pending,
    Ok,
    Absent,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRow {
    pub status: CheckStatus,
    pub msg: Msg,
    pub args: Args,
    pub why: Option<Box<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryRow {
    pub label: Msg,
    pub value: Datum,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum Datum {
    Text(Box<str>),
    Count(u64),
    Bytes(u64),
    Seconds(u64),
    Time(#[serde(with = "time::serde::rfc3339")] OffsetDateTime),
    Msg { msg: Msg, args: Args },
    Absent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Confirm {
    None,
    Required,
    Ask,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionView {
    pub action: ActionId,
    pub enabled: bool,
    pub confirm: Confirm,
    #[serde(default, skip_serializing_if = "ChoiceView::is_none")]
    pub choice: ChoiceView,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<Msg>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ChoiceView {
    #[default]
    None,
    Depth {
        default: VerifyDepth,
    },
    PasswordsDelivered {
        required: bool,
    },
    Finish {
        #[serde(deserialize_with = "FinishSteps::deserialize_allow_empty")]
        default: FinishSteps,
        #[serde(deserialize_with = "FinishSteps::deserialize_allow_empty")]
        eligible: FinishSteps,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum DownloadTarget {
    File(DownloadKind),
    Report(ReportFormat),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TypeCountRow {
    #[serde(rename = "type")]
    pub ty: TypeKey,
    pub archived: Option<u64>,
    pub created: u64,
    pub present: u64,
    pub failed: u64,
    pub target: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadView {
    pub target: DownloadTarget,
    pub enabled: bool,
    pub reason: Option<Msg>,
}

impl StepView {
    pub fn address(&self) -> Option<&str> {
        self.blocks
            .iter()
            .filter_map(|block| match block {
                Block::Summary { rows } => Some(rows),
                _ => None,
            })
            .flatten()
            .find_map(|row| match (row.label, &row.value) {
                (Msg::ColAddress, Datum::Text(address)) => Some(&**address),
                _ => None,
            })
    }

    pub fn finished(&self) -> bool {
        self.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Notice {
                    msg: Msg::NoticeProjectFinished,
                    ..
                }
            )
        })
    }

    pub fn test(&self) -> Option<TestId> {
        let test = self.step.test()?;
        let copy_only = self.blocks.iter().any(|block| match block {
            Block::Fields { fields, .. } => fields.iter().any(|field| {
                field.id == FieldId::CutoverMode
                    && matches!(&field.value, Value::Choice(mode) if **mode == *CutoverMode::None.as_str())
            }),
            _ => false,
        });
        (!copy_only).then_some(test)
    }

    pub fn has_error(&self) -> bool {
        self.issues.iter().any(|issue| issue.level == Level::Error)
    }

    pub fn saved_msg(&self) -> Msg {
        let kept = self.blocks.iter().any(|block| {
            matches!(
                block,
                Block::Notice {
                    msg: Msg::NoticeSystemKept | Msg::NoticeSystemChangeKept,
                    ..
                }
            )
        });
        match kept {
            true => Msg::UiSystemKept,
            false => Msg::UiSaved,
        }
    }

    pub fn first_invalid(&self) -> Option<FieldId> {
        self.blocks.iter().find_map(|block| match block {
            Block::Fields { fields, .. } => fields
                .iter()
                .find(|field| {
                    field.enabled
                        && field
                            .issue
                            .as_ref()
                            .is_some_and(|found| found.level == Level::Error)
                })
                .map(|field| field.id),
            _ => None,
        })
    }
}

impl TypeCountRow {
    pub const COLUMNS: [Msg; 6] = [
        Msg::ColType,
        Msg::ColArchived,
        Msg::ColCreated,
        Msg::ColPresent,
        Msg::ColFailed,
        Msg::ColInStalwart,
    ];

    pub fn counts(&self) -> [Datum; 5] {
        let count = |n: Option<u64>| n.map_or(Datum::Absent, Datum::Count);
        [
            count(self.archived),
            Datum::Count(self.created),
            Datum::Count(self.present),
            Datum::Count(self.failed),
            count(self.target),
        ]
    }

    pub const fn new(ty: TypeKey) -> TypeCountRow {
        TypeCountRow {
            ty,
            archived: None,
            created: 0,
            present: 0,
            failed: 0,
            target: None,
        }
    }
}

impl Block {
    pub(crate) const fn notice(level: Level, msg: Msg, args: Args) -> Block {
        Block::Notice { level, msg, args }
    }
}

impl CheckRow {
    pub(crate) const fn new(status: CheckStatus, msg: Msg, args: Args) -> CheckRow {
        CheckRow {
            status,
            msg,
            args,
            why: None,
        }
    }
}

impl SummaryRow {
    pub(crate) const fn count(label: Msg, value: u64) -> SummaryRow {
        SummaryRow {
            label,
            value: Datum::Count(value),
        }
    }

    pub(crate) fn text(label: Msg, value: &str) -> SummaryRow {
        SummaryRow {
            label,
            value: Datum::Text(value.into()),
        }
    }
}

impl Level {
    pub const fn label(self) -> Msg {
        match self {
            Level::Info => Msg::LevelInfo,
            Level::Warn => Msg::LevelWarn,
            Level::Error => Msg::LevelError,
        }
    }
}

impl ChoiceView {
    pub const fn is_none(&self) -> bool {
        matches!(self, ChoiceView::None)
    }

    pub const fn finish(default: FinishSteps, eligible: FinishSteps) -> ChoiceView {
        ChoiceView::Finish {
            default: default.intersect(eligible),
            eligible,
        }
    }
}

impl ActionView {
    pub const fn new(action: ActionId, enabled: bool) -> ActionView {
        ActionView {
            action,
            enabled,
            confirm: if action.needs_confirm() {
                Confirm::Required
            } else {
                Confirm::None
            },
            choice: ChoiceView::None,
            hint: None,
        }
    }

    pub const fn asking(action: ActionId, enabled: bool) -> ActionView {
        ActionView {
            confirm: Confirm::Ask,
            ..ActionView::new(action, enabled)
        }
    }

    #[must_use]
    pub const fn with_choice(self, choice: ChoiceView) -> ActionView {
        ActionView { choice, ..self }
    }

    #[must_use]
    pub const fn with_hint(self, hint: Msg) -> ActionView {
        ActionView {
            hint: Some(hint),
            ..self
        }
    }

    pub const fn disabled_hint(&self) -> Option<Msg> {
        match (self.enabled, self.hint) {
            (true, _) => None,
            (false, Some(hint)) => Some(hint),
            (false, None) => self.action.disabled_hint(),
        }
    }
}
