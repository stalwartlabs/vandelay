/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value};
use time::OffsetDateTime;

use super::desired::{Desired, DomainName, EmailAddress};
use super::{ObjectKind, PROJECT_TAG};
use crate::client::XClient;
use crate::error::{ObjectRef, StalwartError};
use crate::wire::account::{Account, AccountFilter, AccountType, Permissions, Quotas};
use crate::wire::dkim::{DkimFilter, DkimSignature};
use crate::wire::domain::{Domain, DomainFilter};
use crate::wire::mailing_list::{MailingList, MailingListFilter};
use crate::wire::{EmailAlias, JmapId, List, Set};

const DOMAIN_PROPERTIES: &[&str] = &[
    "name",
    "aliases",
    "description",
    "catchAllAddress",
    "createdAt",
];
const ACCOUNT_PROPERTIES: &[&str] = &[
    "@type",
    "name",
    "domainId",
    "aliases",
    "createdAt",
    "description",
    "quotas",
    "memberGroupIds",
    "delegateIds",
    "credentials",
    "permissions",
];
const LIST_PROPERTIES: &[&str] = &["name", "domainId", "aliases", "description", "recipients"];
const DKIM_PROPERTIES: &[&str] = &["@type", "domainId", "selector", "createdAt"];
const PASSWORD_CREDENTIAL: &str = "Password";
pub(crate) const OBJECT_ACCOUNT: &str = "Account";
pub(crate) const OBJECT_LIST: &str = "MailingList";
pub(crate) const OBJECT_DOMAIN: &str = "Domain";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDomain {
    pub id: JmapId,
    pub name: Box<str>,
    pub aliases: Vec<Box<str>>,
    pub description: Option<Box<str>>,
    pub catch_all: Option<Box<str>>,
    pub created_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    User {
        member_group_ids: Vec<JmapId>,
        password: Option<Box<str>>,
        next_credential: u64,
        permissions: Permissions,
    },
    Group,
    Resource {
        delegate_ids: Vec<JmapId>,
    },
    List {
        recipients: Vec<Box<str>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedPrincipal {
    pub id: JmapId,
    pub name: Box<str>,
    pub domain_id: JmapId,
    pub address: Option<Box<str>>,
    pub aliases: Vec<EmailAlias>,
    pub description: Option<Box<str>>,
    pub quota: Option<u64>,
    pub created_at: Option<OffsetDateTime>,
    pub detail: Detail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexedDkim {
    pub id: JmapId,
    pub created_at: Option<OffsetDateTime>,
}

#[derive(Debug, Default)]
pub struct TargetIndex {
    domains: Vec<IndexedDomain>,
    domain_by_name: HashMap<Box<str>, usize>,
    domain_by_alias: HashMap<Box<str>, usize>,
    domain_by_id: HashMap<JmapId, usize>,
    principals: Vec<IndexedPrincipal>,
    by_email: HashMap<Box<str>, usize>,
    by_id: HashMap<JmapId, usize>,
    by_list_id: HashMap<JmapId, usize>,
    dkim: HashMap<JmapId, Vec<(Box<str>, IndexedDkim)>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AccountRow {
    id: JmapId,
    #[serde(rename = "@type")]
    kind: AccountType,
    name: Box<str>,
    domain_id: JmapId,
    #[serde(default)]
    aliases: List<EmailAlias>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    created_at: Option<OffsetDateTime>,
    #[serde(default)]
    description: Option<Box<str>>,
    #[serde(default)]
    quotas: Quotas,
    #[serde(default)]
    member_group_ids: Set<JmapId>,
    #[serde(default)]
    delegate_ids: Set<JmapId>,
    #[serde(default)]
    credentials: Map<String, Value>,
    #[serde(default)]
    permissions: Permissions,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListRow {
    id: JmapId,
    name: Box<str>,
    domain_id: JmapId,
    #[serde(default)]
    aliases: List<EmailAlias>,
    #[serde(default)]
    description: Option<Box<str>>,
    #[serde(default)]
    recipients: Set<Box<str>>,
}

impl TargetIndex {
    pub fn load(client: &XClient, desired: &Desired) -> Result<TargetIndex, StalwartError> {
        TargetIndex::load_domains(client, desired.domain_names())
    }

    pub(super) fn load_domains<'d>(
        client: &XClient,
        domains: impl Iterator<Item = &'d DomainName>,
    ) -> Result<TargetIndex, StalwartError> {
        let mut index = TargetIndex::default();
        let ids = client.query::<Domain>(&DomainFilter::default())?;
        for domain in client.get::<Domain>(&ids, Some(DOMAIN_PROPERTIES))? {
            index.insert_domain(domain);
        }
        let mut seen = HashSet::new();
        let affected: Vec<JmapId> = domains
            .filter_map(|name| index.domain(name.as_str()))
            .filter(|domain| seen.insert(&domain.id))
            .map(|domain| domain.id.clone())
            .collect();
        let mut accounts = Vec::new();
        for domain_id in &affected {
            let filter = AccountFilter {
                domain_id: Some(&domain_id.0),
                ..AccountFilter::default()
            };
            let ids = client.query::<Account>(&filter)?;
            accounts.extend(client.get_as::<Account, AccountRow>(&ids, Some(ACCOUNT_PROPERTIES))?);
        }
        let ids = client.query::<MailingList>(&MailingListFilter::default())?;
        let lists = client.get_as::<MailingList, ListRow>(&ids, Some(LIST_PROPERTIES))?;
        let mut signatures = Vec::new();
        for domain_id in &affected {
            let filter = DkimFilter {
                domain_id: Some(&domain_id.0),
            };
            let ids = client.query::<DkimSignature>(&filter)?;
            signatures.extend(client.get::<DkimSignature>(&ids, Some(DKIM_PROPERTIES))?);
        }
        let affected: HashSet<&JmapId> = affected.iter().collect();
        let lists = lists.into_iter().filter(|list| {
            affected.contains(&list.domain_id)
                || list
                    .aliases
                    .0
                    .iter()
                    .any(|a| affected.contains(&a.domain_id))
        });
        for account in accounts {
            index.insert_account(account);
        }
        for list in lists {
            index.insert_list(list);
        }
        for signature in signatures {
            index.insert_dkim(signature);
        }
        Ok(index)
    }

    pub fn principals(&self) -> &[IndexedPrincipal] {
        &self.principals
    }

    pub fn domains(&self) -> &[IndexedDomain] {
        &self.domains
    }

    pub fn domain(&self, name: &str) -> Option<&IndexedDomain> {
        self.domain_by_name
            .get(name)
            .and_then(|&slot| self.domains.get(slot))
    }

    pub fn domain_with_alias(&self, alias: &str) -> Option<&IndexedDomain> {
        self.domain_by_alias
            .get(alias)
            .and_then(|&slot| self.domains.get(slot))
    }

    pub fn domain_by_id(&self, id: &JmapId) -> Option<&IndexedDomain> {
        self.domain_by_id
            .get(id)
            .and_then(|&slot| self.domains.get(slot))
    }

    pub fn principal(&self, kind: ObjectKind, id: &JmapId) -> Option<&IndexedPrincipal> {
        let ids = match kind {
            ObjectKind::MailingList => &self.by_list_id,
            _ => &self.by_id,
        };
        ids.get(id).and_then(|&slot| self.principals.get(slot))
    }

    pub fn owner(&self, address: &str) -> Option<&IndexedPrincipal> {
        self.by_email
            .get(address)
            .and_then(|&slot| self.principals.get(slot))
    }

    pub fn dkim(&self, domain_id: &JmapId, selector: &str) -> Option<&IndexedDkim> {
        self.dkim
            .get(domain_id)?
            .iter()
            .find(|(known, _)| &**known == selector)
            .map(|(_, dkim)| dkim)
    }

    pub fn insert_domain(&mut self, domain: Domain) {
        let Some(id) = domain.id else {
            return;
        };
        let slot = self.domains.len();
        self.domain_by_name.insert(domain.name.clone(), slot);
        for alias in &domain.aliases.0 {
            self.domain_by_alias.insert(alias.clone(), slot);
        }
        self.domain_by_id.insert(id.clone(), slot);
        self.domains.push(IndexedDomain {
            id,
            name: domain.name,
            aliases: domain.aliases.0,
            description: domain.description,
            catch_all: domain.catch_all_address,
            created_at: domain.created_at,
        });
    }

    fn insert_account(&mut self, row: AccountRow) {
        let detail = match row.kind {
            AccountType::User => {
                let mut password = None;
                let mut next_credential = 0;
                for (key, credential) in &row.credentials {
                    if let Ok(slot) = key.parse::<u64>() {
                        next_credential = next_credential.max(slot.saturating_add(1));
                    }
                    if credential.get("@type").and_then(Value::as_str) == Some(PASSWORD_CREDENTIAL)
                    {
                        password = Some(key.as_str().into());
                    }
                }
                Detail::User {
                    member_group_ids: row.member_group_ids.0,
                    password,
                    next_credential,
                    permissions: row.permissions,
                }
            }
            AccountType::Group => Detail::Group,
            AccountType::Resource => Detail::Resource {
                delegate_ids: row.delegate_ids.0,
            },
        };
        self.insert_principal(IndexedPrincipal {
            id: row.id,
            name: row.name,
            domain_id: row.domain_id,
            address: None,
            aliases: row.aliases.0,
            description: row.description,
            quota: row.quotas.max_disk_quota,
            created_at: row.created_at,
            detail,
        });
    }

    fn insert_list(&mut self, row: ListRow) {
        self.insert_principal(IndexedPrincipal {
            id: row.id,
            name: row.name,
            domain_id: row.domain_id,
            address: None,
            aliases: row.aliases.0,
            description: row.description,
            quota: None,
            created_at: None,
            detail: Detail::List {
                recipients: row.recipients.0,
            },
        });
    }

    pub fn insert_principal(&mut self, mut principal: IndexedPrincipal) {
        let slot = self.principals.len();
        principal.address = self.address(&principal.name, &principal.domain_id);
        if let Some(address) = &principal.address {
            self.by_email.insert(address.clone(), slot);
        }
        for alias in &principal.aliases {
            if let Some(address) = self.address(&alias.name, &alias.domain_id) {
                self.by_email.insert(address, slot);
            }
        }
        let ids = match principal.detail {
            Detail::List { .. } => &mut self.by_list_id,
            _ => &mut self.by_id,
        };
        ids.insert(principal.id.clone(), slot);
        self.principals.push(principal);
    }

    pub fn insert_dkim(&mut self, signature: DkimSignature) {
        let Some(id) = signature.id else {
            return;
        };
        self.dkim.entry(signature.domain_id).or_default().push((
            signature.selector,
            IndexedDkim {
                id,
                created_at: signature.created_at,
            },
        ));
    }

    pub fn address(&self, local: &str, domain_id: &JmapId) -> Option<Box<str>> {
        let domain = self.domain_by_id(domain_id)?;
        let mut address = String::with_capacity(local.len() + 1 + domain.name.len());
        EmailAddress::push_local(&mut address, local);
        address.push('@');
        address.push_str(&domain.name);
        Some(address.into())
    }

    pub fn addresses<'a>(
        &'a self,
        principal: &'a IndexedPrincipal,
    ) -> impl Iterator<Item = Box<str>> + 'a {
        principal
            .aliases
            .iter()
            .filter_map(|alias| self.address(&alias.name, &alias.domain_id))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OwnerObject {
    Account,
    MailingList,
    Domain,
}

impl OwnerObject {
    pub(crate) fn kind(self) -> ObjectKind {
        match self {
            OwnerObject::Account => ObjectKind::User,
            OwnerObject::MailingList => ObjectKind::MailingList,
            OwnerObject::Domain => ObjectKind::Domain,
        }
    }

    pub(crate) fn parse(object: &str) -> Option<OwnerObject> {
        hashify::map!(object.as_bytes(), OwnerObject,
            "Account" => OwnerObject::Account,
            "MailingList" => OwnerObject::MailingList,
            "Domain" => OwnerObject::Domain,
        )
        .copied()
    }
}

impl TargetIndex {
    pub(crate) fn with_domains(source: &TargetIndex) -> TargetIndex {
        TargetIndex {
            domains: source.domains.clone(),
            domain_by_name: source.domain_by_name.clone(),
            domain_by_alias: source.domain_by_alias.clone(),
            domain_by_id: source.domain_by_id.clone(),
            ..TargetIndex::default()
        }
    }

    pub(crate) fn add_domain(&mut self, id: JmapId, name: &str) {
        if self.domain_by_id.contains_key(&id) {
            return;
        }
        let slot = self.domains.len();
        self.domain_by_name.insert(name.into(), slot);
        self.domain_by_id.insert(id.clone(), slot);
        self.domains.push(IndexedDomain {
            id,
            name: name.into(),
            aliases: Vec::new(),
            description: None,
            catch_all: None,
            created_at: None,
        });
    }

    pub(crate) fn fetch(
        &mut self,
        client: &XClient,
        object: OwnerObject,
        ids: &[JmapId],
    ) -> Result<(), StalwartError> {
        match object {
            OwnerObject::Account => {
                for row in client.get_as::<Account, AccountRow>(ids, Some(ACCOUNT_PROPERTIES))? {
                    self.insert_account(row);
                }
            }
            OwnerObject::MailingList => {
                for row in client.get_as::<MailingList, ListRow>(ids, Some(LIST_PROPERTIES))? {
                    self.insert_list(row);
                }
            }
            OwnerObject::Domain => {
                for domain in client.get::<Domain>(ids, Some(DOMAIN_PROPERTIES))? {
                    if domain
                        .id
                        .as_ref()
                        .is_none_or(|id| !self.domain_by_id.contains_key(id))
                    {
                        self.insert_domain(domain);
                    }
                }
            }
        }
        Ok(())
    }
}

impl IndexedDomain {
    pub fn marked_by_other(&self, project_id: &str) -> bool {
        self.description
            .as_deref()
            .and_then(|description| description.strip_prefix(PROJECT_TAG))
            .is_some_and(|marker| {
                !marker.is_empty()
                    && marker != project_id
                    && !marker.chars().any(|c| c.is_whitespace() || c.is_control())
            })
    }

    pub(crate) fn reference(&self) -> ObjectRef {
        ObjectRef {
            object: OBJECT_DOMAIN.into(),
            id: self.id.clone(),
        }
    }
}

impl IndexedPrincipal {
    pub(crate) fn is_kind(&self, kind: ObjectKind) -> bool {
        matches!(
            (kind, &self.detail),
            (ObjectKind::User, Detail::User { .. })
                | (ObjectKind::Group, Detail::Group)
                | (ObjectKind::Resource, Detail::Resource { .. })
                | (ObjectKind::MailingList, Detail::List { .. })
        )
    }

    pub fn object(&self) -> &'static str {
        match self.detail {
            Detail::List { .. } => OBJECT_LIST,
            _ => OBJECT_ACCOUNT,
        }
    }

    pub fn reference(&self) -> ObjectRef {
        ObjectRef {
            object: self.object().into(),
            id: self.id.clone(),
        }
    }

    pub fn same(&self, other: &IndexedPrincipal) -> bool {
        self.id == other.id && self.object() == other.object()
    }

    pub fn is(&self, address: &EmailAddress) -> bool {
        self.address.as_deref() == Some(address.as_str())
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/provision/index/tests.rs"]
mod tests;
