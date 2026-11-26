/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use smallvec::SmallVec;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::wire::account::ResourceKind;

use crate::model::{Addresses, Domain, Inventory, Loss, Membership, Principal, PrincipalKind};

const PRIMARY_PREFIX: &str = "SMTP:";
const SMTP_TYPE: &str = "smtp";
const UNIFIED: &str = "Unified";
const GUEST: &str = "Guest";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphDomain {
    pub id: Box<str>,
    #[serde(default)]
    pub is_verified: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphUser {
    pub id: Box<str>,
    pub user_principal_name: Option<Box<str>>,
    pub mail: Option<Box<str>>,
    pub display_name: Option<Box<str>>,
    #[serde(default)]
    pub proxy_addresses: Vec<Box<str>>,
    pub account_enabled: Option<bool>,
    pub user_type: Option<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphGroup {
    pub id: Box<str>,
    pub display_name: Option<Box<str>>,
    pub mail: Option<Box<str>>,
    #[serde(default)]
    pub mail_enabled: bool,
    #[serde(default)]
    pub security_enabled: bool,
    #[serde(default)]
    pub group_types: Vec<Box<str>>,
    #[serde(default)]
    pub proxy_addresses: Vec<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphMember {
    pub id: Box<str>,
    pub mail: Option<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRoom {
    pub email_address: Option<Box<str>>,
    pub capacity: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    User,
    Shared,
    Room,
    Equipment,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupKind {
    Unified,
    Security,
    Distribution,
}

#[derive(Debug, Default)]
pub struct Directory {
    pub domains: Vec<GraphDomain>,
    pub users: Vec<(GraphUser, Purpose)>,
    pub groups: Vec<(GraphGroup, Vec<GraphMember>)>,
    pub rooms: Vec<GraphRoom>,
}

impl Purpose {
    pub fn parse(value: Option<&str>) -> Purpose {
        value
            .and_then(|value| {
                hashify::map!(
                    value.as_bytes(),
                    Purpose,
                    "user" => Purpose::User,
                    "linked" => Purpose::User,
                    "shared" => Purpose::Shared,
                    "room" => Purpose::Room,
                    "equipment" => Purpose::Equipment,
                )
                .copied()
            })
            .unwrap_or(Purpose::Other)
    }
}

impl GraphUser {
    pub fn may_have_mailbox(&self) -> bool {
        self.mail.is_some() && self.user_type.as_deref() != Some(GUEST)
    }
}

impl GraphGroup {
    pub fn kind(&self) -> Option<GroupKind> {
        if !self.mail_enabled || self.mail.is_none() {
            None
        } else if self.group_types.iter().any(|kind| &**kind == UNIFIED) {
            Some(GroupKind::Unified)
        } else if self.security_enabled {
            Some(GroupKind::Security)
        } else {
            Some(GroupKind::Distribution)
        }
    }
}

impl Directory {
    pub fn inventory(self) -> Inventory {
        let mut losses = Vec::new();
        let domains = self
            .domains
            .iter()
            .filter(|domain| domain.is_verified)
            .filter_map(|domain| match DomainName::parse(&domain.id) {
                Ok(name) => Some(name),
                Err(_) => {
                    losses.push(Loss::directory(format_args!(
                        "domain {:?} is not a valid domain name",
                        domain.id
                    )));
                    None
                }
            })
            .collect::<Vec<_>>();
        let known: HashSet<&DomainName> = domains.iter().collect();
        let capacities: HashMap<EmailAddress, u32> = self
            .rooms
            .iter()
            .filter_map(|room| {
                let address = EmailAddress::parse(room.email_address.as_deref()?).ok()?;
                Some((address, room.capacity?))
            })
            .collect();

        let mut principals = Vec::with_capacity(self.users.len() + self.groups.len());
        let mut by_id: HashMap<&str, usize> =
            HashMap::with_capacity(self.users.len() + self.groups.len());
        for (user, purpose) in &self.users {
            if *purpose == Purpose::Other {
                losses.push(Loss::directory(format_args!(
                    "the mailbox of {} reports no kind that can be migrated (userPurpose is empty, others or unknown); it is not migrated",
                    user.mail.as_deref().unwrap_or(&user.id)
                )));
                continue;
            }
            let Some(addresses) = Addresses::of(
                "user",
                &user.id,
                user.mail.as_deref(),
                &user.proxy_addresses,
                &known,
                &mut losses,
            ) else {
                continue;
            };
            let resource = |kind| PrincipalKind::Resource {
                kind,
                capacity: capacities.get(&addresses.primary).copied(),
                booking: None,
            };
            let kind = match purpose {
                Purpose::Shared => PrincipalKind::Shared,
                Purpose::Room => resource(ResourceKind::Room),
                Purpose::Equipment => resource(ResourceKind::Equipment),
                Purpose::User | Purpose::Other => PrincipalKind::User,
            };
            let mut login_forms = SmallVec::new();
            login_forms.push(Box::from(addresses.primary.as_str()));
            if let Some(upn) = &user.user_principal_name
                && !upn.eq_ignore_ascii_case(addresses.primary.as_str())
            {
                login_forms.push(upn.to_ascii_lowercase().into_boxed_str());
            }
            let disabled =
                matches!(kind, PrincipalKind::User) && user.account_enabled == Some(false);
            by_id.insert(&user.id, principals.len());
            principals.push(Principal {
                login_forms,
                disabled,
                ..addresses.principal(kind, user.display_name.clone())
            });
        }

        let mut groups = Vec::with_capacity(self.groups.len());
        for (group, members) in &self.groups {
            let Some(kind) = group.kind() else {
                continue;
            };
            let Some(addresses) = Addresses::of(
                "group",
                &group.id,
                group.mail.as_deref(),
                &group.proxy_addresses,
                &known,
                &mut losses,
            ) else {
                continue;
            };
            if matches!(kind, GroupKind::Unified) {
                losses.push(Loss::directory(format_args!(
                    "the conversations, calendar and files of Microsoft 365 group {} are not migrated (Graph app-only cannot read a group mailbox); on Stalwart it is a group mailbox that receives new mail, with its address and members",
                    addresses.primary.as_str()
                )));
            }
            by_id.insert(&group.id, principals.len());
            groups.push((principals.len(), kind, members));
            principals.push(addresses.principal(
                match kind {
                    GroupKind::Unified => PrincipalKind::Group { has_mailbox: true },
                    GroupKind::Security => PrincipalKind::Group { has_mailbox: false },
                    GroupKind::Distribution => PrincipalKind::List {
                        recipients: Vec::new(),
                    },
                },
                group.display_name.clone(),
            ));
        }

        let mut memberships = Vec::new();
        for (at, kind, members) in groups {
            let Some(group) = principals.get(at).map(|group| group.address.clone()) else {
                continue;
            };
            let address_of = |member: &GraphMember| {
                by_id
                    .get(&*member.id)
                    .and_then(|&index| principals.get(index))
                    .map(|principal| principal.address.clone())
            };
            match kind {
                GroupKind::Distribution => {
                    let mut recipients = Vec::with_capacity(members.len());
                    for member in members {
                        match address_of(member).or_else(|| {
                            member
                                .mail
                                .as_deref()
                                .and_then(|mail| EmailAddress::parse(mail).ok())
                        }) {
                            Some(recipient) => recipients.push(recipient),
                            None => losses.push(Loss::directory(format_args!(
                                "member {} of list {group} has no email address",
                                member.id
                            ))),
                        }
                    }
                    if let Some(PrincipalKind::List { recipients: slot }) =
                        principals.get_mut(at).map(|list| &mut list.kind)
                    {
                        *slot = recipients;
                    }
                }
                GroupKind::Unified | GroupKind::Security => {
                    for member in members {
                        match address_of(member) {
                            Some(address) => memberships.push(Membership {
                                group: group.clone(),
                                member: address,
                            }),
                            None => losses.push(Loss::directory(format_args!(
                                "member {} of group {group} is not a migrated account or group",
                                member.mail.as_deref().unwrap_or(&member.id)
                            ))),
                        }
                    }
                }
            }
        }

        Inventory {
            domains: domains.into_iter().map(Domain::new).collect(),
            principals,
            memberships,
            losses,
        }
    }
}

impl Addresses {
    fn of(
        what: &str,
        id: &str,
        mail: Option<&str>,
        proxy_addresses: &[Box<str>],
        known: &HashSet<&DomainName>,
        losses: &mut Vec<Loss>,
    ) -> Option<Addresses> {
        let primary = proxy_addresses
            .iter()
            .find_map(|entry| entry.strip_prefix(PRIMARY_PREFIX))
            .or(mail)?;
        let Ok(primary) = EmailAddress::parse(primary) else {
            losses.push(Loss::directory(format_args!(
                "{what} {id} has an invalid primary address {primary:?}"
            )));
            return None;
        };
        let mut aliases = SmallVec::<[EmailAddress; 2]>::new();
        for entry in proxy_addresses {
            let Some((kind, address)) = entry.split_once(':') else {
                continue;
            };
            if !kind.eq_ignore_ascii_case(SMTP_TYPE) {
                continue;
            }
            match EmailAddress::parse(address) {
                Ok(alias) if alias == primary || aliases.contains(&alias) => {}
                Ok(alias) if known.contains(alias.domain()) => aliases.push(alias),
                Ok(alias) => losses.push(Loss::directory(format_args!(
                    "alias {alias} of {primary} is in a domain the tenant has not verified"
                ))),
                Err(_) => losses.push(Loss::directory(format_args!(
                    "alias {address:?} of {primary} is not a valid address"
                ))),
            }
        }
        Some(Addresses { primary, aliases })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/microsoft/directory/tests.rs"]
mod tests;
