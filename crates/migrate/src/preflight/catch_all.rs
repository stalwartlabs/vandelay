/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::fmt::Write;

use vandelay_stalwart::provision::desired::DomainName;

use super::report::{Check, CheckCode, CheckStatus};
use crate::plan::Scope;
use crate::scheduler::{CATCH_ALL_DOMAIN_WIDE, CATCH_ALL_UNLISTED, CatchAllDomain};

const MAX_LISTED: usize = 20;

pub(super) fn check(
    domains: &[CatchAllDomain],
    in_use: &[&DomainName],
    scope: Scope,
) -> Option<Check> {
    let total = domains.iter().filter(|domain| domain.catch_all).count();
    if total == 0 {
        return None;
    }
    let mut detail = format!(
        "the source has a catch-all address on {total} {}:",
        if total == 1 { "domain" } else { "domains" }
    );
    let mut separator = " ";
    for domain in domains
        .iter()
        .filter(|domain| domain.catch_all)
        .take(MAX_LISTED)
    {
        let _ = write!(detail, "{separator}{}", domain.name);
        separator = ", ";
    }
    if total > MAX_LISTED {
        let _ = write!(detail, " and {} more", total - MAX_LISTED);
    }
    if scope == Scope::Account {
        detail.push_str("; ");
        detail.push_str(CATCH_ALL_DOMAIN_WIDE);
        return Some(Check::detail(
            CheckCode::CatchAll,
            CheckStatus::Warn,
            detail.into_boxed_str(),
        ));
    }
    let in_use: HashSet<&DomainName> = in_use.iter().copied().collect();
    let mut found = 0_usize;
    for domain in domains.iter().filter(|domain| domain.catch_all) {
        let dropped = !domain.provisioned && !in_use.contains(&domain.name);
        if !dropped && domain.held == 0 {
            continue;
        }
        found += 1;
        if found > MAX_LISTED {
            continue;
        }
        detail.push_str("; ");
        if dropped {
            let _ = write!(
                detail,
                "{}: catch-all dropped: the domain is not provisioned by this plan",
                domain.name
            );
        } else {
            let _ = write!(
                detail,
                "{}: {} {} the catch-all back; if one is already set, their mail goes to its owner: ",
                domain.name,
                domain.held,
                if domain.held == 1 {
                    "principal holds"
                } else {
                    "principals hold"
                }
            );
            domain.write_held_sample(&mut detail);
        }
    }
    if found > MAX_LISTED {
        let _ = write!(detail, "; and {} more", found - MAX_LISTED);
    }
    detail.push_str("; ");
    detail.push_str(CATCH_ALL_UNLISTED);
    Some(Check::detail(
        CheckCode::CatchAll,
        CheckStatus::Warn,
        detail.into_boxed_str(),
    ))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/catch_all/tests.rs"]
mod tests;
