/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;

use smallvec::SmallVec;
use vandelay_engine::net::ldap::proto::Entry;
use vandelay_stalwart::provision::desired::EmailAddress;
use vandelay_stalwart::wire::account::ResourceKind;

use super::{
    ACCOUNT_CONTROL, ACCOUNT_DISABLED, CAPACITY, DISPLAY, HARD_LIMIT, HOME_DATABASE, Kind, Listing,
    MAIL, PROXIES, Quota, Record, SMTP, USE_DEFAULTS, collect, folded, is_member, kilobytes,
    lowered, range_next, text,
};
use crate::model::{Loss, Membership, Principal, PrincipalKind};

impl Record {
    pub fn of(entry: &Entry<'_>, kind: Kind) -> Option<(Record, Option<u64>)> {
        let dn = entry.dn_text().ok()?.into();
        let mut members = Vec::new();
        let mut proxies = Vec::new();
        let mut unreadable = 0;
        let mut next = None;
        if let Some(attribute) = entry
            .attributes()
            .iter()
            .find(|attribute| is_member(attribute.name()))
        {
            collect(attribute, &mut members, &mut unreadable);
            next = range_next(attribute.name());
        }
        if let Some(attribute) = entry.attribute(PROXIES) {
            collect(attribute, &mut proxies, &mut unreadable);
        }
        let quota = match text(entry, USE_DEFAULTS) {
            Some(value) if value.eq_ignore_ascii_case("FALSE") => {
                Quota::Own(text(entry, HARD_LIMIT).and_then(kilobytes))
            }
            _ => Quota::Database,
        };
        Some((
            Record {
                dn,
                kind,
                mail: text(entry, MAIL).map(Box::from),
                proxies,
                display: text(entry, DISPLAY).map(Box::from),
                disabled: text(entry, ACCOUNT_CONTROL)
                    .and_then(|flags| flags.parse::<u64>().ok())
                    .is_some_and(|flags| flags & ACCOUNT_DISABLED != 0),
                database: text(entry, HOME_DATABASE).map(Box::from),
                quota,
                capacity: text(entry, CAPACITY).and_then(|capacity| capacity.parse().ok()),
                members,
                unreadable,
            },
            next,
        ))
    }

    pub(super) fn addresses(
        &self,
        losses: &mut Vec<Loss>,
    ) -> Option<(EmailAddress, SmallVec<[EmailAddress; 2]>)> {
        fn smtp(proxy: &str) -> Option<(bool, &str)> {
            let (prefix, address) = proxy.split_at_checked(SMTP.len())?;
            prefix
                .eq_ignore_ascii_case(SMTP)
                .then(|| (prefix.starts_with("SMTP"), address))
        }
        let mut primary = None;
        let mut aliases = SmallVec::<[EmailAddress; 2]>::new();
        for (is_primary, text) in self.proxies.iter().filter_map(|proxy| smtp(proxy)) {
            match EmailAddress::parse(text) {
                Ok(address) if is_primary && primary.is_none() => primary = Some(address),
                Ok(address) => {
                    if !aliases.contains(&address) {
                        aliases.push(address);
                    }
                }
                Err(_) => losses.push(Loss::directory(format_args!(
                    "the address {text} of {} in Active Directory is not a valid email address; it is not migrated",
                    self.dn
                ))),
            }
        }
        let primary = match primary {
            Some(primary) => primary,
            None => EmailAddress::parse(self.mail.as_deref()?).ok()?,
        };
        aliases.retain(|alias| *alias != primary);
        Some((primary, aliases))
    }

    fn effective_quota(&self, databases: &HashMap<Box<str>, u64>, key: &mut String) -> Option<u64> {
        match self.quota {
            Quota::Own(limit) => limit,
            Quota::Database => databases
                .get(lowered(self.database.as_deref()?, key))
                .copied(),
        }
    }
}

