/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};
use std::iter;
use std::mem;
use std::path::Path;

use smallvec::SmallVec;
use vandelay_engine::import::Keyed;
use vandelay_engine::logging::Logger;
use vandelay_engine::rules::{self, ForwardCopy, MailRuleRow, RuleCaps};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use super::opendkim::{KeySource, KeyTable, OpendkimError};
use super::passwd::User;
use super::postfix::{AliasKey, Origin, Postfix, Recipient};
use crate::host::Absence;
use crate::model::{Domain, Inventory, Loss, LossKind, Principal, PrincipalKind};

const FORWARD_LOSS: &str =
    "Postfix virtual_alias_maps forwarding is not migrated; recreate it as a redirect rule:";
const FORWARDING_ORIGIN: &str = "forward";
const FORWARDING_LOSS: &str = "mail forwarding to";
const KEPT_COPY: &str = "; the source also delivered a local copy";
const NO_COPY: &str = "; the source kept no local copy";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCopy {
    Kept,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub address: EmailAddress,
    pub targets: Vec<EmailAddress>,
    pub copy: LocalCopy,
}

#[derive(Debug, Clone, Default)]
pub struct Directory {
    pub inventory: Inventory,
    pub forwards: Vec<Forward>,
}

impl Forward {
    pub fn of<'f>(forwards: &'f [Forward], address: &EmailAddress) -> &'f [Forward] {
        let start = forwards.partition_point(|forward| forward.address < *address);
        let rest = forwards.get(start..).unwrap_or_default();
        let len = rest.partition_point(|forward| forward.address == *address);
        rest.get(..len).unwrap_or_default()
    }

    pub fn loss(&self) -> Loss {
        let mut detail = String::from(FORWARD_LOSS);
        for target in &self.targets {
            let _ = write!(detail, " {}", target.as_str());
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

    pub fn rules(&self, name: &str, losses: &mut Vec<Loss>) -> Vec<Keyed<MailRuleRow>> {
        let targets: SmallVec<[&str; 2]> = self.targets.iter().map(EmailAddress::as_str).collect();
        let converted = rules::forwarding(
            FORWARDING_ORIGIN,
            name,
            &targets,
            self.copy.into(),
            RuleCaps::UNCAPPED,
        );
        for lost in &converted.losses {
            losses.push(Loss::forwarding(
                LossKind::Setting,
                FORWARDING_LOSS,
                &targets,
                lost,
            ));
        }
        converted.rules
    }
}

impl From<LocalCopy> for ForwardCopy {
    fn from(copy: LocalCopy) -> ForwardCopy {
        match copy {
            LocalCopy::Kept => ForwardCopy::Keep,
            LocalCopy::None => ForwardCopy::None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsedSizes(Vec<(EmailAddress, u64)>);

impl UsedSizes {
    pub fn new(mut sizes: Vec<(EmailAddress, u64)>) -> UsedSizes {
        sizes.sort_by(|a, b| a.0.cmp(&b.0));
        sizes.dedup_by(|later, first| later.0 == first.0);
        sizes.retain(|(_, bytes)| *bytes > 0);
        UsedSizes(sizes)
    }

    pub fn fill(&self, principals: &mut [Principal]) {
        if self.0.is_empty() {
            return;
        }
        for principal in principals
            .iter_mut()
            .filter(|principal| principal.kind == PrincipalKind::User)
        {
            if let Ok(index) = self
                .0
                .binary_search_by(|(address, _)| address.cmp(&principal.address))
            {
                principal.size = self.0.get(index).map(|(_, bytes)| *bytes);
            }
        }
    }
}

const KEEP_OR_GENERATE: &str = "with `provisioning.dkim` on import, Stalwart generates a new key";
const PUBLISH: &str = "its DNS records must be published before mail is sent from Stalwart";
const INLINE_FIX: &str = "move the key into a file the KeyTable names";
const UNREADABLE_FIX: &str = "an account-scope project carries no DKIM key and generates none, so this matters only in a server-scope project; there, to keep the current key and its DNS record, give the host access user read access to that file (for example with setfacl) and discover again, otherwise replace the DKIM record in DNS with the public key of the new key";

const MISSING_FIX: &str = "an account-scope project carries no DKIM key and generates none, so this matters only in a server-scope project; there, to keep the current key and its DNS record, restore that file (for example from a backup) and discover again, otherwise replace the DKIM record in DNS with the public key of the new key";
const UNUSABLE_FIX: &str = "an account-scope project carries no DKIM key and generates none, so this matters only in a server-scope project; there, to keep the current key and its DNS record, put the PEM private key the server signs with back into that file and discover again, otherwise replace the DKIM record in DNS with the public key of the new key";

impl Loss {
    pub(crate) fn dkim_absent(
        domain: &DomainName,
        selector: &str,
        path: &Path,
        absence: Absence,
    ) -> Loss {
        let path = path.display();
        match absence {
            Absence::Missing => Loss::dkim_uncarried(
                domain,
                selector,
                format_args!("the key file {path} does not exist"),
                MISSING_FIX,
            ),
            Absence::Unreadable => Loss::dkim_uncarried(
                domain,
                selector,
                format_args!("the host access user cannot read {path}"),
                UNREADABLE_FIX,
            ),
        }
    }

    pub(crate) fn dkim_unusable(
        domain: &DomainName,
        selector: &str,
        path: &Path,
        error: &OpendkimError,
    ) -> Loss {
        Loss::dkim_uncarried(
            domain,
            selector,
            format_args!(
                "the key file {} is not a usable private key ({error})",
                path.display()
            ),
            UNUSABLE_FIX,
        )
    }

    pub(crate) fn dkim_uncarried(
        domain: &DomainName,
        selector: &str,
        reason: fmt::Arguments<'_>,
        fix: &str,
    ) -> Loss {
        Loss::directory(format_args!(
            "{domain}: DKIM key {selector} is not carried ({reason}); {KEEP_OR_GENERATE} for {domain} and {PUBLISH}; {fix}, or set `{domain}=generate` (or `skip`) in `provisioning.dkim`"
        ))
    }

    pub(crate) fn dkim_unread(domain: &DomainName, reason: fmt::Arguments<'_>, fix: &str) -> Loss {
        Loss::directory(format_args!(
            "{domain}: its DKIM key is not carried ({reason}); {KEEP_OR_GENERATE} for {domain} and {PUBLISH}; {fix}, or set `{domain}=generate` (or `skip`) in `provisioning.dkim`"
        ))
    }

    pub(crate) fn dkim_table(table: &Path, reason: fmt::Arguments<'_>, fix: &str) -> Loss {
        Loss::directory(format_args!(
            "{}: DKIM keys are not carried ({reason}); {KEEP_OR_GENERATE} for every domain it signs and {PUBLISH}; {fix}, or set `<domain>=generate` (or `skip`) in `provisioning.dkim` for each signing domain",
            table.display()
        ))
    }
}

impl Absence {
    pub(crate) fn warn_dkim(self, logger: &Logger, domain: &DomainName, path: &Path) {
        let path = path.display();
        match self {
            Absence::Missing => logger.warn(format_args!(
                "{domain}: the DKIM key file {path} does not exist; Stalwart generates a new key, so publish its public key in DNS before mail is sent from Stalwart"
            )),
            Absence::Unreadable => logger.warn(format_args!(
                "{domain}: the host access user cannot read the DKIM key file {path}; Stalwart generates a new key, so publish its public key in DNS before mail is sent from Stalwart"
            )),
        }
    }
}

pub struct Keys<'k> {
    pub path: &'k Path,
    pub table: &'k KeyTable,
}

impl Keys<'_> {
    pub fn inline_losses(&self, losses: &mut Vec<Loss>) {
        for entry in self
            .table
            .signers()
            .filter(|entry| matches!(entry.key, KeySource::Inline))
        {
            losses.push(Loss::dkim_uncarried(
                &entry.domain,
                &entry.selector,
                format_args!(
                    "{}:{}: the key is inline in the KeyTable, which is not read",
                    self.path.display(),
                    entry.line
                ),
                INLINE_FIX,
            ));
        }
    }
}

struct Builder<'a> {
    users: &'a [User],
    postfix: &'a Postfix,
    principals: Vec<Principal>,
    lists: Vec<(EmailAddress, Vec<EmailAddress>)>,
    forwards: Vec<Forward>,
    losses: Vec<Loss>,
}

impl Directory {
    pub fn build(users: &[User], postfix: Option<Postfix>, keys: Option<Keys<'_>>) -> Directory {
        let mut postfix = postfix.unwrap_or_default();
        let mut builder = Builder {
            users,
            losses: mem::take(&mut postfix.losses),
            postfix: &postfix,
            principals: users.iter().map(User::principal).collect(),
            lists: Vec::new(),
            forwards: Vec::new(),
        };
        let mut domain_aliases: Vec<(DomainName, DomainName)> = Vec::new();
        let mut catch_alls: Vec<(DomainName, EmailAddress)> = Vec::new();
        let postfix = builder.postfix;
        let known = postfix.known_domains(users);
        let mut explicit: Vec<&str> = postfix
            .aliases
            .iter()
            .filter_map(|alias| match &alias.key {
                AliasKey::Address(key) => Some(key.as_str()),
                AliasKey::Domain(_) | AliasKey::Bare(_) => None,
            })
            .collect();
        explicit.sort_unstable();
        for alias in &postfix.aliases {
            let foreign = match &alias.key {
                AliasKey::Address(key) => Some(key.domain()),
                AliasKey::Domain(domain) => Some(domain),
                AliasKey::Bare(_) => None,
            }
            .filter(|domain| known.binary_search(domain).is_err());
            if let Some(domain) = foreign {
                builder.lose(
                    alias.origin,
                    format_args!(
                        "{} is in {domain}, which is neither a mailbox nor an alias domain; not migrated",
                        alias.key
                    ),
                );
                continue;
            }
            match (&alias.key, alias.recipients.as_slice()) {
                (AliasKey::Domain(from), [Recipient::Domain(to)])
                    if from != to && known.binary_search(&to).is_ok() =>
                {
                    domain_aliases.push((to.clone(), from.clone()));
                }
                (AliasKey::Domain(domain), [Recipient::Address(target)]) => {
                    catch_alls.push((domain.clone(), target.clone()));
                }
                (AliasKey::Domain(domain), _) => builder.lose(
                    alias.origin,
                    format_args!(
                        "@{domain} with these recipients cannot be represented; not migrated"
                    ),
                ),
                (AliasKey::Address(key), recipients) => {
                    builder.address(key, recipients, alias.origin)
                }
                (AliasKey::Bare(local), recipients) => {
                    builder.bare(local, recipients, alias.origin, &known, &explicit);
                }
            }
        }
        if let Some(keys) = &keys {
            for entries in keys.table.ambiguous() {
                let mut selectors = String::new();
                let mut domain = None;
                for entry in entries {
                    domain = Some(&entry.domain);
                    let _ = write!(selectors, " {}", entry.selector);
                }
                if let Some(domain) = domain {
                    builder.losses.push(Loss::directory(format_args!(
                        "{}: {domain} has several selectors ({selectors} ) and the SigningTable is not read; its DKIM key is not migrated",
                        keys.path.display()
                    )));
                }
            }
            for line in keys.table.skipped() {
                builder.losses.push(Loss::directory(format_args!(
                    "{}:{line}: a `%` signing domain is not supported; key not migrated",
                    keys.path.display()
                )));
            }
        }
        let Builder {
            mut principals,
            lists,
            mut forwards,
            losses,
            ..
        } = builder;
        principals.extend(lists.into_iter().map(|(address, recipients)| {
            Principal::new(PrincipalKind::List { recipients }, address)
        }));
        principals.sort_unstable_by(|a, b| a.address.cmp(&b.address));
        forwards.sort_by(|a, b| a.address.cmp(&b.address));
        domain_aliases.sort_by(|a, b| a.0.cmp(&b.0));
        catch_alls.sort_by(|a, b| a.0.cmp(&b.0));
        Directory {
            inventory: Inventory {
                domains: domains(
                    &principals,
                    postfix,
                    keys.as_ref().map(|keys| keys.table),
                    &domain_aliases,
                    &catch_alls,
                ),
                principals,
                memberships: Vec::new(),
                losses,
            },
            forwards,
        }
    }
}

impl Builder<'_> {
    fn lose(&mut self, origin: Origin, reason: fmt::Arguments<'_>) {
        self.losses.push(self.postfix.loss(origin, reason));
    }

    fn bare(
        &mut self,
        local: &str,
        recipients: &[Recipient],
        origin: Origin,
        known: &[&DomainName],
        explicit: &[&str],
    ) {
        let postfix = self.postfix;
        let mut outside = String::new();
        let mut address = String::new();
        for domain in &postfix.local_domains {
            address.clear();
            let _ = write!(address, "{local}@{}", domain.as_str());
            let Ok(key) = EmailAddress::parse(&address) else {
                outside.push(' ');
                outside.push_str(&address);
                continue;
            };
            if explicit.binary_search(&key.as_str()).is_ok() {
                continue;
            }
            if known.binary_search(&domain).is_ok() {
                self.address(&key, recipients, origin);
            } else {
                outside.push(' ');
                outside.push_str(domain.as_str());
            }
        }
        if postfix.local_domains.is_empty() {
            self.lose(
                origin,
                format_args!(
                    "{local:?} has no domain and no $myorigin or $mydestination domain is known; not migrated"
                ),
            );
        } else if !outside.is_empty() {
            self.lose(
                origin,
                format_args!(
                    "{local:?} also matches addresses that are not migrated:{outside}; those expansions are not migrated"
                ),
            );
        }
    }

    fn address(&mut self, key: &EmailAddress, recipients: &[Recipient], origin: Origin) {
        let mut targets = Vec::new();
        let mut domains = false;
        let mut copy = LocalCopy::None;
        for recipient in recipients {
            match recipient {
                Recipient::Address(address) if address != key => targets.push(address.clone()),
                Recipient::Address(_) => copy = LocalCopy::Kept,
                Recipient::Domain(_) => domains = true,
            }
        }
        if domains {
            self.lose(
                origin,
                format_args!(
                    "{} has @domain recipients, which cannot be represented; they are dropped",
                    key.as_str()
                ),
            );
        }
        if User::position(self.users, key).is_some() {
            if !targets.is_empty() {
                self.forwards.push(Forward {
                    address: key.clone(),
                    targets,
                    copy,
                });
            }
            return;
        }
        if let [target] = targets.as_slice()
            && recipients.len() == 1
            && let Some(principal) =
                User::position(self.users, target).and_then(|index| self.principals.get_mut(index))
        {
            principal.add_alias(key.clone());
            return;
        }
        if targets.is_empty() {
            self.lose(
                origin,
                format_args!("{} has no address recipients; not migrated", key.as_str()),
            );
            return;
        }
        self.lists.push((key.clone(), targets));
    }
}

