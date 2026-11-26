/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::BTreeMap;
use std::fmt::Write;

use vandelay_connect::model::PrincipalKind;
use vandelay_stalwart::provision::desired::CredentialPlan;
use vandelay_stalwart::secret::{HashScheme, SchemeCarry};

use super::report::{Check, CheckCode, CheckStatus};
use crate::plan::{CutoverMode, ProvisioningPlan};
use crate::scheduler::{CredentialNeed, SnapAccount, TemporaryOverrides, principal_kind_code};

const SHARED: &str = principal_kind_code(&PrincipalKind::Shared);
const NO_SHARED_MAILBOXES: &str = "no shared mailboxes (folders that one user shares with others are not shared mailboxes; the shares the source reports are not migrated and are listed under Items that cannot be migrated)";
const TEMPORARY_HANDOUT: &str = "; vandelay generates each temporary password when it creates the account in Stalwart: download them with Temporary passwords under Downloads, or vandelay migrate export-temp-passwords on the host, and give them to the users";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Temporary {
    Policy,
    NoHash,
    Scheme(&'static str),
    Cleartext,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Credential {
    Carry(HashScheme),
    Temporary(Temporary),
    External,
}

impl Credential {
    pub(super) fn of(
        account: &SnapAccount,
        provisioning: &ProvisioningPlan,
        overrides: &TemporaryOverrides<'_>,
    ) -> Option<Credential> {
        match account.credential_need(provisioning, overrides) {
            CredentialNeed::Decided(CredentialPlan::Settled) => None,
            CredentialNeed::Decided(CredentialPlan::External) => Some(Credential::External),
            CredentialNeed::Decided(CredentialPlan::Temporary { .. }) => {
                Some(Credential::Temporary(Temporary::Policy))
            }
            CredentialNeed::Decided(CredentialPlan::Carry(_)) => None,
            CredentialNeed::Source => Some(Credential::from_scheme(
                account.principal.password_scheme.as_deref(),
                provisioning.carry_cleartext_passwords,
            )),
        }
    }

    fn from_scheme(scheme: Option<&str>, carry_cleartext: bool) -> Credential {
        let Some(scheme) = scheme else {
            return Credential::Temporary(Temporary::NoHash);
        };
        let scheme = HashScheme::from_name(scheme).unwrap_or(HashScheme::Unknown);
        match scheme.carry() {
            SchemeCarry::Hash => Credential::Carry(scheme),
            SchemeCarry::Cleartext if carry_cleartext => Credential::Carry(scheme),
            SchemeCarry::Cleartext => Credential::Temporary(Temporary::Cleartext),
            SchemeCarry::Never => Credential::Temporary(Temporary::Scheme(scheme.as_str())),
        }
    }
}

pub(super) fn passwords<'a>(
    accounts: impl IntoIterator<Item = &'a SnapAccount>,
    provisioning: &ProvisioningPlan,
    overrides: &TemporaryOverrides<'_>,
    mode: CutoverMode,
) -> Check {
    let mut carried: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut temporary: BTreeMap<Temporary, u64> = BTreeMap::new();
    let mut external = 0_u64;
    let mut cleartext = 0_u64;
    let mut locked = Vec::new();
    for account in accounts {
        let Some(credential) = Credential::of(account, provisioning, overrides) else {
            continue;
        };
        match credential {
            Credential::Carry(scheme) => {
                if scheme == HashScheme::Plain {
                    cleartext += 1;
                }
                *carried.entry(scheme.as_str()).or_default() += 1;
            }
            Credential::Temporary(reason) => {
                if reason == Temporary::Cleartext {
                    cleartext += 1;
                }
                *temporary.entry(reason).or_default() += 1;
                locked.push(account.id);
            }
            Credential::External => external += 1,
        }
    }
    let carried_total: u64 = carried.values().sum();
    let temporary_total = u64::try_from(locked.len()).unwrap_or(u64::MAX);
    if carried_total == 0 && temporary_total == 0 && external == 0 {
        return Check::new(
            CheckCode::Passwords,
            CheckStatus::Ok,
            "no account needs a password".into(),
            locked,
        );
    }
    let mut detail = String::new();
    let _ = write!(detail, "passwords carried from the source: {carried_total}");
    tally(
        &mut detail,
        carried.iter().map(|(name, count)| (*name, *count)),
    );
    let _ = write!(detail, "; temporary passwords: {temporary_total}");
    tally(
        &mut detail,
        temporary
            .iter()
            .map(|(reason, count)| (reason.label(), *count)),
    );
    let _ = write!(
        detail,
        "; signed in by an external identity provider: {external}"
    );
    if cleartext > 0 {
        let _ = write!(
            detail,
            "; clear-text source passwords: {cleartext}, {}",
            if provisioning.carry_cleartext_passwords {
                "carried (provisioning.carry_cleartext_passwords)"
            } else {
                "not carried (set provisioning.carry_cleartext_passwords to carry them)"
            }
        );
    }
    if temporary_total > 0 {
        detail.push_str(TEMPORARY_HANDOUT);
    }
    if temporary_total > 0 && mode == CutoverMode::Proxy {
        detail.push_str(
            "; in proxy mode the listed temporary-password accounts are locked out of existing clients at their switch",
        );
    }
    let status = if temporary_total > 0 {
        CheckStatus::Warn
    } else {
        CheckStatus::Ok
    };
    Check::new(
        CheckCode::Passwords,
        status,
        detail.into_boxed_str(),
        locked,
    )
}

fn tally<'a>(detail: &mut String, counts: impl Iterator<Item = (&'a str, u64)>) {
    let mut first = true;
    for (label, count) in counts {
        detail.push_str(if first { " (" } else { ", " });
        let _ = write!(detail, "{count} {label}");
        first = false;
    }
    if !first {
        detail.push(')');
    }
}

impl Temporary {
    fn label(self) -> &'static str {
        match self {
            Temporary::Policy => "by the password policy",
            Temporary::NoHash => "with no password hash read from the source",
            Temporary::Scheme(name) => name,
            Temporary::Cleartext => "stored in clear text",
        }
    }
}

pub(super) fn shared_mailboxes<'a>(accounts: impl IntoIterator<Item = &'a SnapAccount>) -> Check {
    let mut check = Check::new(
        CheckCode::SharedMailboxes,
        CheckStatus::Ok,
        NO_SHARED_MAILBOXES.into(),
        accounts
            .into_iter()
            .filter(|account| &*account.principal.kind == SHARED)
            .map(|account| account.id),
    );
    if check.affected > 0 {
        check.status = CheckStatus::Warn;
        check.detail = format!(
            "{} shared {} provisioned as Stalwart groups; Send As and Send on Behalf rights are not migrated (in Stalwart, members of a group can send from its address)",
            check.affected,
            if check.affected == 1 { "mailbox is" } else { "mailboxes are" }
        )
        .into_boxed_str();
    }
    check
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/migrate/src/preflight/provisioning/tests.rs"]
mod tests;
