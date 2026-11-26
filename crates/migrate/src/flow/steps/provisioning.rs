/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write;

use vandelay_stalwart::provision::desired::DomainName;

use crate::flow::error::FieldError;
use crate::flow::fields::FieldId;
use crate::flow::msg::Msg;
use crate::flow::value::{ChoiceSpec, Value};
use crate::flow::view::Issue;
use crate::plan::{CatchAll, DkimRule, ExistingAccounts, PasswordPolicy, Plan, ProvisioningPlan};

pub const PASSWORD_POLICIES: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "carry-or-temporary",
        label: Msg::PasswordsCarryOrTemporary,
    },
    ChoiceSpec {
        name: "temporary",
        label: Msg::PasswordsTemporary,
    },
    ChoiceSpec {
        name: "external",
        label: Msg::PasswordsExternal,
    },
];

pub const EXISTING_ACCOUNTS: &[ChoiceSpec] = &[
    ChoiceSpec {
        name: "use",
        label: Msg::ExistingAccountsUse,
    },
    ChoiceSpec {
        name: "skip",
        label: Msg::ExistingAccountsSkip,
    },
];

pub const CATCH_ALL: &[ChoiceSpec] = &[ChoiceSpec {
    name: "after-last-switch",
    label: Msg::CatchAllAfterLastSwitch,
}];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvisioningDraft {
    pub passwords: Option<PasswordPolicy>,
    pub carry_cleartext_passwords: Option<bool>,
    pub dkim: Option<Vec<DkimRule>>,
    pub existing_accounts: Option<ExistingAccounts>,
    pub catch_all: Option<CatchAll>,
    pub quotas: Option<bool>,
    pub aliases: Option<bool>,
    pub lists_and_groups: Option<bool>,
    pub role: Option<Box<str>>,
    pub temp_password_length: Option<u8>,
}

impl ProvisioningDraft {
    pub fn from_plan(plan: &Plan) -> ProvisioningDraft {
        let provisioning = &plan.provisioning;
        ProvisioningDraft {
            passwords: Some(provisioning.passwords),
            carry_cleartext_passwords: Some(provisioning.carry_cleartext_passwords),
            dkim: (!provisioning.dkim.is_empty()).then(|| provisioning.dkim.clone()),
            existing_accounts: Some(provisioning.existing_accounts),
            catch_all: Some(provisioning.catch_all),
            quotas: Some(provisioning.quotas),
            aliases: Some(provisioning.aliases),
            lists_and_groups: Some(provisioning.lists_and_groups),
            role: Some(provisioning.role.clone()),
            temp_password_length: Some(provisioning.temp_password_length),
        }
    }

    pub fn carries(&self) -> bool {
        self.passwords.unwrap_or_default() == PasswordPolicy::CarryOrTemporary
    }

    pub fn fill_defaults(&mut self) {
        let ProvisioningPlan {
            passwords,
            carry_cleartext_passwords,
            existing_accounts,
            catch_all,
            quotas,
            aliases,
            lists_and_groups,
            role,
            temp_password_length,
            ..
        } = ProvisioningPlan::default();
        self.passwords.get_or_insert(passwords);
        self.carry_cleartext_passwords
            .get_or_insert(carry_cleartext_passwords);
        self.existing_accounts.get_or_insert(existing_accounts);
        self.catch_all.get_or_insert(catch_all);
        self.quotas.get_or_insert(quotas);
        self.aliases.get_or_insert(aliases);
        self.lists_and_groups.get_or_insert(lists_and_groups);
        self.role.get_or_insert(role);
        self.temp_password_length
            .get_or_insert(temp_password_length);
    }

    pub fn build_into(self, plan: &mut Plan) -> Result<(), FieldId> {
        plan.provisioning = ProvisioningPlan {
            passwords: self.passwords.ok_or(FieldId::ProvisioningPasswords)?,
            carry_cleartext_passwords: self.carry_cleartext_passwords.unwrap_or_default(),
            dkim: self.dkim.unwrap_or_default(),
            existing_accounts: self
                .existing_accounts
                .ok_or(FieldId::ProvisioningExistingAccounts)?,
            catch_all: self.catch_all.ok_or(FieldId::ProvisioningCatchAll)?,
            quotas: self.quotas.ok_or(FieldId::ProvisioningQuotas)?,
            aliases: self.aliases.ok_or(FieldId::ProvisioningAliases)?,
            lists_and_groups: self
                .lists_and_groups
                .ok_or(FieldId::ProvisioningListsAndGroups)?,
            role: self.role.ok_or(FieldId::ProvisioningRole)?,
            temp_password_length: self
                .temp_password_length
                .ok_or(FieldId::ProvisioningTempPasswordLength)?,
        };
        Ok(())
    }

    pub fn check(_: &Plan, _: &mut Vec<Issue>) {}

    pub fn show_dkim(rules: &[DkimRule]) -> Value {
        let mut item = String::new();
        let items = rules
            .iter()
            .map(|rule| {
                item.clear();
                let _ = write!(item, "{}={}", rule.domain.as_str(), rule.action);
                Box::from(item.as_str())
            })
            .collect();
        Value::List(items)
    }

    pub fn parse_dkim(value: &Value) -> Result<Vec<DkimRule>, FieldError> {
        let Value::List(items) = value else {
            return Err(FieldError::WrongKind);
        };
        let rules = items
            .iter()
            .map(|item| {
                let (domain, action) = item.split_once('=').ok_or(FieldError::Invalid)?;
                Ok(DkimRule {
                    domain: DomainName::parse(domain.trim()).map_err(|_| FieldError::Domain)?,
                    action: action.trim().parse().map_err(|_| FieldError::Choice)?,
                })
            })
            .collect::<Result<Vec<_>, FieldError>>()?;
        let mut domains: Vec<&str> = rules.iter().map(|rule| rule.domain.as_str()).collect();
        domains.sort_unstable();
        if domains
            .windows(2)
            .any(|pair| matches!(pair, [a, b] if a == b))
        {
            return Err(FieldError::Invalid);
        }
        Ok(rules)
    }
}
