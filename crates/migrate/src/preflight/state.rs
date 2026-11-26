/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;
use std::path::Path;

use rusqlite::Transaction;
use vandelay_connect::model::LossKind;

use super::report::{Check, CheckCode, CheckStatus, PreflightRefusal};
use crate::flow::datum::{Rounding, write_bytes};
use crate::jobs::{AccountId, JobState};
use crate::project::ProjectError;
use crate::scheduler::{self, OPEN_ACCOUNT, open_account};

const OVERHEAD_PERCENT: u64 = 115;
pub(super) const NOT_DISCOVERED: &str =
    "no discovery has finished: discover the accounts first (vandelay migrate discover)";
const UNARCHIVED_SIZES: &str = concat!(
    "SELECT a.id, p.size FROM accounts a JOIN principals p ON p.id = a.principal WHERE ",
    open_account!(),
    " AND (state = ?4 OR NOT EXISTS (SELECT 1 FROM archives r WHERE r.account = a.id)) ORDER BY a.id"
);
const LATER_LOSSES: &str = "; the copy of each account can find more, such as rules or settings with no Stalwart equivalent, and adds them to the Losses table as it runs";
const RECORDED_LOSSES: &str =
    "SELECT category, count(*) FROM losses GROUP BY category ORDER BY category";

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Inventory {
    pub accounts: u64,
    pub bytes: u64,
    pub no_size: Vec<AccountId>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Facts {
    pub inventory: Inventory,
    pub losses: Vec<(Box<str>, u64)>,
    pub discovered: bool,
}

impl Facts {
    pub(super) fn read(tx: &Transaction<'_>) -> Result<Facts, ProjectError> {
        let mut facts = Facts::default();
        let [discovered, completed, skipped] = OPEN_ACCOUNT;
        let mut select = tx.prepare_cached(UNARCHIVED_SIZES)?;
        let mut rows =
            select.query((discovered, completed, skipped, JobState::Archiving.name()))?;
        let inventory = &mut facts.inventory;
        while let Some(row) = rows.next()? {
            inventory.accounts += 1;
            match row.get::<_, Option<i64>>(1)? {
                Some(size) => {
                    inventory.bytes = inventory
                        .bytes
                        .saturating_add(u64::try_from(size).unwrap_or(0));
                }
                None => inventory.no_size.push(AccountId::new(row.get(0)?)),
            }
        }
        drop(rows);
        let mut select = tx.prepare_cached(RECORDED_LOSSES)?;
        let mut rows = select.query([])?;
        while let Some(row) = rows.next()? {
            let category: String = row.get(0)?;
            let count = u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0);
            facts.losses.push((category.into_boxed_str(), count));
        }
        drop(rows);
        facts.discovered = scheduler::discovered(tx)?;
        Ok(facts)
    }
}

pub(super) fn other_source(other: bool) -> Option<Check> {
    other.then(|| {
        Check::detail(
            CheckCode::Discovery,
            CheckStatus::Error,
            PreflightRefusal::OtherSource.to_string().into_boxed_str(),
        )
    })
}

pub(super) fn discovery(discovered: bool) -> Option<Check> {
    (!discovered).then(|| {
        Check::detail(
            CheckCode::Discovery,
            CheckStatus::Error,
            NOT_DISCOVERED.into(),
        )
    })
}

pub(super) fn disk(inventory: &Inventory, free: Option<u64>) -> Check {
    let sizeless = u64::try_from(inventory.no_size.len()).unwrap_or(u64::MAX);
    let accounts = inventory.accounts;
    let mut status = CheckStatus::Ok;
    let mut detail = String::new();
    if accounts == 0 {
        detail.push_str("no account is left to archive");
    } else if sizeless == accounts {
        let _ = write!(
            detail,
            "the source reports no size for the {accounts} {} left to archive, so the archive size cannot be estimated",
            account_noun(accounts)
        );
    } else {
        let estimate = inventory.bytes.saturating_mul(OVERHEAD_PERCENT) / 100;
        let rounding = if free.is_some_and(|free| estimate > free) {
            status = CheckStatus::Error;
            Rounding::Up
        } else {
            Rounding::Down
        };
        detail.push_str("estimated archive size ");
        let _ = rounding.write_bytes(estimate, &mut detail);
        let _ = write!(
            detail,
            " for {accounts} {} left to archive",
            account_noun(accounts)
        );
    }
    match free {
        Some(free) => {
            detail.push_str(", ");
            let _ = write_bytes(free, &mut detail);
            detail.push_str(" free on the project volume");
        }
        None => {
            status = status.max(CheckStatus::Warn);
            detail.push_str("; the free space of the project volume was not measured");
        }
    }
    if status == CheckStatus::Error {
        detail.push_str("; free space or move the project before archiving");
    }
    if sizeless > 0 && sizeless < accounts {
        status = status.max(CheckStatus::Warn);
        let _ = write!(detail, "; accounts without a size, not counted: {sizeless}");
    }
    if sizeless > 0 {
        detail
            .push_str("; check that the free space covers the mail of the accounts without a size");
    }
    Check::new(
        CheckCode::Disk,
        status,
        detail.into_boxed_str(),
        inventory.no_size.iter().copied(),
    )
}

fn account_noun(count: u64) -> &'static str {
    if count == 1 { "account" } else { "accounts" }
}

pub(super) fn losses(losses: &[(Box<str>, u64)]) -> Check {
    let total: u64 = losses.iter().map(|(_, count)| count).sum();
    if total == 0 {
        let mut detail = String::from("nothing found so far cannot be migrated");
        detail.push_str(LATER_LOSSES);
        return Check::detail(
            CheckCode::InventoryLosses,
            CheckStatus::Ok,
            detail.into_boxed_str(),
        );
    }
    let mut detail = format!(
        "{total} source {} found so far cannot be migrated (",
        if total == 1 { "entry" } else { "entries" }
    );
    for (index, (category, count)) in losses.iter().enumerate() {
        if index > 0 {
            detail.push_str(", ");
        }
        let named = match LossKind::from_name(category).map(noun) {
            Some((one, _)) if *count == 1 => one,
            Some((_, many)) => many,
            None => category,
        };
        let _ = write!(detail, "{count} {named}");
    }
    detail.push_str(
        "); each is listed with its reason in the Losses table on Pre-flight and on Verify and report, and in the report written by vandelay migrate report",
    );
    detail.push_str(LATER_LOSSES);
    Check::detail(
        CheckCode::InventoryLosses,
        CheckStatus::Warn,
        detail.into_boxed_str(),
    )
}

const fn noun(kind: LossKind) -> (&'static str, &'static str) {
    match kind {
        LossKind::Directory => (
            "directory entry (account, group, list, alias or resource)",
            "directory entries (accounts, groups, lists, aliases or resources)",
        ),
        LossKind::Item => ("item", "items"),
        LossKind::Setting => ("setting", "settings"),
        LossKind::Rule => ("rule", "rules"),
    }
}

#[cfg(unix)]
pub(super) fn free_space(root: &Path) -> Option<u64> {
    rustix::fs::statvfs(root)
        .ok()
        .map(|stat| stat.f_bavail.saturating_mul(stat.f_frsize))
}

#[cfg(not(unix))]
pub(super) fn free_space(_root: &Path) -> Option<u64> {
    None
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/state/tests.rs"]
mod tests;
