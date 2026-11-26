/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;
use std::ops::Not;

use serde::{Deserialize, Serialize};
use vandelay_engine::export::{CompareStatus, SettingsFacts, TypeCompare};
use vandelay_engine::types::ObjectType;

use super::checks::{CheckFailure, Checks};
use crate::flow::msg::Msg;
use crate::flow::wire::ObjectKey;
use crate::jobs::settings::VACATION_TOO_LARGE;
use crate::jobs::{Boundary, VerifyDepth};

const MISSING_SAMPLE: usize = 20;

named_enum!(Verdict {
    Pass => "pass",
    PassWithWarnings => "passWithWarnings",
    Fail => "fail",
});

named_enum!(NotChecked {
    SieveIncludesManaged => "sieveIncludesManaged",
    FileIntoMailboxIds => "fileIntoMailboxIds",
    MailRuleCount => "mailRuleCount",
    VacationResponse => "vacationResponse",
});

impl Verdict {
    pub const fn label(self) -> Msg {
        match self {
            Verdict::Pass => Msg::VerdictPass,
            Verdict::PassWithWarnings => Msg::VerdictPassWithWarnings,
            Verdict::Fail => Msg::VerdictFail,
        }
    }
}

impl NotChecked {
    pub const fn label(self) -> &'static str {
        match self {
            NotChecked::SieveIncludesManaged => "the active Sieve script keeps the mail rules",
            NotChecked::FileIntoMailboxIds => "the Sieve script's folder references",
            NotChecked::MailRuleCount => "the number of mail rules",
            NotChecked::VacationResponse => "the vacation response",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyDetail {
    pub depth: VerifyDepth,
    pub types: Vec<VerifyRow>,
    pub losses: u64,
    pub not_checked: Box<[NotChecked]>,
    #[serde(default, skip_serializing_if = "<[CheckFailure]>::is_empty")]
    pub failed_checks: Box<[CheckFailure]>,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub import_incomplete: bool,
    #[serde(default, skip_serializing_if = "Not::not")]
    pub catch_up_missed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifyRow {
    #[serde(rename = "type")]
    pub ty: ObjectKey,
    #[serde(flatten)]
    pub status: VerifyStatus,
    pub archive: u64,
    pub target: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<u64>,
    pub missing: u64,
    #[serde(default, skip_serializing_if = "<[i64]>::is_empty")]
    pub missing_sample: Box<[i64]>,
    pub refused: u64,
    pub retry: u64,
    pub losses: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum VerifyStatus {
    Compared,
    Unsupported,
    Failed { reason: Box<str> },
}

pub struct TypeIssues<'a>(pub &'a [VerifyRow]);

impl fmt::Display for TypeIssues<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for row in self.0.iter().filter(|row| row.has_issue()) {
            write!(f, "{separator}{}", row.ty.0.label())?;
            separator = "; ";
            let mut joiner = match &row.status {
                VerifyStatus::Compared => ": ",
                VerifyStatus::Unsupported => {
                    f.write_str(": not compared, the target does not support them")?;
                    ", "
                }
                VerifyStatus::Failed { reason } => {
                    write!(f, ": comparison failed: {reason}")?;
                    ", "
                }
            };
            for (count, what) in [
                (row.missing, "missing on the target"),
                (row.refused, "refused by the target"),
                (row.retry, "waiting for a retry"),
                (row.losses, "could not be migrated"),
            ] {
                if count > 0 {
                    write!(f, "{joiner}{count} {what}")?;
                    joiner = ", ";
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default)]
pub(super) struct ItemLosses {
    items: Vec<(usize, i64)>,
    total: u64,
    vacation: VacationLoss,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum VacationLoss {
    #[default]
    None,
    Reported,
}

impl ItemLosses {
    pub(super) fn add(&mut self, detail: &str) {
        self.total += 1;
        if detail.starts_with(VACATION_TOO_LARGE) {
            self.vacation = VacationLoss::Reported;
        } else if let Some(item) = lost_item(detail) {
            self.items.push(item);
        }
    }

    fn sorted(mut self) -> ItemLosses {
        self.items.sort_unstable();
        self.items.dedup();
        self
    }

    fn of(&self, ty: ObjectType) -> &[(usize, i64)] {
        let index = ty.index();
        let start = self.items.partition_point(|&(t, _)| t < index);
        let end = self.items.partition_point(|&(t, _)| t <= index);
        self.items.get(start..end).unwrap_or_default()
    }
}

fn lost_item(detail: &str) -> Option<(usize, i64)> {
    let (token, rest) = detail.split_once(' ')?;
    let (local, _) = rest.split_once(':')?;
    let ty = token.parse::<ObjectType>().ok()?;
    Some((ty.index(), local.parse().ok()?))
}

impl VerifyDetail {
    pub(super) fn new(
        depth: VerifyDepth,
        compares: Vec<TypeCompare>,
        settings: &SettingsFacts,
        losses: ItemLosses,
        boundary: Boundary,
    ) -> VerifyDetail {
        let losses = losses.sorted();
        let types: Vec<VerifyRow> = compares
            .into_iter()
            .map(|compare| VerifyRow::new(compare, &losses, boundary))
            .collect();
        let checks = Checks::of(settings, &types, boundary, losses.vacation);
        VerifyDetail {
            depth,
            types,
            losses: losses.total,
            not_checked: checks.not_checked.into(),
            failed_checks: checks.failed.into(),
            import_incomplete: false,
            catch_up_missed: false,
        }
    }

    pub fn verdict(&self) -> Verdict {
        if self.import_incomplete
            || !self.failed_checks.is_empty()
            || self
                .types
                .iter()
                .any(|row| row.missing > 0 || row.status != VerifyStatus::Compared)
        {
            Verdict::Fail
        } else if self.catch_up_missed
            || self.losses > 0
            || self
                .types
                .iter()
                .any(|row| row.retry > 0 || row.refused > 0 || row.losses > 0)
        {
            Verdict::PassWithWarnings
        } else {
            Verdict::Pass
        }
    }
}

impl VerifyRow {
    pub fn has_issue(&self) -> bool {
        self.status != VerifyStatus::Compared
            || self.missing > 0
            || self.refused > 0
            || self.retry > 0
            || self.losses > 0
    }

    fn new(compare: TypeCompare, losses: &ItemLosses, boundary: Boundary) -> VerifyRow {
        let lost = losses.of(compare.ty);
        let index = compare.ty.index();
        let mut missing = compare.missing;
        missing.retain(|local| lost.binary_search(&(index, local.get())).is_err());
        let (retry, boundary_updates) = match boundary {
            Boundary::Before => (compare.retry_create + compare.retry_update, 0),
            Boundary::After => (compare.retry_create, compare.retry_update),
        };
        VerifyRow {
            ty: ObjectKey(compare.ty),
            status: match compare.status {
                CompareStatus::Compared => VerifyStatus::Compared,
                CompareStatus::Unsupported => VerifyStatus::Unsupported,
                CompareStatus::Failed(reason) => VerifyStatus::Failed {
                    reason: reason.into_boxed_str(),
                },
            },
            archive: compare.archive,
            target: compare.target,
            extra: compare.extra,
            missing: u64::try_from(missing.len()).unwrap_or(u64::MAX),
            missing_sample: missing
                .iter()
                .take(MISSING_SAMPLE)
                .map(|local| local.get())
                .collect(),
            refused: compare.refused,
            retry,
            losses: u64::try_from(lost.len())
                .unwrap_or(u64::MAX)
                .saturating_add(boundary_updates),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/jobs/verify/detail/tests.rs"]
mod tests;
