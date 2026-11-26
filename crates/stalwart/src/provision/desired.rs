/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::cmp::Ordering;
use std::str::FromStr;
use std::{fmt, iter};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use smallvec::SmallVec;

use crate::secret::{HashRefusal, SourceCredential};
use crate::wire::account::{Booking, Login, ResourceKind};
use crate::wire::dkim::{DkimAlgorithm, PrivateKeyPem};
use crate::wire::domain::DkimManagement;
use crate::wire::{JmapId, deserialize_parsed};

const MAX_DOMAIN_LEN: usize = 253;
const MAX_LOCAL_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid address {0:?}")]
pub struct AddressError(Box<str>);

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DomainName(Box<str>);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EmailAddress {
    full: Box<str>,
    local: Box<str>,
    domain: DomainName,
}

impl Ord for EmailAddress {
    fn cmp(&self, other: &EmailAddress) -> Ordering {
        self.full.cmp(&other.full)
    }
}

impl PartialOrd for EmailAddress {
    fn partial_cmp(&self, other: &EmailAddress) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl DomainName {
    pub fn parse(name: &str) -> Result<DomainName, AddressError> {
        let trimmed = name.strip_suffix('.').unwrap_or(name);
        if trimmed.is_empty()
            || trimmed.len() > MAX_DOMAIN_LEN
            || !trimmed.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            return Err(AddressError(name.into()));
        }
        Ok(DomainName(trimmed.to_ascii_lowercase().into()))
    }

    pub fn parse_exact(name: &str) -> Result<DomainName, AddressError> {
        let parsed = DomainName::parse(name)?;
        if !parsed.0.eq_ignore_ascii_case(name) {
            return Err(AddressError(name.into()));
        }
        Ok(parsed)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DomainName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for DomainName {
    type Err = AddressError;

    fn from_str(name: &str) -> Result<DomainName, AddressError> {
        DomainName::parse(name)
    }
}

impl Serialize for DomainName {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DomainName {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_parsed(deserializer, DomainName::parse)
    }
}

impl EmailAddress {
    pub(crate) fn push_local(out: &mut String, local: &str) {
        if local.is_ascii() {
            let start = out.len();
            out.push_str(local);
            if let Some(pushed) = out.get_mut(start..) {
                pushed.make_ascii_lowercase();
            }
        } else {
            out.extend(local.chars().flat_map(char::to_lowercase));
        }
    }

    pub fn parse(address: &str) -> Result<EmailAddress, AddressError> {
        let invalid = || AddressError(address.into());
        let (local, domain) = address.rsplit_once('@').ok_or_else(invalid)?;
        if local.is_empty()
            || local
                .bytes()
                .any(|b| b == b'@' || b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(invalid());
        }
        let domain = DomainName::parse(domain).map_err(|_| invalid())?;
        let mut full = String::with_capacity(local.len() + 1 + domain.0.len());
        EmailAddress::push_local(&mut full, local);
        let local_len = full.len();
        if local_len > MAX_LOCAL_LEN {
            return Err(invalid());
        }
        full.push('@');
        full.push_str(&domain.0);
        let local = full.get(..local_len).unwrap_or_default().into();
        Ok(EmailAddress {
            full: full.into(),
            local,
            domain,
        })
    }

    pub fn parse_exact(address: &str) -> Result<EmailAddress, AddressError> {
        let parsed = EmailAddress::parse(address)?;
        if !parsed.full.eq_ignore_ascii_case(address) {
            return Err(AddressError(address.into()));
        }
        Ok(parsed)
    }

    pub fn as_str(&self) -> &str {
        &self.full
    }

    pub fn local(&self) -> &str {
        &self.local
    }

    pub fn domain(&self) -> &DomainName {
        &self.domain
    }
}

impl fmt::Display for EmailAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full)
    }
}

impl FromStr for EmailAddress {
    type Err = AddressError;

    fn from_str(address: &str) -> Result<EmailAddress, AddressError> {
        EmailAddress::parse(address)
    }
}

