/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};

use smallvec::smallvec;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::wire::account::{Booking, ResourceKind};

use super::api::{
    AliasDomainRow, AliasRow, BccRow, DomainRow, GroupRow, Int, MailboxRow, RecipientMapRow,
    ResourceRow,
};
use super::login::RefusedLogin;
use super::store::Passwords;
use crate::dovecot::{OpendkimError, opendkim};
use crate::model::{
    Domain, Inventory, Loss, LossKind, Membership, PasswordSource, Principal, PrincipalKind,
};

const LOCAL_AUTH: &str = "mailcow";
const LOGIN_ALLOWED: i64 = 1;
const UNLIMITED_BOOKINGS: i64 = -1;
const ALWAYS_FREE: i64 = 0;
const SINGLE_BOOKING: i64 = 1;
const NOT_MIGRATED: &str = "; not migrated";
const FORWARD_LOSS: &str =
    "mailcow mailbox forwarding is not migrated; recreate it as a redirect rule:";
const KEPT_COPY: &str = "; the source also delivered a local copy";
const NO_COPY: &str = "; the source kept no local copy";

#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub domains: Vec<DomainRow>,
    pub alias_domains: Vec<AliasDomainRow>,
    pub mailboxes: Vec<MailboxRow>,
    pub aliases: Vec<AliasRow>,
    pub resources: Vec<ResourceRow>,
    pub groups: Vec<GroupRow>,
    pub bcc_maps: Vec<BccRow>,
    pub recipient_maps: Vec<RecipientMapRow>,
    pub dkim: Vec<DomainKey>,
}

const HIDDEN_KEY: &str = "the mailcow API hides private keys (`SHOW_DKIM_PRIV_KEYS` off) and no host access is configured";
const HOST_FIX: &str = "configure host access to carry the key";
const ABSENT_KEY: &str =
    "the mailcow API names the selector but mailcow's Redis holds no private key for it";
