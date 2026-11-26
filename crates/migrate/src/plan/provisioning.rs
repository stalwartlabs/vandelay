/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use serde::{Deserialize, Serialize};
use vandelay_stalwart::provision::desired::DomainName;

use super::value::{domain, keyword_enum, string_serde};

pub const TEMP_PASSWORD_LENGTH_DEFAULT: u8 = 20;
pub const TEMP_PASSWORD_LENGTH_MIN: u8 = 12;
pub const TEMP_PASSWORD_LENGTH_MAX: u8 = 64;
const ROLE_DEFAULT: &str = "user";

string_serde!(PasswordPolicy, DkimAction, ExistingAccounts, CatchAll);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvisioningPlan {
    #[serde(default)]
    pub passwords: PasswordPolicy,
    #[serde(default)]
    pub carry_cleartext_passwords: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dkim: Vec<DkimRule>,
    #[serde(default)]
    pub existing_accounts: ExistingAccounts,
    #[serde(default)]
    pub catch_all: CatchAll,
    #[serde(default = "enabled")]
    pub quotas: bool,
    #[serde(default = "enabled")]
    pub aliases: bool,
    #[serde(default = "enabled")]
    pub lists_and_groups: bool,
    #[serde(default = "role_default")]
    pub role: Box<str>,
    #[serde(default = "temp_password_length_default")]
    pub temp_password_length: u8,
}

const fn enabled() -> bool {
    true
}

fn role_default() -> Box<str> {
    ROLE_DEFAULT.into()
}

const fn temp_password_length_default() -> u8 {
    TEMP_PASSWORD_LENGTH_DEFAULT
}

impl Default for ProvisioningPlan {
    fn default() -> ProvisioningPlan {
        ProvisioningPlan {
            passwords: PasswordPolicy::default(),
            carry_cleartext_passwords: false,
            dkim: Vec::new(),
            existing_accounts: ExistingAccounts::default(),
            catch_all: CatchAll::default(),
            quotas: true,
            aliases: true,
            lists_and_groups: true,
            role: role_default(),
            temp_password_length: TEMP_PASSWORD_LENGTH_DEFAULT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DkimRule {
    #[serde(with = "domain")]
    pub domain: DomainName,
    pub action: DkimAction,
}

keyword_enum!(PasswordPolicy, PasswordPolicy, default CarryOrTemporary,
    CarryOrTemporary => "carry-or-temporary",
    Temporary => "temporary",
    External => "external",
);

keyword_enum!(DkimAction, DkimAction, default Import,
    Import => "import",
    Generate => "generate",
    Skip => "skip",
);

keyword_enum!(ExistingAccounts, ExistingAccounts, default Use,
    Use => "use",
    Skip => "skip",
);

keyword_enum!(CatchAll, CatchAll, default AfterLastSwitch,
    AfterLastSwitch => "after-last-switch",
);