fn domains(
    principals: &[Principal],
    postfix: &Postfix,
    keys: Option<&KeyTable>,
    domain_aliases: &[(DomainName, DomainName)],
    catch_alls: &[(DomainName, EmailAddress)],
) -> Vec<Domain> {
    let mut aliased: Vec<&DomainName> = domain_aliases.iter().map(|(_, alias)| alias).collect();
    aliased.sort_unstable();
    let mut names: Vec<&DomainName> = principals
        .iter()
        .flat_map(|principal| {
            iter::once(&principal.address)
                .chain(&principal.aliases)
                .map(EmailAddress::domain)
        })
        .chain(postfix.mailbox_domains.iter().chain(&postfix.alias_domains))
        .chain(catch_alls.iter().map(|(domain, _)| domain))
        .chain(domain_aliases.iter().map(|(target, _)| target))
        .filter(|name| aliased.binary_search(name).is_err())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .map(|name| Domain {
            name: name.clone(),
            aliases: domain_aliases
                .get(domain_aliases.partition_point(|(target, _)| target < name)..)
                .unwrap_or_default()
                .iter()
                .take_while(|(target, _)| target == name)
                .map(|(_, alias)| alias.clone())
                .collect(),
            dkim_selectors: keys
                .and_then(|keys| keys.signing(name))
                .filter(|entry| matches!(entry.key, KeySource::File(_)))
                .map(|entry| entry.selector.clone())
                .into_iter()
                .collect(),
            catch_all: catch_alls
                .get(catch_alls.partition_point(|(domain, _)| domain < name))
                .filter(|(domain, _)| domain == name)
                .map(|(_, target)| target.clone()),
        })
        .collect()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dovecot/inventory/tests.rs"]
mod tests;
