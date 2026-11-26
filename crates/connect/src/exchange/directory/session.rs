/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;

use vandelay_engine::net::ldap::error::LdapError;
use vandelay_engine::net::ldap::filter::Filter;
use vandelay_engine::net::ldap::proto::{Entry, Scope, Search};

use super::{
    ALT_RECIPIENT, ANY_OBJECT, CONFIGURATION, CROSS_REFS, DATABASES, DELIVER_AND_REDIRECT,
    DOMAIN_NC, ExchangeError, FORWARD_ATTRIBUTES, FORWARD_NO_ADDRESS, FORWARD_NOT_SMTP,
    FORWARD_UNFOUND, FORWARD_UNREADABLE, Forward, GENERIC_FORWARD, HARD_LIMIT, Kind,
    LEGACY_ATTRIBUTES, LEGACY_CHUNK, LEGACY_DN, LEGACY_UNREADABLE, Listing, Lookup, MAIL,
    MAX_MEMBERS, MAX_RECORDS, MEMBER, NC_NAME, NO_CONFIGURATION, PAGE, PARTITIONS, PROXIES, RANGE,
    RECIPIENT_ATTRIBUTES, RECIPIENTS, Record, SMTP, SYSTEM_FLAGS, Session, X500_PREFIX, collect,
    equal, failed, folded, is_member, kilobytes, legacy_entry, outside, primary, range_next,
    rule_loss, soft, text, unreadable,
};
use crate::error::ConnectError;
use crate::model::Loss;

impl Session<'_, '_> {
    pub(super) fn lookup_in(
        &mut self,
        base: &str,
        mailbox: &str,
        dns: &[&str],
        losses: &mut Vec<Loss>,
        found: &mut Lookup,
    ) -> Result<(), ConnectError> {
        let forwarding = self.forwarding(base, mailbox, losses);
        soft(
            forwarding.map(|forward| found.forward = forward),
            losses,
            FORWARD_UNREADABLE,
        )?;
        for chunk in dns.chunks(LEGACY_CHUNK) {
            let filter = Filter::Or(
                chunk
                    .iter()
                    .flat_map(|dn| {
                        let mut proxy = Vec::with_capacity(X500_PREFIX.len() + dn.len());
                        proxy.extend_from_slice(X500_PREFIX.as_bytes());
                        proxy.extend_from_slice(dn.as_bytes());
                        [
                            equal(LEGACY_DN, dn.as_bytes().to_vec()),
                            equal(PROXIES, proxy),
                        ]
                    })
                    .collect(),
            );
            let legacy = &mut found.legacy;
            let searched = self.search_filter(
                base,
                Scope::Subtree,
                &filter,
                LEGACY_ATTRIBUTES,
                &mut |entry| legacy_entry(entry, legacy),
            );
            if !soft(searched, losses, LEGACY_UNREADABLE)? {
                break;
            }
        }
        Ok(())
    }