impl Serialize for EmailAddress {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for EmailAddress {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_parsed(deserializer, EmailAddress::parse)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Desired {
    pub domains: Vec<DomainSpec>,
    pub dkim: Vec<DkimSpec>,
    pub groups: Vec<GroupSpec>,
    pub group_refs: Vec<GroupRef>,
    pub lists: Vec<ListSpec>,
    pub accounts: Vec<AccountSpec>,
    pub resources: Vec<ResourceSpec>,
    pub catch_all: Vec<(DomainName, EmailAddress)>,
}

impl Desired {
    pub fn is_empty(&self) -> bool {
        self.domains.is_empty()
            && self.dkim.is_empty()
            && self.groups.is_empty()
            && self.group_refs.is_empty()
            && self.lists.is_empty()
            && self.accounts.is_empty()
            && self.resources.is_empty()
            && self.catch_all.is_empty()
    }

    pub(crate) fn domain_names(&self) -> impl Iterator<Item = &DomainName> {
        let principals = self
            .groups
            .iter()
            .map(|g| &g.principal)
            .chain(self.accounts.iter().map(|a| &a.principal))
            .chain(self.resources.iter().map(|r| &r.principal))
            .flat_map(|p| iter::once(&p.address).chain(&p.aliases));
        let references = self
            .group_refs
            .iter()
            .flat_map(|r| iter::once(&r.address).chain(&r.members));
        let lists = self
            .lists
            .iter()
            .flat_map(|l| iter::once(&l.address).chain(&l.aliases));
        self.domains
            .iter()
            .map(|d| &d.name)
            .chain(
                principals
                    .chain(lists)
                    .chain(references)
                    .map(EmailAddress::domain),
            )
            .chain(self.dkim.iter().map(|d| &d.domain))
    }
}

#[derive(Debug, Clone)]
pub struct DomainSpec {
    pub name: DomainName,
    pub aliases: Vec<DomainName>,
    pub dkim: DkimManagement,
}

#[derive(Debug, Clone)]
pub struct DkimSpec {
    pub domain: DomainName,
    pub selector: Box<str>,
    pub algorithm: DkimAlgorithm,
    pub private_key: PrivateKeyPem,
}

#[derive(Debug, Clone)]
pub struct PrincipalSpec {
    pub address: EmailAddress,
    pub display: Option<Box<str>>,
    pub aliases: SmallVec<[EmailAddress; 2]>,
    pub quota: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GroupSpec {
    pub principal: PrincipalSpec,
    pub members: Vec<EmailAddress>,
}

#[derive(Debug, Clone)]
pub struct GroupRef {
    pub address: EmailAddress,
    pub members: Vec<EmailAddress>,
}

#[derive(Debug, Clone)]
pub struct ListSpec {
    pub address: EmailAddress,
    pub display: Option<Box<str>>,
    pub aliases: SmallVec<[EmailAddress; 2]>,
    pub recipients: Vec<EmailAddress>,
}

#[derive(Debug, Clone)]
pub struct AccountSpec {
    pub principal: PrincipalSpec,
    pub groups: SmallVec<[EmailAddress; 2]>,
    pub credential: CredentialPlan,
    pub role: RoleSpec,
    pub login: LoginPlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginPlan {
    Mirror(Login),
    AtCreate(Login),
}

impl LoginPlan {
    pub fn login(self) -> Login {
        match self {
            LoginPlan::Mirror(login) | LoginPlan::AtCreate(login) => login,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ResourceSpec {
    pub principal: PrincipalSpec,
    pub kind: ResourceKind,
    pub capacity: Option<u64>,
    pub location: Option<Box<str>>,
    pub booking: Option<Booking>,
    pub delegates: Vec<EmailAddress>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleSpec {
    Default,
    Admin,
    Custom(Vec<JmapId>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialPlan {
    Carry(SourceCredential),
    Temporary {
        vault_key: Box<str>,
        force_change: bool,
    },
    External,
    Settled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cleartext {
    Carry,
    Replace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotCarried {
    Refused(HashRefusal),
    Cleartext,
}

impl CredentialPlan {
    pub fn carry(raw: &[u8], cleartext: Cleartext) -> Result<SourceCredential, NotCarried> {
        match SourceCredential::try_from(raw).map_err(NotCarried::Refused)? {
            SourceCredential::Cleartext(_) if cleartext == Cleartext::Replace => {
                Err(NotCarried::Cleartext)
            }
            credential => Ok(credential),
        }
    }
}
