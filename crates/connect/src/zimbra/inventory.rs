/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt;

use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::wire::account::{Booking, ResourceKind};

use super::api::{Attrs, Entry, FALSE};
use crate::model::{Domain, Inventory, Loss, LossKind, Principal, PrincipalKind};

const NOT_MIGRATED: &str = "; not migrated";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    pub domains: Vec<Entry>,
    pub accounts: Vec<Entry>,
    pub resources: Vec<Entry>,
    pub lists: Vec<List>,
    pub mailboxes: Mailboxes,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct List {
    pub entry: Entry,
    pub dynamic: bool,
    pub members: Vec<Box<str>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Mailboxes {
    servers: Vec<Box<str>>,
    owners: Vec<(Box<str>, u64)>,
    duplicates: Vec<Box<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailboxState {
    Present { size: u64 },
    Absent,
    Unlisted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Imap,
    Closed,
    ImapOff,
    UserImapOff,
}

#[derive(Debug, Clone, Default)]
pub struct Directory {
    pub inventory: Inventory,
    pub mailboxes: Vec<(EmailAddress, MailboxState, Reach)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Open,
    Locked,
    Closed,
}

impl Mailboxes {
    pub fn new(mut servers: Vec<Box<str>>, mut owners: Vec<(Box<str>, u64)>) -> Mailboxes {
        servers.sort_unstable();
        servers.dedup();
        owners.sort_by(|a, b| a.0.cmp(&b.0));
        let mut duplicates = Vec::new();
        owners.dedup_by(|later, kept| {
            let duplicate = later.0 == kept.0;
            if duplicate && duplicates.last() != Some(&later.0) {
                duplicates.push(later.0.clone());
            }
            duplicate
        });
        Mailboxes {
            servers,
            owners,
            duplicates,
        }
    }

    pub fn state(&self, entry: &Entry) -> MailboxState {
        if entry.id.is_empty() {
            return MailboxState::Unlisted;
        }
        if let Ok(index) = self
            .owners
            .binary_search_by(|(id, _)| (**id).cmp(&*entry.id))
            && let Some((_, size)) = self.owners.get(index)
        {
            return MailboxState::Present { size: *size };
        }
        match (entry.attrs.mail_host.as_deref(), self.servers.as_slice()) {
            (Some(host), servers) if servers.binary_search_by(|s| (**s).cmp(host)).is_ok() => {
                MailboxState::Absent
            }
            (None, [_]) => MailboxState::Absent,
            _ => MailboxState::Unlisted,
        }
    }
}

impl Status {
    fn of(value: Option<&str>) -> Status {
        match value {
            None => Status::Open,
            Some(value) => hashify::map!(
                value.as_bytes(),
                Status,
                "active" => Status::Open,
                "lockout" => Status::Locked,
            )
            .copied()
            .unwrap_or(Status::Closed),
        }
    }
}

struct Builder {
    domains: Vec<Domain>,
    principals: Vec<Principal>,
    mailboxes: Vec<(EmailAddress, MailboxState, Reach)>,
    losses: Vec<Loss>,
}

impl Directory {
    pub fn mailbox(&self, address: &EmailAddress) -> Option<MailboxState> {
        self.reach(address).map(|(state, _)| state)
    }

    pub fn is_resource(&self, address: &EmailAddress) -> bool {
        Principal::find(&self.inventory.principals, address)
            .is_some_and(|principal| matches!(principal.kind, PrincipalKind::Resource { .. }))
    }

    pub fn reach(&self, address: &EmailAddress) -> Option<(MailboxState, Reach)> {
        self.mailboxes
            .binary_search_by(|(owner, ..)| owner.cmp(address))
            .ok()
            .and_then(|index| self.mailboxes.get(index))
            .map(|(_, state, reach)| (*state, *reach))
    }

    pub fn build(listing: &Listing) -> Directory {
        let mut builder = Builder {
            domains: Vec::with_capacity(listing.domains.len()),
            principals: Vec::with_capacity(
                listing.accounts.len() + listing.resources.len() + listing.lists.len(),
            ),
            mailboxes: Vec::with_capacity(listing.accounts.len() + listing.resources.len()),
            losses: Vec::new(),
        };
        builder.domains(&listing.domains);
        for entry in &listing.accounts {
            builder.account(entry, &listing.mailboxes, PrincipalKind::User);
        }
        for entry in &listing.resources {
            let kind = builder.resource_kind(entry);
            builder.account(entry, &listing.mailboxes, kind);
        }
        for list in &listing.lists {
            builder.list(list);
        }
        for id in &listing.mailboxes.duplicates {
            builder.lose(
                LossKind::Item,
                format_args!(
                    "Zimbra lists more than one mailbox for the account with id {id}; only the size of the first is reported"
                ),
            );
        }
        let Builder {
            domains,
            mut principals,
            mut mailboxes,
            mut losses,
        } = builder;
        principals.sort_by(|a, b| a.address.cmp(&b.address));
        principals.dedup_by(|later, kept| {
            let duplicate = later.address == kept.address;
            if duplicate {
                losses.push(Loss::directory(format_args!(
                    "Zimbra {} {} has the address of an account, resource or list listed before it{NOT_MIGRATED}",
                    kind_name(&later.kind),
                    later.address
                )));
            }
            duplicate
        });
        mailboxes.sort_by(|a, b| a.0.cmp(&b.0));
        mailboxes.dedup_by(|later, kept| later.0 == kept.0);
        Directory {
            inventory: Inventory {
                domains,
                principals,
                memberships: Vec::new(),
                losses,
            },
            mailboxes,
        }
    }
}

fn kind_name(kind: &PrincipalKind) -> &'static str {
    match kind {
        PrincipalKind::List { .. } => "list",
        PrincipalKind::Resource { .. } => "resource",
        _ => "account",
    }
}

impl Builder {
    fn lose(&mut self, kind: LossKind, detail: fmt::Arguments<'_>) {
        self.losses.push(Loss::new(kind, detail));
    }

    fn domains(&mut self, entries: &[Entry]) {
        let mut local: Vec<(&str, DomainName)> = Vec::with_capacity(entries.len());
        let mut aliases: Vec<(&Entry, DomainName)> = Vec::new();
        for entry in entries {
            let Ok(name) = DomainName::parse(&entry.name) else {
                self.lose(
                    LossKind::Directory,
                    format_args!(
                        "Zimbra domain {:?} is not a valid domain name{NOT_MIGRATED}",
                        entry.name
                    ),
                );
                continue;
            };
            if entry.attrs.domain_type.as_deref() == Some("alias") {
                aliases.push((entry, name));
                continue;
            }
            if let Some(forward) = &entry.attrs.catch_all_forward {
                self.lose(
                    LossKind::Directory,
                    format_args!(
                        "Zimbra domain {name} sends all of its mail to {forward} (zimbraMailCatchAllForwardingAddress){NOT_MIGRATED}"
                    ),
                );
            }
            local.push((&entry.id, name));
        }
        local.sort_unstable_by(|a, b| a.0.cmp(b.0));
        self.domains
            .extend(local.iter().map(|(_, name)| Domain::new(name.clone())));
        self.domains.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        for (entry, alias) in aliases {
            let by_id = entry.attrs.alias_target.as_deref().and_then(|id| {
                local
                    .binary_search_by(|(local_id, _)| (*local_id).cmp(id))
                    .ok()
                    .and_then(|index| local.get(index))
                    .map(|(_, name)| name.clone())
            });
            let target = by_id.or_else(|| {
                entry
                    .attrs
                    .catch_all_forward
                    .as_deref()
                    .and_then(|forward| forward.strip_prefix('@'))
                    .and_then(|domain| DomainName::parse(domain).ok())
            });
            match target.and_then(|target| self.domain_mut(&target)) {
                Some(domain) => domain.aliases.push(alias),
                None => self.lose(
                    LossKind::Directory,
                    format_args!(
                        "Zimbra alias domain {alias} names no local domain as its target{NOT_MIGRATED}"
                    ),
                ),
            }
        }
    }

    fn domain_mut(&mut self, name: &DomainName) -> Option<&mut Domain> {
        let index = self
            .domains
            .binary_search_by(|domain| domain.name.cmp(name))
            .ok()?;
        self.domains.get_mut(index)
    }

    fn address(&mut self, what: &str, name: &str) -> Option<EmailAddress> {
        match EmailAddress::parse(name) {
            Ok(address) => Some(address),
            Err(_) => {
                self.lose(
                    LossKind::Directory,
                    format_args!("Zimbra {what} {name:?} is not a valid address{NOT_MIGRATED}"),
                );
                None
            }
        }
    }

    fn add_aliases(&mut self, principal: &mut Principal, attrs: &Attrs) {
        for alias in &attrs.aliases {
            match EmailAddress::parse(alias) {
                Ok(alias) if alias == principal.address => {}
                Ok(alias) => principal.add_alias(alias),
                Err(_) => self.lose(
                    LossKind::Directory,
                    format_args!(
                        "Zimbra alias {alias:?} of {} is not a valid address{NOT_MIGRATED}",
                        principal.address
                    ),
                ),
            }
        }
    }

    fn catch_all(&mut self, owner: &EmailAddress, attrs: &Attrs) {
        for value in &attrs.catch_all {
            let domain = value
                .strip_prefix('@')
                .and_then(|domain| DomainName::parse(domain).ok());
            let Some(domain) = domain else {
                self.lose(
                    LossKind::Directory,
                    format_args!(
                        "Zimbra catch-all {value:?} on {owner} is not an @domain address{NOT_MIGRATED}"
                    ),
                );
                continue;
            };
            let Some(entry) = self.domain_mut(&domain) else {
                self.lose(
                    LossKind::Directory,
                    format_args!(
                        "Zimbra catch-all {value} on {owner} is not for a local domain{NOT_MIGRATED}"
                    ),
                );
                continue;
            };
            match &entry.catch_all {
                None => entry.catch_all = Some(owner.clone()),
                Some(existing) if existing == owner => {}
                Some(existing) => {
                    let existing = existing.clone();
                    self.lose(
                        LossKind::Directory,
                        format_args!(
                            "Zimbra catch-all {value} is on both {existing} and {owner}; only {existing} is migrated"
                        ),
                    );
                }
            }
        }
    }

    fn resource_kind(&mut self, entry: &Entry) -> PrincipalKind {
        let attrs = &entry.attrs;
        let kind = match attrs.resource_type.as_deref() {
            Some("Location") => ResourceKind::Room,
            _ => ResourceKind::Equipment,
        };
        let booking = if Attrs::is(attrs.auto_accept.as_deref()) {
            Booking::Automatic {
                allow_conflicts: !Attrs::is(attrs.decline_busy.as_deref()),
                allow_recurring: !Attrs::is(attrs.decline_recurring.as_deref()),
                allow_external: true,
                booking_window: None,
                max_duration: None,
            }
        } else {
            Booking::Manual
        };
        PrincipalKind::Resource {
            kind,
            capacity: attrs
                .capacity
                .as_deref()
                .and_then(|value| value.parse().ok()),
            booking: Some(booking),
        }
    }

    fn account(&mut self, entry: &Entry, mailboxes: &Mailboxes, kind: PrincipalKind) {
        let attrs = &entry.attrs;
        if Attrs::is(attrs.system_account.as_deref())
            || Attrs::is(attrs.system_resource.as_deref())
            || Attrs::is(attrs.external.as_deref())
        {
            return;
        }
        let Some(address) = self.address("account", &entry.name) else {
            return;
        };
        let state = mailboxes.state(entry);
        let (size, items) = match state {
            MailboxState::Present { size } => (Some(size), None),
            MailboxState::Absent => (Some(0), Some(0)),
            MailboxState::Unlisted if entry.id.is_empty() => {
                self.lose(
                    LossKind::Item,
                    format_args!(
                        "Zimbra lists {address} without an id; whether it has a mailbox is unknown, so its mail, calendars and contacts are not read"
                    ),
                );
                (None, None)
            }
            MailboxState::Unlisted => {
                self.lose(
                    LossKind::Item,
                    format_args!(
                        "{address} is homed on {}, which Zimbra does not list as a mailbox server; whether it has a mailbox is unknown, so its mail, calendars and contacts are not read",
                        attrs.mail_host.as_deref().unwrap_or("no mail server")
                    ),
                );
                (None, None)
            }
        };
        self.catch_all(&address, attrs);
        let status = Status::of(attrs.status.as_deref());
        let reach = if status != Status::Open {
            Reach::Closed
        } else if attrs.imap_enabled.as_deref() == Some(FALSE) {
            Reach::ImapOff
        } else if attrs.pref_imap_enabled.as_deref() == Some(FALSE) {
            Reach::UserImapOff
        } else {
            Reach::Imap
        };
        self.mailboxes.push((address.clone(), state, reach));
        let mut principal = Principal {
            display: attrs.display.clone(),
            size,
            items,
            quota: attrs
                .quota
                .as_deref()
                .and_then(|quota| quota.parse::<u64>().ok())
                .filter(|quota| *quota > 0),
            disabled: status == Status::Closed,
            ..Principal::new(kind, address)
        };
        self.add_aliases(&mut principal, attrs);
        self.principals.push(principal);
    }

    fn list(&mut self, list: &List) {
        let entry = &list.entry;
        let Some(address) = self.address("distribution list", &entry.name) else {
            return;
        };
        let mut recipients = Vec::with_capacity(list.members.len());
        for member in &list.members {
            match EmailAddress::parse(member) {
                Ok(member) => recipients.push(member),
                Err(_) => self.lose(
                    LossKind::Directory,
                    format_args!(
                        "member {member:?} of the Zimbra list {address} is not a valid address{NOT_MIGRATED}"
                    ),
                ),
            }
        }
        if list.dynamic {
            self.lose(
                LossKind::Directory,
                format_args!(
                    "{address} is a Zimbra dynamic group; it is migrated as a list of its {} current members, which no longer follows the group's rule",
                    recipients.len()
                ),
            );
        }
        self.catch_all(&address, &entry.attrs);
        let mut principal = Principal {
            display: entry.attrs.display.clone(),
            disabled: entry.attrs.mail_status.as_deref() == Some("disabled"),
            ..Principal::new(PrincipalKind::List { recipients }, address)
        };
        self.add_aliases(&mut principal, &entry.attrs);
        self.principals.push(principal);
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/inventory/tests.rs"]
mod tests;
