/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashSet;
use std::io::Read;

use flate2::read::GzDecoder;
use serde::Deserialize;
use serde::de::IgnoredAny;
use vandelay_engine::jmap::connect::AccountDocument;
use vandelay_engine::jmap::session::Limits;

use crate::client::XClient;
use crate::error::StalwartError;
use crate::wire::JmapId;
use crate::wire::role::Role;
use crate::wire::sieve::SieveUserInterpreter;

const GZIP_MAGIC: &[u8] = &[0x1f, 0x8b];
const MAX_SCHEMA_BYTES: u64 = 64 * 1024 * 1024;
const RESOURCE_VARIANT: &str = "Resource";
const SUPERUSER: &[&str] = &["impersonate", "unlimitedRequests", "unlimitedUploads"];
const ALIAS_LOGIN: &str = "authenticateWithAlias";
const ROLE_PROPERTIES: &[&str] = &["id", "roleIds", "enabledPermissions", "disabledPermissions"];
const MAX_ROLES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetVersion {
    Pre1_2,
    V1_2Plus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edition {
    Oss,
    Community,
    Enterprise,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permissions(Vec<Box<str>>);

#[derive(Debug, Clone)]
pub struct TargetInfo {
    pub version: TargetVersion,
    pub edition: Edition,
    pub permissions: Permissions,
    pub limits: Limits,
    pub redirects: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    Provision,
    AllowIp,
    CustomRole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AliasLogin {
    Permitted,
    NotGranted,
    Disabled,
    UnknownRole(JmapId),
}

const PROVISION: &[&[&str]] = &[
    &["sysDomainCreate"],
    &["sysDomainUpdate"],
    &["sysDomainGet"],
    &["sysDomainQuery"],
    &["sysAccountCreate"],
    &["sysAccountUpdate"],
    &["sysAccountGet"],
    &["sysAccountQuery"],
    &["sysMailingListCreate"],
    &["sysMailingListUpdate"],
    &["sysMailingListGet"],
    &["sysMailingListQuery"],
    &["sysDkimSignatureCreate"],
    &["sysDkimSignatureUpdate"],
    &["sysDkimSignatureGet"],
    &["sysDkimSignatureQuery"],
    &["impersonate"],
    &["sysMailRuleCreate"],
    &["sysMailRuleUpdate"],
    &["sysMailRuleGet"],
    &["sysMailRuleQuery"],
    &[
        "jmapSieveScriptCreate",
        "jmapSieveScriptUpdate",
        "sievePutScript",
    ],
    &["sysActionCreate"],
    &["actionInvalidateNegativeCaches"],
];

const ALLOW_IP: &[&[&str]] = &[
    &["sysAllowedIpCreate"],
    &["sysAllowedIpUpdate"],
    &["sysAllowedIpDestroy"],
    &["sysActionCreate"],
    &["actionReloadSettings"],
];

const CUSTOM_ROLE: &[&[&str]] = &[&["sysRoleGet"]];

impl Need {
    fn requirements(self) -> &'static [&'static [&'static str]] {
        match self {
            Need::Provision => PROVISION,
            Need::AllowIp => ALLOW_IP,
            Need::CustomRole => CUSTOM_ROLE,
        }
    }
}

impl Permissions {
    pub fn new(names: impl IntoIterator<Item = Box<str>>) -> Permissions {
        let mut names: Vec<Box<str>> = names.into_iter().collect();
        names.sort_unstable();
        names.dedup();
        Permissions(names)
    }

    pub fn has(&self, name: &str) -> bool {
        self.0.binary_search_by(|held| (**held).cmp(name)).is_ok()
    }

    pub fn is_superuser(&self) -> bool {
        SUPERUSER.iter().all(|name| self.has(name))
    }

    pub fn missing(&self, needs: &[Need]) -> Vec<&'static [&'static str]> {
        let mut missing: Vec<&'static [&'static str]> = Vec::new();
        for requirement in needs.iter().flat_map(|need| need.requirements()) {
            if !requirement.iter().any(|name| self.has(name)) && !missing.contains(requirement) {
                missing.push(requirement);
            }
        }
        missing
    }
}

#[derive(Deserialize)]
struct SchemaDocument {
    objects: SchemaObjects,
    schemas: SchemaSchemas,
}

#[derive(Deserialize)]
struct SchemaObjects {
    #[serde(rename = "x:MailRule")]
    mail_rule: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct SchemaSchemas {
    #[serde(rename = "x:Account")]
    account: Option<AccountSchema>,
}

#[derive(Deserialize)]
struct AccountSchema {
    #[serde(default)]
    variants: Vec<SchemaVariant>,
}

#[derive(Deserialize)]
struct SchemaVariant {
    name: Box<str>,
}

impl TargetVersion {
    fn from_schema(body: &[u8]) -> Result<TargetVersion, StalwartError> {
        let document: SchemaDocument = if body.starts_with(GZIP_MAGIC) {
            let mut json = Vec::new();
            GzDecoder::new(body)
                .take(MAX_SCHEMA_BYTES)
                .read_to_end(&mut json)
                .map_err(|e| StalwartError::malformed(format!("schema is not valid gzip: {e}")))?;
            serde_json::from_slice(&json)?
        } else {
            serde_json::from_slice(body)?
        };
        let has_resource = document.schemas.account.is_some_and(|account| {
            account
                .variants
                .iter()
                .any(|variant| &*variant.name == RESOURCE_VARIANT)
        });
        Ok(if document.objects.mail_rule.is_some() && has_resource {
            TargetVersion::V1_2Plus
        } else {
            TargetVersion::Pre1_2
        })
    }
}

impl Edition {
    fn parse(name: &str) -> Edition {
        hashify::map!(name.as_bytes(), Edition,
            "oss" => Edition::Oss,
            "community" => Edition::Community,
            "enterprise" => Edition::Enterprise,
        )
        .copied()
        .unwrap_or(Edition::Unknown)
    }
}

impl XClient {
    pub fn target_version(&self) -> Result<TargetVersion, StalwartError> {
        let body = self.jmap().download(&self.api_url("/api/schema"))?;
        TargetVersion::from_schema(&body)
    }

    pub fn target_info(&self) -> Result<TargetInfo, StalwartError> {
        let version = self.target_version()?;
        let body = self.jmap().get(&self.api_url(AccountDocument::PATH))?;
        let account = AccountDocument::parse(&body)?;
        Ok(TargetInfo {
            version,
            edition: account
                .edition
                .as_deref()
                .map_or(Edition::Unknown, Edition::parse),
            permissions: Permissions::new(account.permissions.into_iter().map(Box::from)),
            limits: *self.limits(),
            redirects: self.user_redirects().ok(),
        })
    }

    pub fn user_redirects(&self) -> Result<usize, StalwartError> {
        let found = self.get::<SieveUserInterpreter>(
            &[JmapId(SieveUserInterpreter::SINGLETON.into())],
            Some(SieveUserInterpreter::PROPERTIES),
        )?;
        Ok(found.first().copied().unwrap_or_default().redirects())
    }

    pub fn role_permits_alias(&self, roles: &[JmapId]) -> Result<AliasLogin, StalwartError> {
        let mut seen: HashSet<JmapId> = HashSet::with_capacity(roles.len());
        let mut pending: Vec<JmapId> = roles.to_vec();
        let mut granted = false;
        while !pending.is_empty() {
            pending.retain(|id| seen.insert(id.clone()));
            if seen.len() > MAX_ROLES {
                return Err(StalwartError::malformed(
                    "role graph exceeds the role limit",
                ));
            }
            if pending.is_empty() {
                break;
            }
            let found = self.get::<Role>(&pending, Some(ROLE_PROPERTIES))?;
            let mut known: HashSet<&JmapId> = HashSet::with_capacity(found.len());
            known.extend(found.iter().filter_map(|role| role.id.as_ref()));
            if let Some(missing) = pending.iter().find(|id| !known.contains(id)) {
                return Ok(AliasLogin::UnknownRole(missing.clone()));
            }
            pending.clear();
            for role in found {
                if role
                    .disabled_permissions
                    .0
                    .iter()
                    .any(|name| &**name == ALIAS_LOGIN)
                {
                    return Ok(AliasLogin::Disabled);
                }
                granted |= role
                    .enabled_permissions
                    .0
                    .iter()
                    .any(|name| &**name == ALIAS_LOGIN);
                pending.extend(role.role_ids.0);
            }
        }
        Ok(if granted {
            AliasLogin::Permitted
        } else {
            AliasLogin::NotGranted
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/stalwart/src/detect/tests.rs"]
mod tests;
