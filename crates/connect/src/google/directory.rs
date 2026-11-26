/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::iter;

use serde::Deserialize;
use smallvec::{SmallVec, smallvec};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::wire::account::ResourceKind;

use crate::model::{Addresses, Domain, Inventory, Loss, Membership, Principal, PrincipalKind};

const ENABLED: &str = "true";
const CONFERENCE_ROOM: &str = "CONFERENCE_ROOM";
const CUSTOMER_MEMBER: &str = "CUSTOMER";
const ANYONE_CAN_POST: &str = "ANYONE_CAN_POST";
const SLUG_MAX: usize = 55;
const SLUG_EMPTY: &str = "resource";
const SUFFIX_BYTES: usize = 4;
const GOOGLE_TEST_DOMAIN: &str = ".test-google-a.com";

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleDomain {
    pub domain_name: Box<str>,
    #[serde(default)]
    pub verified: bool,
    #[serde(default)]
    pub is_primary: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleDomainAlias {
    pub domain_alias_name: Box<str>,
    pub parent_domain_name: Box<str>,
    #[serde(default)]
    pub verified: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleUser {
    pub id: Box<str>,
    pub primary_email: Box<str>,
    #[serde(default)]
    pub name: Option<UserName>,
    #[serde(default)]
    pub aliases: Vec<Box<str>>,
    #[serde(default)]
    pub non_editable_aliases: Vec<Box<str>>,
    #[serde(default)]
    pub suspended: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub is_mailbox_setup: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserName {
    pub full_name: Option<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleGroup {
    pub id: Box<str>,
    pub email: Box<str>,
    pub name: Option<Box<str>>,
    #[serde(default)]
    pub aliases: Vec<Box<str>>,
    #[serde(default)]
    pub non_editable_aliases: Vec<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleMember {
    pub id: Option<Box<str>>,
    pub email: Option<Box<str>>,
    #[serde(rename = "type")]
    pub kind: Option<Box<str>>,
    #[serde(default, rename = "delivery_settings")]
    pub delivery: Option<Box<str>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GoogleResource {
    pub resource_id: Option<Box<str>>,
    pub resource_email: Option<Box<str>>,
    pub resource_name: Option<Box<str>>,
    pub resource_category: Option<Box<str>>,
    pub capacity: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettings {
    pub enable_collaborative_inbox: Option<Box<str>>,
    pub who_can_post_message: Option<Box<str>>,
    pub is_archived: Option<Box<str>>,
}

#[derive(Debug, Default)]
pub struct Directory {
    pub domains: Vec<GoogleDomain>,
    pub domain_aliases: Vec<GoogleDomainAlias>,
    pub users: Vec<GoogleUser>,
    pub groups: Vec<(GoogleGroup, Option<GroupSettings>, Vec<GoogleMember>)>,
    pub resources: Vec<GoogleResource>,
    pub vanished: Vec<Box<str>>,
}

struct Domains {
    list: Vec<Domain>,
    names: HashMap<DomainName, usize>,
    parents: HashMap<DomainName, DomainName>,
    primary: Option<usize>,
}

impl GroupSettings {
    pub fn collaborative_inbox(&self) -> bool {
        self.enable_collaborative_inbox.as_deref() == Some(ENABLED)
    }

    pub fn archived(&self) -> bool {
        self.is_archived.as_deref() == Some(ENABLED)
    }

    pub fn restricted_posting(&self) -> Option<&str> {
        self.who_can_post_message
            .as_deref()
            .filter(|who| *who != ANYONE_CAN_POST)
    }
}

impl Directory {
    pub fn inventory(self) -> Inventory {
        let mut losses = Vec::new();
        let domains = Domains::of(&self.domains, &self.domain_aliases, &mut losses);
        let mut principals =
            Vec::with_capacity(self.users.len() + self.groups.len() + self.resources.len());

        for user in &self.users {
            if !user.is_mailbox_setup {
                losses.push(Loss::directory(format_args!(
                    "user {} has no Gmail mailbox and is not migrated",
                    user.primary_email
                )));
                continue;
            }
            let Some(addresses) = domains.addresses(
                &user.primary_email,
                &user.aliases,
                &user.non_editable_aliases,
                &mut losses,
            ) else {
                continue;
            };
            let login_forms = smallvec![Box::from(addresses.primary.as_str())];
            principals.push(Principal {
                login_forms,
                disabled: user.suspended || user.archived,
                ..addresses.principal(
                    PrincipalKind::User,
                    user.name.as_ref().and_then(|name| name.full_name.clone()),
                )
            });
        }

        for group in &self.vanished {
            losses.push(Loss::directory(format_args!(
                "group {group} was deleted while the directory was read and is not migrated"
            )));
        }
        let mut groups = Vec::with_capacity(self.groups.len());
        for (group, settings, members) in &self.groups {
            let Some(addresses) = domains.addresses(
                &group.email,
                &group.aliases,
                &group.non_editable_aliases,
                &mut losses,
            ) else {
                continue;
            };
            match settings {
                Some(settings) => {
                    if let Some(who) = settings.restricted_posting() {
                        losses.push(Loss::directory(format_args!(
                            "group {} accepts mail only from {who} in Google; the migrated group accepts mail from any sender",
                            addresses.primary
                        )));
                    }
                    if settings.archived() {
                        losses.push(Loss::directory(format_args!(
                            "the message archive of group {} is not migrated",
                            addresses.primary
                        )));
                    }
                }
                None => losses.push(Loss::directory(format_args!(
                    "the service account is not delegated apps.groups.settings, so the settings of group {} are not read: the migrated group accepts mail from any sender and becomes a list of its members, even if it is a collaborative inbox in Google, and its message archive, if any, is not migrated",
                    addresses.primary
                ))),
            }
            let inbox = settings
                .as_ref()
                .is_some_and(GroupSettings::collaborative_inbox);
            if inbox {
                losses.push(Loss::directory(format_args!(
                    "the conversations of collaborative inbox {} live in Google Groups and are not migrated; its mailbox starts empty",
                    addresses.primary
                )));
            }
            groups.push((principals.len(), inbox, members));
            principals.push(addresses.principal(
                if inbox {
                    PrincipalKind::Group { has_mailbox: true }
                } else {
                    PrincipalKind::List {
                        recipients: Vec::new(),
                    }
                },
                group.name.clone(),
            ));
        }

        let primary = domains.primary.and_then(|at| domains.list.get(at));
        let mut outside = Vec::new();
        for resource in &self.resources {
            let name = resource.resource_name.as_deref().unwrap_or_default();
            let Some(address) = resource
                .resource_email
                .as_deref()
                .and_then(|email| EmailAddress::parse(email).ok())
            else {
                losses.push(Loss::directory(format_args!(
                    "calendar resource {name:?} has no valid address and is not migrated"
                )));
                continue;
            };
            if domains.migrated(address.domain()) {
                principals.push(resource_principal(resource, address, None));
            } else if primary.is_some() {
                outside.push((resource, address, slug(name)));
            } else {
                losses.push(Loss::directory(format_args!(
                    "calendar resource {name:?} has the address {address}, outside the tenant's domains, and is not migrated; create it by hand"
                )));
            }
        }

        if let Some(primary) = primary.filter(|_| !outside.is_empty()) {
            let taken = self.taken_locals(primary, &principals);
            let mut slugs: HashMap<&str, u32> = HashMap::with_capacity(outside.len());
            for (_, _, slug) in &outside {
                *slugs.entry(slug).or_default() += 1;
            }
            let mut proposed = 0usize;
            let mut local = String::with_capacity(
                SLUG_MAX + 2 + 2 * SUFFIX_BYTES + primary.name.as_str().len(),
            );
            for (resource, address, slug) in &outside {
                local.clear();
                local.push_str(slug);
                if taken.contains(slug.as_str())
                    || slugs.get(slug.as_str()).is_some_and(|&count| count > 1)
                {
                    let id = resource.resource_id.as_deref().unwrap_or(address.as_str());
                    local.push('-');
                    for byte in blake3::hash(id.as_bytes())
                        .as_bytes()
                        .iter()
                        .take(SUFFIX_BYTES)
                    {
                        let _ = write!(local, "{byte:02x}");
                    }
                }
                local.push('@');
                local.push_str(primary.name.as_str());
                match EmailAddress::parse(&local) {
                    Ok(target) => {
                        proposed += 1;
                        principals.push(resource_principal(resource, address.clone(), Some(target)));
                    }
                    Err(_) => losses.push(Loss::directory(format_args!(
                        "calendar resource {address} cannot be given the address {local}, and is not migrated; create it by hand"
                    ))),
                }
            }
            if proposed > 0 {
                losses.push(Loss::directory(format_args!(
                    "{proposed} calendar resources get new addresses in {}: invitations sent to their Google addresses, and events that booked them, keep naming @resource.calendar.google.com",
                    primary.name
                )));
            }
        }

        let mut by_address: HashMap<EmailAddress, usize> = HashMap::with_capacity(principals.len());
        for (at, principal) in principals.iter().enumerate() {
            for address in iter::once(&principal.address).chain(&principal.aliases) {
                by_address.entry(address.clone()).or_insert(at);
            }
        }

        let mut memberships = Vec::new();
        for (at, inbox, members) in groups {
            let Some(group) = principals.get(at).map(|group| group.address.clone()) else {
                continue;
            };
            let mut recipients = Vec::with_capacity(if inbox { 0 } else { members.len() });
            for member in members {
                if member.kind.as_deref() == Some(CUSTOMER_MEMBER) {
                    losses.push(Loss::directory(format_args!(
                        "every user of the organisation is a member of {group}; add the members by hand"
                    )));
                    continue;
                }
                let Some(address) = member
                    .email
                    .as_deref()
                    .and_then(|email| EmailAddress::parse(email).ok())
                else {
                    losses.push(Loss::directory(format_args!(
                        "member {} of {group} has no valid email address",
                        member.id.as_deref().unwrap_or_default()
                    )));
                    continue;
                };
                if !inbox
                    && hashify::set!(
                        member.delivery.as_deref().unwrap_or_default().as_bytes(),
                        "NONE",
                        "DISABLED"
                    )
                {
                    losses.push(Loss::directory(format_args!(
                        "member {address} of {group} receives no mail from it in Google and is not migrated as a member"
                    )));
                    continue;
                }
                if !inbox {
                    if domains.migrated(address.domain()) && !by_address.contains_key(&address) {
                        losses.push(Loss::directory(format_args!(
                            "member {address} of {group} is not a migrated account, so it is dropped from the list"
                        )));
                    } else {
                        recipients.push(address);
                    }
                    continue;
                }
                match by_address
                    .get(&address)
                    .and_then(|&index| principals.get(index))
                {
                    Some(member) => memberships.push(Membership {
                        group: group.clone(),
                        member: member.address.clone(),
                    }),
                    None => losses.push(Loss::directory(format_args!(
                        "member {address} of {group} is not a migrated account or group"
                    ))),
                }
            }
            if let Some(PrincipalKind::List { recipients: slot }) =
                principals.get_mut(at).map(|list| &mut list.kind)
            {
                *slot = recipients;
            }
        }

        Inventory {
            domains: domains.list,
            principals,
            memberships,
            losses,
        }
    }

    fn taken_locals(&self, primary: &Domain, principals: &[Principal]) -> HashSet<Box<str>> {
        let mut taken = HashSet::new();
        for principal in principals {
            for address in iter::once(&principal.address).chain(&principal.aliases) {
                if *address.domain() == primary.name {
                    taken.insert(Box::from(address.local()));
                }
            }
        }
        if primary.aliases.is_empty() {
            return taken;
        }
        let users = self
            .users
            .iter()
            .filter(|user| user.is_mailbox_setup)
            .flat_map(|user| user.aliases.iter().chain(&user.non_editable_aliases));
        let groups = self
            .groups
            .iter()
            .flat_map(|(group, _, _)| group.aliases.iter().chain(&group.non_editable_aliases));
        for alias in users.chain(groups) {
            if let Ok(alias) = EmailAddress::parse(alias)
                && primary.aliases.contains(alias.domain())
            {
                taken.insert(Box::from(alias.local()));
            }
        }
        taken
    }
}

impl Domains {
    fn of(
        domains: &[GoogleDomain],
        aliases: &[GoogleDomainAlias],
        losses: &mut Vec<Loss>,
    ) -> Domains {
        let mut list = Vec::with_capacity(domains.len());
        let mut primary = None;
        for domain in domains {
            match DomainName::parse(&domain.domain_name) {
                Ok(name) if domain.verified => {
                    if domain.is_primary {
                        primary = Some(list.len());
                    }
                    list.push(Domain::new(name));
                }
                Ok(name) => losses.push(Loss::directory(format_args!(
                    "domain {name} is not verified in Google Workspace and is not migrated"
                ))),
                Err(_) => losses.push(Loss::directory(format_args!(
                    "domain {:?} is not a valid domain name",
                    domain.domain_name
                ))),
            }
        }
        let names: HashMap<DomainName, usize> = list
            .iter()
            .enumerate()
            .map(|(at, domain)| (domain.name.clone(), at))
            .collect();
        let mut parents = HashMap::with_capacity(aliases.len());
        for alias in aliases {
            let (Ok(name), Ok(parent)) = (
                DomainName::parse(&alias.domain_alias_name),
                DomainName::parse(&alias.parent_domain_name),
            ) else {
                losses.push(Loss::directory(format_args!(
                    "domain alias {:?} of {:?} is not a valid domain name",
                    alias.domain_alias_name, alias.parent_domain_name
                )));
                continue;
            };
            if name.as_str().ends_with(GOOGLE_TEST_DOMAIN) {
                losses.push(Loss::directory(format_args!(
                    "domain alias {name} is the test domain Google adds to every Workspace account; it receives mail only through Google and is not migrated"
                )));
                continue;
            }
            let Some(domain) = names.get(&parent).and_then(|&at| list.get_mut(at)) else {
                losses.push(Loss::directory(format_args!(
                    "domain alias {name} points to {parent}, which is not a migrated domain"
                )));
                continue;
            };
            if !alias.verified {
                losses.push(Loss::directory(format_args!(
                    "domain alias {name} is not verified in Google Workspace and is not migrated"
                )));
                continue;
            }
            if !domain.aliases.contains(&name) {
                domain.aliases.push(name.clone());
            }
            parents.insert(name, parent);
        }
        Domains {
            list,
            names,
            parents,
            primary,
        }
    }

    fn migrated(&self, name: &DomainName) -> bool {
        self.names.contains_key(name)
    }

    fn addresses(
        &self,
        primary: &str,
        aliases: &[Box<str>],
        automatic: &[Box<str>],
        losses: &mut Vec<Loss>,
    ) -> Option<Addresses> {
        let Ok(primary) = EmailAddress::parse(primary) else {
            losses.push(Loss::directory(format_args!(
                "{primary:?} is not a valid address and is not migrated"
            )));
            return None;
        };
        if !self.migrated(primary.domain()) {
            losses.push(Loss::directory(format_args!(
                "{primary} is in a domain that is not migrated, so it is skipped"
            )));
            return None;
        }
        let mut out = Addresses {
            primary,
            aliases: SmallVec::new(),
        };
        let mut indirect = SmallVec::<[EmailAddress; 2]>::new();
        for alias in aliases {
            match EmailAddress::parse(alias) {
                Ok(alias) if self.migrated(alias.domain()) => out.add(alias),
                Ok(alias) => indirect.push(alias),
                Err(_) => losses.push(Loss::directory(format_args!(
                    "alias {alias:?} of {} is not a valid address",
                    out.primary
                ))),
            }
        }
        for alias in automatic {
            match EmailAddress::parse(alias) {
                Ok(alias) if self.migrated(alias.domain()) => out.add(alias),
                Ok(alias) if self.parents.contains_key(alias.domain()) => indirect.push(alias),
                Ok(_) => {}
                Err(_) => losses.push(Loss::directory(format_args!(
                    "alias {alias:?} of {} is not a valid address",
                    out.primary
                ))),
            }
        }
        for alias in indirect {
            self.check_covered(&out, &alias, losses);
        }
        Some(out)
    }

    fn check_covered(&self, addresses: &Addresses, alias: &EmailAddress, losses: &mut Vec<Loss>) {
        let covered = self.parents.get(alias.domain()).is_some_and(|parent| {
            iter::once(&addresses.primary)
                .chain(&addresses.aliases)
                .any(|address| address.domain() == parent && address.local() == alias.local())
        });
        if !covered {
            losses.push(Loss::directory(format_args!(
                "alias {alias} of {} is outside the tenant's domains, or in a domain alias without a matching address, and is not migrated",
                addresses.primary
            )));
        }
    }
}

fn resource_principal(
    resource: &GoogleResource,
    address: EmailAddress,
    target: Option<EmailAddress>,
) -> Principal {
    let kind = if resource.resource_category.as_deref() == Some(CONFERENCE_ROOM) {
        ResourceKind::Room
    } else {
        ResourceKind::Equipment
    };
    let mut principal = Addresses {
        primary: address,
        aliases: SmallVec::new(),
    }
    .principal(
        PrincipalKind::Resource {
            kind,
            capacity: resource.capacity.and_then(|c| u32::try_from(c).ok()),
            booking: None,
        },
        resource.resource_name.clone(),
    );
    principal.target = target;
    principal
}

fn slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len().min(SLUG_MAX));
    let mut gap = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            gap = true;
            continue;
        }
        let dash = gap && !out.is_empty();
        if out.len() + 1 + usize::from(dash) > SLUG_MAX {
            break;
        }
        if dash {
            out.push('-');
        }
        out.push(c.to_ascii_lowercase());
        gap = false;
    }
    if out.is_empty() {
        out.push_str(SLUG_EMPTY);
    }
    out
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/google/directory/tests.rs"]
mod tests;