    fn forwarding(
        &mut self,
        base: &str,
        mailbox: &str,
        losses: &mut Vec<Loss>,
    ) -> Result<Option<Forward>, LdapError> {
        let mut proxy = Vec::with_capacity(SMTP.len() + mailbox.len());
        proxy.extend_from_slice(SMTP.as_bytes());
        proxy.extend_from_slice(mailbox.as_bytes());
        let mut own = None;
        self.search_filter(
            base,
            Scope::Subtree,
            &equal(PROXIES, proxy),
            FORWARD_ATTRIBUTES,
            &mut |entry| {
                if own.is_none() {
                    own = Some((
                        text(entry, ALT_RECIPIENT).map(Box::<str>::from),
                        text(entry, GENERIC_FORWARD).map(Box::<str>::from),
                        text(entry, DELIVER_AND_REDIRECT)
                            .is_some_and(|value| value.eq_ignore_ascii_case("TRUE")),
                    ));
                }
            },
        )?;
        let Some((alt, generic, keep_copy)) = own else {
            let mut detail = String::with_capacity(FORWARD_UNFOUND.len() + mailbox.len() + 8);
            let _ = write!(detail, "{mailbox}: {FORWARD_UNFOUND}");
            losses.push(rule_loss(detail));
            return Ok(None);
        };
        if let Some(dn) = alt {
            let mut address = None;
            match self.search(
                &dn,
                Scope::Base,
                ANY_OBJECT,
                &[PROXIES, MAIL],
                &mut |entry| address = primary(entry).map(Box::<str>::from),
            ) {
                Ok(()) | Err(LdapError::Result { .. }) => {}
                Err(error) => return Err(error),
            }
            return Ok(match address {
                Some(address) => Some(Forward { address, keep_copy }),
                None => {
                    let mut detail = String::with_capacity(FORWARD_NO_ADDRESS.len() + 128);
                    let _ = write!(
                        detail,
                        "the forwarding of {mailbox} to {dn} {FORWARD_NO_ADDRESS}"
                    );
                    losses.push(rule_loss(detail));
                    None
                }
            });
        }
        let Some(generic) = generic else {
            return Ok(None);
        };
        match generic.split_at_checked(SMTP.len()) {
            Some((prefix, address)) if prefix.eq_ignore_ascii_case(SMTP) && !address.is_empty() => {
                Ok(Some(Forward {
                    address: address.into(),
                    keep_copy,
                }))
            }
            _ => {
                let mut detail = String::with_capacity(FORWARD_NOT_SMTP.len() + 128);
                let _ = write!(
                    detail,
                    "the forwarding of {mailbox} to {generic} {FORWARD_NOT_SMTP}"
                );
                losses.push(rule_loss(detail));
                Ok(None)
            }
        }
    }

    pub(super) fn list(
        &mut self,
        base: &str,
        losses: &mut Vec<Loss>,
    ) -> Result<Listing, ConnectError> {
        let mut listing = Listing::default();
        let mut ranged = Vec::new();
        let mut too_many = false;
        self.search(
            base,
            Scope::Subtree,
            RECIPIENTS,
            RECIPIENT_ATTRIBUTES,
            &mut |entry| {
                let kind = Kind::of(entry);
                if kind == Some(Kind::NotRecipient) {
                    listing.not_recipients = listing.not_recipients.saturating_add(1);
                    return;
                }
                if listing.records.len() >= MAX_RECORDS {
                    too_many = true;
                    return;
                }
                match kind.and_then(|kind| Record::of(entry, kind)) {
                    Some((record, _)) if record.members.len() >= MAX_MEMBERS => too_many = true,
                    Some((record, next)) => {
                        if let Some(next) = next {
                            ranged.push((listing.records.len(), next));
                        }
                        listing.records.push(record);
                    }
                    None => losses.push(Loss::directory(format_args!(
                        "the Active Directory entry {} is not readable; it is not migrated",
                        String::from_utf8_lossy(entry.dn())
                    ))),
                }
            },
        )
        .map_err(failed)?;
        if too_many {
            return Err(ExchangeError::DirectorySize(MAX_RECORDS).into());
        }
        for (at, next) in ranged {
            if let Some(record) = listing.records.get_mut(at) {
                self.more_members(record, next)?;
            }
        }
        let configuration = match self.root() {
            Ok(Some(configuration)) => configuration,
            Ok(None) => {
                losses.push(Loss::directory(format_args!(
                    "Active Directory does not name its configuration partition; {NO_CONFIGURATION}"
                )));
                return Ok(listing);
            }
            Err(error) => {
                unreadable(
                    error,
                    losses,
                    "the configuration partition is not readable",
                    NO_CONFIGURATION,
                )?;
                return Ok(listing);
            }
        };
        match self.domains(&configuration) {
            Ok(domains) => outside(base, &domains, losses),
            Err(error) => unreadable(
                error,
                losses,
                "the domains of the forest are not readable",
                "recipients in other domains of the forest, if there are any, are not listed",
            )?,
        }
        match self.databases(&configuration) {
            Ok(databases) => listing.databases = databases,
            Err(error) => unreadable(
                error,
                losses,
                "the mailbox database limits are not readable",
                "mailboxes that use the database defaults get no quota",
            )?,
        }
        Ok(listing)
    }

