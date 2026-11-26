/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use serde::ser::SerializeMap;
use serde::{Deserialize, Serialize, Serializer};
use time::OffsetDateTime;
use vandelay_engine::logging::BodyTrace;

use super::{EmailAlias, JmapId, List, Set, XObject};
use crate::secret::{ClearPassword, StalwartSecret};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "@type")]
pub enum Account {
    User(User),
    Group(Group),
    Resource(Resource),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Principal {
    #[serde(default, skip_serializing)]
    pub id: Option<JmapId>,
    pub name: Box<str>,
    pub domain_id: JmapId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "List::is_empty")]
    pub aliases: List<EmailAlias>,
    #[serde(default, skip_serializing_if = "Quotas::is_empty")]
    pub quotas: Quotas,
    #[serde(default, skip_serializing)]
    pub email_address: Option<Box<str>>,
    #[serde(default, skip_serializing, with = "time::serde::rfc3339::option")]
    pub created_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    #[serde(flatten)]
    pub principal: Principal,
    #[serde(default, skip_deserializing, skip_serializing_if = "List::is_empty")]
    pub credentials: List<Credential>,
    #[serde(default, skip_serializing_if = "Set::is_empty")]
    pub member_group_ids: Set<JmapId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<Roles>,
    #[serde(default, skip_serializing_if = "Permissions::is_inherit")]
    pub permissions: Permissions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "@type")]
pub enum Permissions {
    #[default]
    Inherit,
    Merge(PermissionList),
    Replace(PermissionList),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PermissionList {
    #[serde(default, skip_serializing_if = "Set::is_empty")]
    pub enabled_permissions: Set<Box<str>>,
    #[serde(default, skip_serializing_if = "Set::is_empty")]
    pub disabled_permissions: Set<Box<str>>,
}

const AUTHENTICATE: &str = "authenticate";

impl Permissions {
    pub fn is_inherit(&self) -> bool {
        matches!(self, Permissions::Inherit)
    }

    pub fn login(&self) -> Login {
        let disabled = match self {
            Permissions::Inherit => false,
            Permissions::Merge(list) => list.disabled_permissions.holds(AUTHENTICATE),
            Permissions::Replace(list) => {
                list.disabled_permissions.holds(AUTHENTICATE)
                    || !list.enabled_permissions.holds(AUTHENTICATE)
            }
        };
        if disabled {
            Login::Disabled
        } else {
            Login::Enabled
        }
    }

    pub fn set_login(&mut self, login: Login) {
        if self.login() == login {
            return;
        }
        match (&mut *self, login) {
            (Permissions::Inherit, Login::Enabled) => {}
            (Permissions::Inherit, Login::Disabled) => {
                let mut list = PermissionList::default();
                list.disabled_permissions.add(AUTHENTICATE);
                *self = Permissions::Merge(list);
            }
            (Permissions::Merge(list), Login::Enabled) => {
                list.disabled_permissions.remove(AUTHENTICATE);
                if list.enabled_permissions.is_empty() && list.disabled_permissions.is_empty() {
                    *self = Permissions::Inherit;
                }
            }
            (Permissions::Merge(list) | Permissions::Replace(list), Login::Disabled) => {
                list.enabled_permissions.remove(AUTHENTICATE);
                list.disabled_permissions.add(AUTHENTICATE);
            }
            (Permissions::Replace(list), Login::Enabled) => {
                list.disabled_permissions.remove(AUTHENTICATE);
                list.enabled_permissions.add(AUTHENTICATE);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    #[serde(flatten)]
    pub principal: Principal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Resource {
    #[serde(flatten)]
    pub principal: Principal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ResourceKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capacity: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub booking: Option<Booking>,
    #[serde(default, skip_serializing_if = "Set::is_empty")]
    pub delegate_ids: Set<JmapId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResourceKind {
    Room,
    Equipment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "@type", rename_all_fields = "camelCase")]
pub enum Booking {
    Automatic {
        allow_conflicts: bool,
        allow_recurring: bool,
        allow_external: bool,
        booking_window: Option<u64>,
        max_duration: Option<u64>,
    },
    Manual,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "@type", rename_all_fields = "camelCase")]
pub enum Roles {
    User,
    Admin,
    Custom { role_ids: Set<JmapId> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Quotas {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_disk_quota: Option<u64>,
}

impl Quotas {
    pub fn is_empty(&self) -> bool {
        self.max_disk_quota.is_none()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum Credential {
    Hash(StalwartSecret),
    Clear(ClearPassword),
    MustChange(ClearPassword),
}

const EXPIRED: &str = "1970-01-01T00:00:01Z";

impl Credential {
    pub fn secret(&self) -> &str {
        match self {
            Credential::Hash(secret) => secret.as_str(),
            Credential::Clear(password) | Credential::MustChange(password) => password.as_str(),
        }
    }
}

impl fmt::Debug for Credential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Credential::Hash(secret) => fmt::Debug::fmt(secret, f),
            Credential::Clear(password) => fmt::Debug::fmt(password, f),
            Credential::MustChange(password) => {
                f.debug_tuple("MustChange").field(password).finish()
            }
        }
    }
}

impl Serialize for Credential {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("@type", "Password")?;
        map.serialize_entry("secret", self.secret())?;
        if let Credential::MustChange(_) = self {
            map.serialize_entry("expiresAt", EXPIRED)?;
        }
        map.end()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccountType {
    User,
    Group,
    Resource,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountFilter<'a> {
    #[serde(rename = "@type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<AccountType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub domain_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub member_group_ids: Option<&'a str>,
}

impl Account {
    pub fn principal(&self) -> &Principal {
        match self {
            Account::User(user) => &user.principal,
            Account::Group(group) => &group.principal,
            Account::Resource(resource) => &resource.principal,
        }
    }

    pub fn kind(&self) -> AccountType {
        match self {
            Account::User(_) => AccountType::User,
            Account::Group(_) => AccountType::Group,
            Account::Resource(_) => AccountType::Resource,
        }
    }
}

impl XObject for Account {
    const NAME: &'static str = "x:Account";
    const SET_TRACE: BodyTrace = BodyTrace::Redact;
    type Filter<'a> = AccountFilter<'a>;
}
