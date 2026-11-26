/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write};

use serde::{Deserialize, Serialize};
use vandelay_engine::export::{ActiveScript, SettingsFacts, VacationFacts};
use vandelay_engine::types::ObjectType;

use super::detail::{NotChecked, VacationLoss, VerifyRow, VerifyStatus};
use crate::jobs::Boundary;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckFailure {
    pub check: NotChecked,
    pub reason: Box<str>,
}

pub struct CheckFailures<'a>(pub &'a [CheckFailure]);

pub struct CheckNames<'a>(pub &'a [NotChecked]);

impl fmt::Display for CheckFailures<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for failure in self.0 {
            write!(
                f,
                "{separator}{}: {}",
                failure.check.label(),
                failure.reason
            )?;
            separator = "; ";
        }
        Ok(())
    }
}

impl fmt::Display for CheckNames<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for name in self.0 {
            write!(f, "{separator}{}", name.label())?;
            separator = ", ";
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Checks {
    pub(super) not_checked: Vec<NotChecked>,
    pub(super) failed: Vec<CheckFailure>,
}

enum Outcome {
    Passed,
    NotChecked,
    Failed(String),
}

impl Checks {
    pub(super) fn of(
        facts: &SettingsFacts,
        types: &[VerifyRow],
        boundary: Boundary,
        vacation_loss: VacationLoss,
    ) -> Checks {
        let mut checks = Checks::default();
        let (managed, mailbox_ids) = sieve(facts.sieve.as_ref());
        checks.record(NotChecked::SieveIncludesManaged, managed.kept(boundary));
        checks.record(NotChecked::FileIntoMailboxIds, mailbox_ids.kept(boundary));
        checks.record(NotChecked::MailRuleCount, mail_rules(types));
        checks.record(
            NotChecked::VacationResponse,
            vacation(facts.vacation, vacation_loss).kept(boundary),
        );
        checks
    }

    fn record(&mut self, check: NotChecked, outcome: Outcome) {
        match outcome {
            Outcome::Passed => {}
            Outcome::NotChecked => self.not_checked.push(check),
            Outcome::Failed(reason) => self.failed.push(CheckFailure {
                check,
                reason: reason.into_boxed_str(),
            }),
        }
    }
}

impl Outcome {
    fn kept(self, boundary: Boundary) -> Outcome {
        match (self, boundary) {
            (Outcome::Failed(_), Boundary::After) => Outcome::NotChecked,
            (outcome, _) => outcome,
        }
    }
}

fn sieve(active: Option<&ActiveScript>) -> (Outcome, Outcome) {
    match active {
        None | Some(ActiveScript::Unreadable(_)) => (Outcome::NotChecked, Outcome::NotChecked),
        Some(ActiveScript::Missing) => (
            Outcome::Failed(
                "the archive has an active Sieve script and no script is active on the target"
                    .to_owned(),
            ),
            Outcome::NotChecked,
        ),
        Some(ActiveScript::Other(name)) => (
            Outcome::Failed(format!(
                "the active Sieve script on the target is \"{name}\", not the migrated one"
            )),
            Outcome::NotChecked,
        ),
        Some(ActiveScript::Read {
            includes_managed,
            unknown_mailbox_ids,
        }) => {
            let managed = if *includes_managed {
                Outcome::Passed
            } else {
                Outcome::Failed(
                    "the active Sieve script on the target does not include \"managed\"".to_owned(),
                )
            };
            let ids = match unknown_mailbox_ids.split_first() {
                None => Outcome::Passed,
                Some((first, rest)) => {
                    let mut reason = format!(
                        "the active Sieve script refers to mailbox ids the target does not have: {first}"
                    );
                    for id in rest {
                        let _ = write!(reason, ", {id}");
                    }
                    Outcome::Failed(reason)
                }
            };
            (managed, ids)
        }
    }
}

fn mail_rules(types: &[VerifyRow]) -> Outcome {
    let Some(row) = types
        .iter()
        .find(|row| row.ty.0 == ObjectType::MailRule && row.status == VerifyStatus::Compared)
    else {
        return Outcome::NotChecked;
    };
    let excused = row
        .losses
        .saturating_add(row.refused)
        .saturating_add(row.retry);
    let expected = row.archive.saturating_sub(excused);
    if row.target >= expected {
        Outcome::Passed
    } else {
        Outcome::Failed(format!(
            "the target holds {} mail rules, expected at least {expected} ({} archived minus {excused} lost, refused or waiting for a retry)",
            row.target, row.archive
        ))
    }
}

fn vacation(facts: Option<VacationFacts>, loss: VacationLoss) -> Outcome {
    match (facts, loss) {
        (None, _) => Outcome::NotChecked,
        (Some(VacationFacts { target_set: true }), _)
        | (Some(VacationFacts { target_set: false }), VacationLoss::Reported) => Outcome::Passed,
        (Some(VacationFacts { target_set: false }), VacationLoss::None) => Outcome::Failed(
            "the archive has a vacation response and the target's is empty".to_owned(),
        ),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../../vandelay-tests/unit/migrate/src/jobs/verify/checks/tests.rs"]
mod tests;