    fn root(&mut self) -> Result<Option<Box<str>>, LdapError> {
        let mut configuration = None;
        self.search(
            "",
            Scope::Base,
            ANY_OBJECT,
            &[CONFIGURATION],
            &mut |entry| configuration = text(entry, CONFIGURATION).map(Box::<str>::from),
        )?;
        Ok(configuration)
    }

    fn domains(&mut self, configuration: &str) -> Result<Vec<Box<str>>, LdapError> {
        let mut base = String::with_capacity(PARTITIONS.len() + configuration.len());
        base.push_str(PARTITIONS);
        base.push_str(configuration);
        let mut domains = Vec::new();
        self.search(
            &base,
            Scope::OneLevel,
            CROSS_REFS,
            &[NC_NAME, SYSTEM_FLAGS],
            &mut |entry| {
                if text(entry, SYSTEM_FLAGS)
                    .and_then(|flags| flags.parse::<i64>().ok())
                    .is_some_and(|flags| flags & DOMAIN_NC != 0)
                    && let Some(name) = text(entry, NC_NAME)
                {
                    domains.push(Box::from(name));
                }
            },
        )?;
        Ok(domains)
    }

    fn more_members(&mut self, record: &mut Record, mut next: u64) -> Result<(), ConnectError> {
        let Record {
            dn,
            members,
            unreadable,
            ..
        } = record;
        let mut attribute = String::new();
        loop {
            attribute.clear();
            let _ = write!(attribute, "{MEMBER}{RANGE}{next}-*");
            let mut following = None;
            let before = members.len();
            let mut too_many = false;
            self.search(
                dn,
                Scope::Base,
                ANY_OBJECT,
                &[attribute.as_str()],
                &mut |entry| {
                    let Some(found) = entry
                        .attributes()
                        .iter()
                        .find(|attribute| is_member(attribute.name()))
                    else {
                        return;
                    };
                    following = range_next(found.name());
                    too_many = !collect(found, members, unreadable);
                },
            )
            .map_err(failed)?;
            if too_many {
                return Err(ExchangeError::DirectorySize(MAX_MEMBERS).into());
            }
            match following {
                Some(following) if members.len() > before && following > next => next = following,
                _ => return Ok(()),
            }
        }
    }

    fn databases(&mut self, configuration: &str) -> Result<HashMap<Box<str>, u64>, LdapError> {
        let mut databases = HashMap::new();
        self.search(
            configuration,
            Scope::Subtree,
            DATABASES,
            &[HARD_LIMIT],
            &mut |entry| {
                if let (Ok(dn), Some(limit)) =
                    (entry.dn_text(), text(entry, HARD_LIMIT).and_then(kilobytes))
                {
                    databases.insert(folded(dn), limit);
                }
            },
        )?;
        Ok(databases)
    }

    fn search(
        &mut self,
        base: &str,
        scope: Scope,
        filter: &str,
        attributes: &[&str],
        on_entry: &mut dyn FnMut(&Entry<'_>),
    ) -> Result<(), LdapError> {
        let filter =
            Filter::parse(filter).map_err(|_| LdapError::Protocol("invalid search filter"))?;
        self.search_filter(base, scope, &filter, attributes, on_entry)
    }

    fn search_filter(
        &mut self,
        base: &str,
        scope: Scope,
        filter: &Filter,
        attributes: &[&str],
        on_entry: &mut dyn FnMut(&Entry<'_>),
    ) -> Result<(), LdapError> {
        let search = Search {
            base,
            scope,
            filter,
            attributes,
            page_size: PAGE,
        };
        self.client
            .search(&search, self.cx.cancel, &mut |entry| {
                on_entry(entry);
                Ok(())
            })
            .map(|_| ())
    }
}