const ABSENT_FIX: &str = "set up the key again in mailcow's DKIM settings and discover again";
const UNDECODABLE_KEY: &str = "the mailcow API returns a private key that is not valid base64";
const UNUSABLE_KEY: &str = "mailcow holds a private key for it that is not a usable PEM key";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DomainKey {
    pub domain: DomainName,
    pub selector: Box<str>,
    pub reach: KeyReach,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyReach {
    Readable,
    Hidden,
    Absent,
    Undecodable,
    Unusable(OpendkimError),
}

impl KeyReach {
    pub fn of(pem: &[u8]) -> KeyReach {
        match opendkim::private_key(pem) {
            Ok(_) => KeyReach::Readable,
            Err(error) => KeyReach::Unusable(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCopy {
    Kept,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub targets: Vec<Box<str>>,
    pub copy: LocalCopy,
}

struct Builder<'a> {
    domains: Vec<Domain>,
    inactive: Vec<DomainName>,
    dropped: Vec<EmailAddress>,
    alias_domains: Vec<DomainName>,
    principals: Vec<Principal>,
    lists: Vec<Principal>,
    memberships: Vec<Membership>,
    losses: Vec<Loss>,
    passwords: Option<&'a Passwords>,
}

impl Listing {
    pub fn inventory(&self, passwords: Option<&Passwords>) -> Inventory {
        let mut builder = Builder {
            domains: Vec::with_capacity(self.domains.len()),
            inactive: Vec::new(),
            dropped: Vec::new(),
            alias_domains: Vec::with_capacity(self.alias_domains.len()),
            principals: Vec::with_capacity(
                self.mailboxes.len() + self.resources.len() + self.groups.len(),
            ),
            lists: Vec::new(),
            memberships: Vec::new(),
            losses: Vec::new(),
            passwords,
        };
        builder.domains(&self.domains);
        builder.domain_keys(&self.dkim);
        builder.alias_domains(&self.alias_domains);
        for mailbox in &self.mailboxes {
            builder.mailbox(mailbox);
        }
        for resource in &self.resources {
            builder.resource(resource);
        }
        for group in &self.groups {
            builder.group(group);
        }
        builder.dedup_principals();
        builder.dropped.sort_unstable();
        for alias in &self.aliases {
            builder.alias(alias);
        }
        for map in &self.bcc_maps {
            builder.lose(format_args!(
                "mailcow BCC map {} ({} {} to {}{}){NOT_MIGRATED}",
                map.id.0,
                map.direction,
                map.local_dest,
                map.bcc_dest,
                inactive(map.active),
            ));
        }
        for map in &self.recipient_maps {
            builder.lose(format_args!(
                "mailcow recipient map {} ({} to {}{}){NOT_MIGRATED}",
                map.id.0,
                map.recipient_map_old,
                map.recipient_map_new,
                inactive(map.active),
            ));
        }
        let Builder {
            domains,
            mut principals,
            mut lists,
            memberships,
            losses,
            ..
        } = builder;
        principals.append(&mut lists);
        Inventory {
            domains,
            principals,
            memberships,
            losses,
        }
    }
}

impl Forward {
    pub fn of(alias: &AliasRow, address: &EmailAddress) -> Option<Forward> {
        if !alias.active.is_set()
            || alias.group_id.is_some()
            || EmailAddress::parse(&alias.address).ok().as_ref() != Some(address)
        {
            return None;
        }
        let mut copy = LocalCopy::None;
        let mut targets = Vec::new();
        for target in targets_of(&alias.goto) {
            if EmailAddress::parse(target).ok().as_ref() == Some(address) {
                copy = LocalCopy::Kept;
            } else {
                targets.push(target.into());
            }
        }
        (!targets.is_empty()).then_some(Forward { targets, copy })
    }

    pub fn loss(&self) -> Loss {
        let mut detail = String::from(FORWARD_LOSS);
        for target in &self.targets {
            let _ = write!(detail, " {target}");
        }
        detail.push_str(match self.copy {
            LocalCopy::Kept => KEPT_COPY,
            LocalCopy::None => NO_COPY,
        });
        Loss {
            kind: LossKind::Rule,
            detail: detail.into(),
        }
    }
}

impl Builder<'_> {
    fn lose(&mut self, detail: fmt::Arguments<'_>) {
        self.losses.push(Loss::directory(detail));
    }

    fn domains(&mut self, rows: &[DomainRow]) {
        for row in rows {
            let Ok(name) = DomainName::parse(&row.domain_name) else {
                self.lose(format_args!(
                    "mailcow domain {:?} is not a valid domain name{NOT_MIGRATED}",
                    row.domain_name
                ));
                continue;
            };
            if row.backupmx.is_set() {
                self.lose(format_args!(
                    "mailcow domain {name} is a backup MX relay domain without mailboxes{NOT_MIGRATED}"
                ));
                continue;
            }
            if !row.active.is_set() {
                self.lose(format_args!(
                    "mailcow domain {name} is inactive; its mailboxes are migrated disabled, and its aliases, lists, groups, resources and catch-all are not migrated"
                ));
                self.inactive.push(name.clone());
            }
            self.domains.push(Domain::new(name));
        }
        self.domains.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        self.inactive.sort_unstable();
    }

    fn domain_keys(&mut self, keys: &[DomainKey]) {
        for key in keys {
            let Some(index) = self.domain_index(&key.domain) else {
                continue;
            };
            match &key.reach {
                KeyReach::Readable => {
                    if let Some(domain) = self.domains.get_mut(index) {
                        domain.dkim_selectors.push(key.selector.clone());
                    }
                }
                KeyReach::Hidden => self.losses.push(Loss::dkim_uncarried(
                    &key.domain,
                    &key.selector,
                    format_args!("{HIDDEN_KEY}"),
                    HOST_FIX,
                )),
                KeyReach::Absent => self.losses.push(Loss::dkim_uncarried(
                    &key.domain,
                    &key.selector,
                    format_args!("{ABSENT_KEY}"),
                    ABSENT_FIX,
                )),
                KeyReach::Undecodable => self.losses.push(Loss::dkim_uncarried(
                    &key.domain,
                    &key.selector,
                    format_args!("{UNDECODABLE_KEY}"),
                    ABSENT_FIX,
                )),
                KeyReach::Unusable(error) => self.losses.push(Loss::dkim_uncarried(
                    &key.domain,
                    &key.selector,
                    format_args!("{UNUSABLE_KEY} ({error})"),
                    ABSENT_FIX,
                )),
            }
        }
    }

    fn alias_domains(&mut self, rows: &[AliasDomainRow]) {
        for row in rows {
            let (Ok(alias), Ok(target)) = (
                DomainName::parse(&row.alias_domain),
                DomainName::parse(&row.target_domain),
            ) else {
                self.lose(format_args!(
                    "mailcow alias domain {:?} for {:?} is not a valid domain name{NOT_MIGRATED}",
                    row.alias_domain, row.target_domain
                ));
                continue;
            };
            if !row.active.is_set() || self.is_inactive(&target) {
                self.lose(format_args!(
                    "mailcow alias domain {alias} of {target} is inactive{NOT_MIGRATED}"
                ));
                continue;
            }
            let Some(index) = self.domain_index(&target) else {
                self.lose(format_args!(
                    "mailcow alias domain {alias} points at {target}, which is not a migrated domain{NOT_MIGRATED}"
                ));
                continue;
            };
            if let Some(domain) = self.domains.get_mut(index) {
                domain.aliases.push(alias.clone());
            }
            self.alias_domains.push(alias);
        }
        self.alias_domains.sort_unstable();
    }

    fn domain_index(&self, name: &DomainName) -> Option<usize> {
        self.domains
            .binary_search_by(|domain| domain.name.cmp(name))
            .ok()
    }

    fn is_alias_domain(&self, name: &DomainName) -> bool {
        self.alias_domains.binary_search(name).is_ok()
    }

    fn is_inactive(&self, name: &DomainName) -> bool {
        self.inactive.binary_search(name).is_ok()
    }

    fn hosted(&mut self, object: &str, address: &str) -> Option<EmailAddress> {
        let Ok(parsed) = EmailAddress::parse(address) else {
            self.lose(format_args!(
                "mailcow {object} {address:?} is not a valid address{NOT_MIGRATED}"
            ));
            return None;
        };
        if self.domain_index(parsed.domain()).is_none() {
            self.lose(format_args!(
                "mailcow {object} {parsed} is in {}, which is not a migrated domain{NOT_MIGRATED}",
                parsed.domain()
            ));
            return None;
        }
        Some(parsed)
    }

    fn mailbox(&mut self, row: &MailboxRow) {
        let Some(address) = self.hosted("mailbox", &row.username) else {
            return;
        };
        let shared = row.attributes.shared.is_set();
        let disabled =
            !shared && (row.active.0 != LOGIN_ALLOWED || self.is_inactive(address.domain()));
        if let Some(refused) = RefusedLogin::of(&address) {
            self.lose(format_args!("{refused}"));
        } else if row.active.refuses_login() {
            self.lose(format_args!(
                "mailcow mailbox {address} is inactive: mailcow refuses every login to it, the master user included, so its mail and Sieve scripts are not copied while it is inactive; enable it, or set it to login disallowed (active 2), and run again to copy them"
            ));
        } else if !shared && row.active.disallows_login() {
            self.lose(format_args!(
                "mailcow mailbox {address} is set to login disallowed (active 2): its mail is copied through the master user, and its Stalwart account is created with login disabled, as on the source; enable the login on Stalwart when the user should sign in"
            ));
        }
        if !row.sender_acl.is_empty() {
            let mut detail = String::with_capacity(64);
            let _ = write!(detail, "mailcow mailbox {address} may send as");
            for sender in &row.sender_acl {
                let _ = write!(detail, " {sender}");
            }
            detail.push_str("; sender permissions are not migrated");
            self.losses.push(Loss {
                kind: LossKind::Directory,
                detail: detail.into(),
            });
        }
        let password = match row.authsource.as_deref() {
            None | Some("" | LOCAL_AUTH) => PasswordSource::Hash {
                scheme: self
                    .passwords
                    .and_then(|passwords| passwords.scheme(&address)),
            },
            Some(_) => PasswordSource::Delegated,
        };
        let kind = if shared {
            PrincipalKind::Shared
        } else {
            PrincipalKind::User
        };
        self.principals.push(Principal {
            login_forms: smallvec![address.as_str().into()],
            display: display(row.name.as_deref()),
            size: u64::try_from(row.quota_used.0).ok(),
            items: u64::try_from(row.messages.0).ok(),
            quota: row.quota.bytes(),
            disabled,
            password,
            ..Principal::new(kind, address)
        });
    }

    fn resource(&mut self, row: &ResourceRow) {
        let Some(address) = self.hosted("resource", &row.name) else {
            return;
        };
        if !row.active.is_set() || self.is_inactive(address.domain()) {
            self.lose(format_args!(
                "mailcow resource {address} is inactive{NOT_MIGRATED}"
            ));
            self.dropped.push(address);
            return;
        }
        let kind = match hashify::map!(
            row.kind.as_bytes(),
            ResourceKind,
            "location" => ResourceKind::Room,
            "thing" => ResourceKind::Equipment,
        ) {
            Some(kind) => *kind,
            None => {
                self.lose(format_args!(
                    "mailcow resource {address} has kind {:?}, which Stalwart does not have; migrated as equipment",
                    row.kind
                ));
                ResourceKind::Equipment
            }
        };
        let allow_conflicts = match row.multiple_bookings.0 {
            UNLIMITED_BOOKINGS | ALWAYS_FREE => true,
            SINGLE_BOOKING => false,
            limit => {
                self.lose(format_args!(
                    "mailcow resource {address} accepts at most {limit} overlapping bookings; migrated as accepting conflicts"
                ));
                true
            }
        };
        let kind = PrincipalKind::Resource {
            kind,
            capacity: None,
            booking: Some(Booking::Automatic {
                allow_conflicts,
                allow_recurring: true,
                allow_external: true,
                booking_window: None,
                max_duration: None,
            }),
        };
        self.principals.push(Principal {
            display: display(row.description.as_deref()),
            ..Principal::new(kind, address)
        });
    }

    fn group(&mut self, row: &GroupRow) {
        let Some(address) = row.address.as_deref().filter(|address| !address.is_empty()) else {
            self.lose(format_args!(
                "mailcow mailbox group {} ({}) has no address{NOT_MIGRATED}",
                row.id.0, row.name
            ));
            return;
        };
        let Some(address) = self.hosted("mailbox group", address) else {
            return;
        };
        if !row.active.is_set() || self.is_inactive(address.domain()) {
            self.lose(format_args!(
                "mailcow mailbox group {address} is inactive{NOT_MIGRATED}"
            ));
            self.dropped.push(address);
            return;
        }
        for sender in &row.send_as {
            self.lose(format_args!(
                "mailcow mailbox group {address} lets its members send as {sender}; sender permissions are not migrated"
            ));
        }
        for grant in &row.imap_grants {
            self.lose(format_args!(
                "mailcow mailbox group {address} gives its members IMAP rights {:?} on the mailbox {}; folder sharing is not migrated",
                grant.rights, grant.owner
            ));
        }
        for grant in &row.sogo_grants {
            self.lose(format_args!(
                "mailcow mailbox group {address} gives its members SOGo {} access to the {} {:?} of {}; folder sharing is not migrated",
                grant.access, grant.folder_type, grant.folder, grant.owner
            ));
        }
        for member in &row.members {
            match EmailAddress::parse(&member.username) {
                Ok(member) => self.memberships.push(Membership {
                    group: address.clone(),
                    member,
                }),
                Err(_) => self.lose(format_args!(
                    "mailcow mailbox group {address} member {:?} is not a valid address{NOT_MIGRATED}",
                    member.username
                )),
            }
        }
        self.principals.push(Principal {
            display: display(Some(&row.name)),
            ..Principal::new(PrincipalKind::Group { has_mailbox: false }, address)
        });
    }

    fn dedup_principals(&mut self) {
        self.principals.sort_by(|a, b| a.address.cmp(&b.address));
        let losses = &mut self.losses;
        self.principals.dedup_by(|later, kept| {
            let duplicate = later.address == kept.address;
            if duplicate {
                losses.push(Loss::directory(format_args!(
                    "mailcow {} {} has the address of a mailbox, resource or group listed before it{NOT_MIGRATED}",
                    object_name(&later.kind),
                    later.address
                )));
            }
            duplicate
        });
    }

    fn alias(&mut self, row: &AliasRow) {
        if row.group_id.is_some() {
            return;
        }
        if !row.active.is_set() {
            self.lose(format_args!(
                "mailcow alias {} ({} to {}) is inactive{NOT_MIGRATED}",
                row.id.0, row.address, row.goto
            ));
            return;
        }
        let mut targets = Vec::new();
        let mut specials = 0usize;
        for target in targets_of(&row.goto) {
            if is_special(target) {
                specials += 1;
                continue;
            }
            let Ok(target) = EmailAddress::parse(target) else {
                self.lose(format_args!(
                    "mailcow alias {} has the target {target:?}, which is not a valid address{NOT_MIGRATED}",
                    row.address
                ));
                return;
            };
            targets.push(target);
        }
        if targets.is_empty() {
            self.lose(format_args!(
                "mailcow alias {} delivers only to {}{NOT_MIGRATED}",
                row.address, row.goto
            ));
            return;
        }
        if specials > 0 {
            self.lose(format_args!(
                "mailcow alias {} also delivers to the mailcow special targets in {}; those targets are dropped",
                row.address, row.goto
            ));
        }
        if let Some(domain) = row.address.strip_prefix('@') {
            self.catch_all(domain, targets);
            return;
        }
        let Ok(address) = EmailAddress::parse(&row.address) else {
            self.lose(format_args!(
                "mailcow alias {:?} is not a valid address{NOT_MIGRATED}",
                row.address
            ));
            return;
        };
        if self.is_inactive(address.domain()) {
            self.lose(format_args!(
                "mailcow alias {} ({address} to {}) is in an inactive domain{NOT_MIGRATED}",
                row.id.0, row.goto
            ));
            return;
        }
        if let Some(principal) = Principal::find(&self.principals, &address) {
            if !matches!(principal.kind, PrincipalKind::User | PrincipalKind::Shared) {
                let object = object_name(&principal.kind);
                self.lose(format_args!(
                    "mailcow alias {} redirects the {object} {address} to {}{NOT_MIGRATED}",
                    row.id.0, row.goto
                ));
            }
            return;
        }
        let domain = address.domain();
        if self.domain_index(domain).is_none() && !self.is_alias_domain(domain) {
            self.lose(format_args!(
                "mailcow alias {address} is in {domain}, which is not a migrated domain{NOT_MIGRATED}"
            ));
            return;
        }
        if let [target] = targets.as_slice()
            && self.dropped.binary_search(target).is_ok()
        {
            self.lose(format_args!(
                "mailcow alias {address} delivers only to the inactive {target}{NOT_MIGRATED}"
            ));
            return;
        }
        if let [target] = targets.as_slice()
            && let Some(index) = Principal::position(&self.principals, target)
            && let Some(principal) = self.principals.get_mut(index)
        {
            principal.add_alias(address);
            return;
        }
        self.lists.push(Principal::new(
            PrincipalKind::List {
                recipients: targets,
            },
            address,
        ));
    }

    fn catch_all(&mut self, domain: &str, targets: Vec<EmailAddress>) {
        let Ok(name) = DomainName::parse(domain) else {
            self.lose(format_args!(
                "mailcow catch-all @{domain} is not in a valid domain{NOT_MIGRATED}"
            ));
            return;
        };
        let Some(index) = self.domain_index(&name) else {
            self.lose(format_args!(
                "mailcow catch-all @{name} is not on a migrated primary domain{NOT_MIGRATED}"
            ));
            return;
        };
        if self.is_inactive(&name) {
            self.lose(format_args!(
                "mailcow catch-all @{name} is on an inactive domain{NOT_MIGRATED}"
            ));
            return;
        }
        let Some(domain) = self.domains.get_mut(index) else {
            return;
        };
        match <[EmailAddress; 1]>::try_from(targets) {
            Ok([target]) if domain.catch_all.is_none() => domain.catch_all = Some(target),
            Ok(_) => self.lose(format_args!(
                "mailcow catch-all @{name} is listed twice{NOT_MIGRATED}"
            )),
            Err(targets) => self.lose(format_args!(
                "mailcow catch-all @{name} has {} targets; Stalwart takes one{NOT_MIGRATED}",
                targets.len()
            )),
        }
    }
}

pub fn targets_of(goto: &str) -> impl Iterator<Item = &str> {
    goto.split(',')
        .map(str::trim)
        .filter(|target| !target.is_empty())
}

fn is_special(target: &str) -> bool {
    hashify::set!(
        target.as_bytes(),
        "null@localhost",
        "spam@localhost",
        "ham@localhost",
    )
}

fn object_name(kind: &PrincipalKind) -> &'static str {
    match kind {
        PrincipalKind::Resource { .. } => "resource",
        PrincipalKind::Group { .. } => "mailbox group",
        _ => "mailbox",
    }
}

fn display(name: Option<&str>) -> Option<Box<str>> {
    name.map(str::trim)
        .filter(|name| !name.is_empty())
        .map(Box::from)
}

fn inactive(active: Int) -> &'static str {
    if active.is_set() { "" } else { ", inactive" }
}