impl Listing {
    pub fn principals(&self, losses: &mut Vec<Loss>) -> (Vec<Principal>, Vec<Membership>) {
        let records = &self.records;
        let mut addresses: Vec<_> = records
            .iter()
            .map(|record| record.addresses(losses))
            .collect();
        let mut contacts = 0usize;
        let mut system = 0usize;
        let by_dn: HashMap<Box<str>, usize> = records
            .iter()
            .enumerate()
            .map(|(at, record)| (folded(&record.dn), at))
            .collect();
        let mut principals = Vec::with_capacity(records.len());
        let mut migrated = vec![None; records.len()];
        let mut groups = Vec::new();
        let mut key = String::new();
        for ((record, addresses), migrated) in records.iter().zip(&mut addresses).zip(&mut migrated)
        {
            if record.unreadable > 0 {
                losses.push(Loss::directory(format_args!(
                    "{} addresses or members of {} in Active Directory are not valid UTF-8 and are not read; add them on the target",
                    record.unreadable, record.dn
                )));
            }
            let kind = match record.kind {
                Kind::Contact => {
                    contacts += 1;
                    continue;
                }
                Kind::System => {
                    system += 1;
                    continue;
                }
                Kind::Other(code) => {
                    losses.push(Loss::directory(format_args!(
                        "{} has Exchange recipient type {code} (msExchRecipientTypeDetails), which is not migrated; create it on the target if it is needed",
                        addresses
                            .as_ref()
                            .map_or(&*record.dn, |(primary, _)| primary.as_str())
                    )));
                    continue;
                }
                Kind::Undecided | Kind::NotRecipient => {
                    losses.push(Loss::directory(format_args!(
                        "{} has an email address in Active Directory but no Exchange recipient type that vandelay can tell (msExchRecipientTypeDetails, or msExchRecipientDisplayType with a user, contact or group object class), so it is not migrated; create it on the target if it is needed",
                        addresses
                            .as_ref()
                            .map_or(&*record.dn, |(primary, _)| primary.as_str())
                    )));
                    continue;
                }
                Kind::PublicFolder => {
                    losses.push(Loss::directory(format_args!(
                        "mail-enabled public folder {} is not migrated, because public folders are not migrated; create the address on the target if mail to it is still needed",
                        addresses
                            .as_ref()
                            .map_or(&*record.dn, |(primary, _)| primary.as_str())
                    )));
                    continue;
                }
                Kind::Dynamic => {
                    losses.push(Loss::directory(format_args!(
                        "dynamic distribution group {} is not migrated, because a recipient filter computes its members; create it on the target",
                        addresses
                            .as_ref()
                            .map_or(&*record.dn, |(primary, _)| primary.as_str())
                    )));
                    continue;
                }
                Kind::User | Kind::Linked => PrincipalKind::User,
                Kind::Shared => PrincipalKind::Shared,
                Kind::Room | Kind::Equipment => PrincipalKind::Resource {
                    kind: if record.kind == Kind::Room {
                        ResourceKind::Room
                    } else {
                        ResourceKind::Equipment
                    },
                    capacity: record.capacity,
                    booking: None,
                },
                Kind::List => PrincipalKind::List {
                    recipients: Vec::new(),
                },
                Kind::Security => PrincipalKind::Group { has_mailbox: false },
            };
            let Some((primary, aliases)) = addresses.take() else {
                losses.push(Loss::directory(format_args!(
                    "{} has no SMTP address in Active Directory; it is not migrated",
                    record.dn
                )));
                continue;
            };
            let mailbox = !matches!(
                kind,
                PrincipalKind::List { .. } | PrincipalKind::Group { .. }
            );
            if !mailbox {
                groups.push((principals.len(), record));
            }
            *migrated = Some(principals.len());
            principals.push(Principal {
                login_forms: SmallVec::from_iter([Box::<str>::from(primary.as_str())]),
                display: record.display.clone(),
                aliases,
                quota: if mailbox {
                    record.effective_quota(&self.databases, &mut key)
                } else {
                    None
                },
                disabled: record.kind == Kind::User && record.disabled,
                ..Principal::new(kind, primary)
            });
        }
        if self.not_recipients > 0 {
            losses.push(Loss::directory(format_args!(
                "{} Active Directory objects have an email address but are not Exchange recipients (no msExchRecipientDisplayType); they are not migrated, and the lists that name them never delivered to them",
                self.not_recipients
            )));
        }
        if system > 0 {
            losses.push(Loss::directory(format_args!(
                "{system} Exchange system objects (arbitration, health, discovery and audit mailboxes, role groups and the like) are not migrated; Stalwart has no use for them, so nothing needs to be created in their place"
            )));
        }
        if contacts > 0 {
            losses.push(Loss::directory(format_args!(
                "{contacts} Exchange mail contacts and mail users are not created on the target; distribution lists still reach their addresses"
            )));
        }
        let mut memberships = Vec::new();
        for (at, record) in groups {
            let Some(group) = principals.get(at).map(|group| &group.address) else {
                continue;
            };
            let mut recipients = Vec::new();
            for member in &record.members {
                let found = by_dn
                    .get(lowered(member, &mut key))
                    .and_then(|&index| match *migrated.get(index)? {
                        Some(principal) => Some((principals.get(principal)?.address.clone(), true)),
                        None if matches!(
                            records.get(index)?.kind,
                            Kind::Undecided | Kind::NotRecipient
                        ) =>
                        {
                            None
                        }
                        None => Some((addresses.get(index)?.as_ref()?.0.clone(), false)),
                    });
                match (record.kind, found) {
                    (Kind::List, Some((address, _))) => recipients.push(address),
                    (Kind::Security, Some((address, true))) => memberships.push(Membership {
                        group: group.clone(),
                        member: address,
                    }),
                    _ => losses.push(Loss::directory(format_args!(
                        "member {member} of {group} is not a migrated recipient; add it on the target"
                    ))),
                }
            }
            if let Some(PrincipalKind::List { recipients: slot }) =
                principals.get_mut(at).map(|list| &mut list.kind)
            {
                *slot = recipients;
            }
        }
        (principals, memberships)
    }
}
