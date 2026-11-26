/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::net::IpAddr;
use std::path::PathBuf;

use smallvec::{SmallVec, smallvec};
use url::{Host, Url};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use super::sql::{
    ALIAS_DOMAINS, ALIASES, ANYONE_SHARES, DOMAINS, Engine, FORWARDINGS, MAILBOXES, MAILLISTS,
    MODERATORS, Query, RECIPIENT_BCC_DOMAINS, RECIPIENT_BCC_USERS, Row, SENDER_BCC_DOMAINS,
    SENDER_BCC_USERS, SENDER_RELAYHOSTS, SHARES, SqlError, USED_QUOTA,
};
use crate::dovecot::inventory::UsedSizes;
use crate::dovecot::passwd::User;
use crate::dovecot::postfix::{Alias, AliasKey, Origin, Postfix, Recipient};
use crate::error::ConnectError;
use crate::model::{Loss, RawHash};
use crate::plan::Cleartext;

const FORWARDINGS_TABLE: usize = 0;
const ALIAS_DOMAINS_TABLE: usize = 1;
const TABLES: [&str; 2] = ["vmail.forwardings", "vmail.alias_domain"];
const MIB: u64 = 1 << 20;
const KEY_SPELLING: &str = "in the form this migration accepts (no final dot, no upper-case letter outside ASCII, and on PostgreSQL no upper case at all)";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DomainState {
    Mail,
    Disabled,
    Backup,
    Relay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Link {
    Secured,
    Plain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Links {
    pub imap: Link,
    pub sieve: Link,
}

#[derive(Debug, Clone, Copy)]
enum Bcc {
    Sent,
    Received,
}

#[derive(Debug, Default)]
pub struct Vmail {
    pub users: Vec<User>,
    pub names: Vec<Option<Box<str>>>,
    pub sieve_off: Vec<EmailAddress>,
    pub postfix: Postfix,
    pub sizes: UsedSizes,
}

pub type Fetch<'f> = dyn FnMut(&Query) -> Result<Zeroizing<Vec<u8>>, ConnectError> + 'f;

struct Domains {
    states: Vec<(DomainName, DomainState)>,
    aliases: Vec<(DomainName, DomainName)>,
}

impl Domains {
    fn state(&self, name: &str) -> Option<DomainState> {
        self.states
            .binary_search_by(|(known, _)| {
                known
                    .as_str()
                    .bytes()
                    .cmp(name.bytes().map(|byte| byte.to_ascii_lowercase()))
            })
            .ok()
            .and_then(|index| self.states.get(index))
            .map(|(_, state)| *state)
    }

    fn owns(&self, engine: Engine, column: &str, domain: &DomainName) -> bool {
        engine.finds(column, domain.as_str())
            || self
                .aliases
                .binary_search_by(|(alias, _)| alias.cmp(domain))
                .ok()
                .and_then(|index| self.aliases.get(index))
                .is_some_and(|(_, target)| engine.finds(column, target.as_str()))
    }
}

impl Link {
    pub fn of(url: &Url, plain: &str, cleartext: Cleartext) -> Link {
        let loopback = match url.host() {
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            Some(Host::Domain(name)) => {
                name.strip_suffix('.')
                    .unwrap_or(name)
                    .eq_ignore_ascii_case("localhost")
                    || name.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
            }
            None => false,
        };
        match cleartext == Cleartext::Allow && url.scheme() == plain && !loopback {
            true => Link::Plain,
            false => Link::Secured,
        }
    }
}

fn local_transport(transport: &str) -> bool {
    hashify::set!(
        transport.as_bytes(),
        "",
        "dovecot",
        "lmtp:unix:private/dovecot-lmtp"
    )
}

impl Vmail {
    pub fn read(
        engine: Engine,
        links: Links,
        mut fetch: impl FnMut(&Query) -> Result<Zeroizing<Vec<u8>>, ConnectError>,
    ) -> Result<Vmail, ConnectError> {
        Vmail::read_inner(engine, links, &mut fetch)
    }

    fn read_inner(
        engine: Engine,
        links: Links,
        fetch: &mut Fetch<'_>,
    ) -> Result<Vmail, ConnectError> {
        let mut vmail = Vmail {
            postfix: Postfix {
                tables: TABLES.iter().map(PathBuf::from).collect(),
                ..Postfix::default()
            },
            ..Vmail::default()
        };
        let mut domains = vmail.domains(engine, &fetch(&DOMAINS)?)?;
        vmail.alias_domains(engine, &fetch(&ALIAS_DOMAINS)?, &mut domains)?;
        vmail.mailboxes(engine, links, &fetch(&MAILBOXES)?, &domains)?;
        let mut lists = vmail.forwardings(engine, &fetch(&FORWARDINGS)?, &domains)?;
        for row in engine.rows::<3>(&MAILLISTS, &fetch(&MAILLISTS)?) {
            lists.push(row?.text(1)?.to_lowercase());
        }
        lists.sort_unstable();
        lists.dedup();
        for list in lists {
            vmail.postfix.losses.push(Loss::directory(format_args!(
                "{list}: an mlmmj mailing list in iRedMail; its subscribers, archive and settings are not migrated; recreate it on the target"
            )));
        }
        for (query, what) in [
            (&SENDER_BCC_USERS, Bcc::Sent),
            (&SENDER_BCC_DOMAINS, Bcc::Sent),
            (&RECIPIENT_BCC_USERS, Bcc::Received),
            (&RECIPIENT_BCC_DOMAINS, Bcc::Received),
        ] {
            vmail.bcc(engine, query, &fetch(query)?, what)?;
        }
        vmail.policies(engine, fetch)?;
        for row in engine.rows::<3>(&SENDER_RELAYHOSTS, &fetch(&SENDER_RELAYHOSTS)?) {
            let row = row?;
            vmail.postfix.losses.push(Loss::directory(format_args!(
                "vmail.sender_relayhost:{}: mail from {} is relayed through {}; per-sender relay hosts are not migrated",
                row.integer(0)?,
                row.text(1)?,
                row.text(2)?
            )));
        }
        vmail.sizes = match fetch(&USED_QUOTA) {
            Ok(output) => engine.used_sizes(&USED_QUOTA, &output).unwrap_or_default(),
            Err(error) if error.is_cancelled() => return Err(error),
            Err(_) => UsedSizes::default(),
        };
        Ok(vmail)
    }

    fn domains(&mut self, engine: Engine, output: &[u8]) -> Result<Domains, SqlError> {
        let mut domains = Vec::new();
        for row in engine.rows::<4>(&DOMAINS, output) {
            let row = row?;
            let raw = row.text(0)?;
            let Some(name) = engine.domain_key(&raw) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "vmail.domain:{}: {raw:?} is not a domain name {KEY_SPELLING}; not migrated, nor are the mailboxes and aliases that only this row would serve",
                    row.number()
                )));
                continue;
            };
            let transport = row.text(3)?;
            let state = match (row.flag(1)?, row.flag(2)?) {
                (true, false) if !local_transport(&transport) => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{name}: iRedMail delivers its mail through the transport {transport:?}, not to local mailboxes; it is not migrated as a local domain, and its mailboxes, aliases, forwardings and catch-all are not migrated either, so set up that routing on the target"
                    )));
                    DomainState::Relay
                }
                (_, true) => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{name}: a backup MX (relay-only) domain in iRedMail; it holds no mailboxes there and is not migrated"
                    )));
                    DomainState::Backup
                }
                (false, false) => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{name}: the domain is disabled in iRedMail; its mailboxes are carried as disabled and its aliases, forwardings and catch-all are not migrated"
                    )));
                    DomainState::Disabled
                }
                (true, false) => {
                    self.postfix.mailbox_domains.push(name.clone());
                    DomainState::Mail
                }
            };
            domains.push((name, state));
        }
        domains.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        domains.dedup_by(|a, b| a.0 == b.0);
        self.postfix.mailbox_domains.sort_unstable();
        self.postfix.mailbox_domains.dedup();
        Ok(Domains {
            states: domains,
            aliases: Vec::new(),
        })
    }

    fn alias_domains(
        &mut self,
        engine: Engine,
        output: &[u8],
        domains: &mut Domains,
    ) -> Result<(), SqlError> {
        let table = TABLES[ALIAS_DOMAINS_TABLE];
        for row in engine.rows::<3>(&ALIAS_DOMAINS, output) {
            let row = row?;
            if !row.flag(2)? {
                continue;
            }
            let (alias, target) = (row.text(0)?, row.text(1)?);
            let (Some(name), Some(owner)) = (engine.domain_key(&alias), engine.domain_key(&target))
            else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{}: the alias domain {alias:?} or its target {target:?} is not a domain name {KEY_SPELLING}; not migrated",
                    row.number()
                )));
                continue;
            };
            if domains.state(name.as_str()).is_some() {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{}: the alias domain {alias:?} is itself a domain in vmail.domain; it may still work on the source, but is refused so that no row takes over another domain; not migrated as an alias domain",
                    row.number()
                )));
                continue;
            }
            let state = domains.state(owner.as_str());
            if state.is_some() {
                domains.aliases.push((name.clone(), owner.clone()));
            }
            if state != Some(DomainState::Mail) {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{}: the alias domain {alias:?} points at {target:?}, which is not an active mail domain; not migrated",
                    row.number()
                )));
                continue;
            }
            self.postfix.alias_domains.push(name.clone());
            self.postfix.aliases.push(Alias {
                key: AliasKey::Domain(name),
                recipients: smallvec![Recipient::Domain(owner)],
                origin: Origin {
                    table: ALIAS_DOMAINS_TABLE,
                    line: row.number(),
                },
            });
        }
        domains.aliases.sort_unstable();
        self.postfix.alias_domains.sort_unstable();
        self.postfix.alias_domains.dedup();
        Ok(())
    }

    fn mailboxes(
        &mut self,
        engine: Engine,
        links: Links,
        output: &[u8],
        domains: &Domains,
    ) -> Result<(), SqlError> {
        let mut users: Vec<(User, Option<Box<str>>)> = Vec::new();
        let (imap, imap_column) = match links.imap {
            Link::Plain => (6, "enableimap"),
            Link::Secured => (7, "enableimapsecured"),
        };
        let sieve = match links.sieve {
            Link::Plain => 8,
            Link::Secured => 9,
        };
        for row in engine.rows::<14>(&MAILBOXES, output) {
            let row = row?;
            let username = row.text(0)?;
            let domain = row.text(3)?;
            let Some(address) = engine.address_key(&username) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "vmail.mailbox:{}: {username:?} is not an email address {KEY_SPELLING}; not migrated",
                    row.number()
                )));
                continue;
            };
            if !domains.owns(engine, &domain, address.domain()) {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "vmail.mailbox:{}: {username:?} is outside its row's domain {domain:?} and that domain's alias domains; it may still work on the source, but is refused so that no row takes over another domain's address; not migrated",
                    row.number()
                )));
                continue;
            }
            let disabled = match domains.state(&domain) {
                Some(DomainState::Mail) => !row.flag(5)?,
                Some(DomainState::Disabled) => true,
                Some(DomainState::Backup) => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{address}: the mailbox is in the backup MX domain {domain}, where Dovecot does not sign it in; not migrated"
                    )));
                    continue;
                }
                Some(DomainState::Relay) => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{address}: the mailbox is in {domain}, whose mail iRedMail relays elsewhere; not migrated"
                    )));
                    continue;
                }
                None => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{address}: its domain {domain:?} is not in vmail.domain, so Dovecot does not sign it in; not migrated"
                    )));
                    continue;
                }
            };
            if !disabled && !row.flag(imap)? {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{address}: IMAP is turned off for this mailbox in iRedMail ({imap_column} is 0) and Dovecot refuses it even to the master user; turn it on for the migration or its mail is not read"
                )));
            }
            if !row.flag(sieve)? {
                self.sieve_off.push(address.clone());
            }
            if !disabled {
                self.mailbox_policies(&row, &address)?;
            }
            let hash = row.secret(1)?;
            let name = row.text(2)?;
            users.push((
                User {
                    line: row.number(),
                    login: address.as_str().into(),
                    login_forms: smallvec![address.as_str().into()],
                    hash: (!hash.is_empty()).then(|| RawHash::new(&hash)),
                    quota: u64::try_from(row.integer(4)?)
                        .ok()
                        .filter(|quota| *quota > 0)
                        .and_then(|quota| quota.checked_mul(MIB)),
                    disabled,
                    remote: None,
                    address,
                },
                (!name.trim().is_empty()).then(|| name.trim().into()),
            ));
        }
        users.sort_by(|a, b| a.0.address.cmp(&b.0.address));
        let mut kept: Vec<(User, Option<Box<str>>)> = Vec::with_capacity(users.len());
        for entry in users {
            if kept
                .last()
                .is_some_and(|(last, _)| last.address == entry.0.address)
            {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "vmail.mailbox:{}: {} is listed again in another letter case; Dovecot signs in only one of them; not migrated",
                    entry.0.line, entry.0.address
                )));
                continue;
            }
            kept.push(entry);
        }
        self.sieve_off.sort_unstable();
        self.sieve_off.dedup();
        (self.users, self.names) = kept.into_iter().unzip();
        Ok(())
    }

    fn mailbox_policies(
        &mut self,
        row: &Row<'_, 14>,
        address: &EmailAddress,
    ) -> Result<(), SqlError> {
        let transport = row.text(10)?;
        if !local_transport(&transport) {
            self.postfix.losses.push(Loss::directory(format_args!(
                "{address}: iRedMail delivers its mail through the transport {transport:?}, not to this mailbox; the target delivers it locally, so set up that routing on the target"
            )));
        }
        let nets = row.text(11)?;
        if !nets.trim().is_empty() {
            self.postfix.losses.push(Loss::directory(format_args!(
                "{address}: iRedMail lets it sign in only from {:?}; the target does not restrict it",
                nets.trim()
            )));
        }
        if !row.flag(12)? {
            self.postfix.losses.push(Loss::directory(format_args!(
                "{address}: sending mail is turned off in iRedMail (enablesmtpsecured is 0); the target lets it send"
            )));
        }
        if !row.flag(13)? {
            self.postfix.losses.push(Loss::directory(format_args!(
                "{address}: delivery is turned off in iRedMail (enabledeliver is 0); the target delivers its mail"
            )));
        }
        Ok(())
    }

    fn policies(&mut self, engine: Engine, fetch: &mut Fetch<'_>) -> Result<(), ConnectError> {
        for row in engine.rows::<3>(&ALIASES, &fetch(&ALIASES)?) {
            let row = row?;
            let policy = row.text(1)?;
            if !row.flag(2)? || hashify::set!(policy.trim().as_bytes(), "", "public") {
                continue;
            }
            self.postfix.losses.push(Loss::directory(format_args!(
                "{}: iRedAPD accepts mail for it only from senders allowed by the policy {:?}; the target accepts it from anyone",
                row.text(0)?,
                policy.trim()
            )));
        }
        let mut moderated = Vec::new();
        for row in engine.rows::<3>(&MODERATORS, &fetch(&MODERATORS)?) {
            moderated.push(row?.text(1)?.to_lowercase());
        }
        moderated.sort_unstable();
        moderated.dedup();
        for address in moderated {
            self.postfix.losses.push(Loss::directory(format_args!(
                "{address}: has moderators in iRedMail; moderation is not migrated"
            )));
        }
        for row in engine.rows::<2>(&SHARES, &fetch(&SHARES)?) {
            let row = row?;
            self.postfix.losses.push(Loss::directory(format_args!(
                "{}: shares IMAP folders with {}; folder sharing is not migrated, so share them again on the target",
                row.text(0)?,
                row.text(1)?
            )));
        }
        for row in engine.rows::<1>(&ANYONE_SHARES, &fetch(&ANYONE_SHARES)?) {
            self.postfix.losses.push(Loss::directory(format_args!(
                "{}: shares IMAP folders with every user; folder sharing is not migrated, so share them again on the target",
                row?.text(0)?
            )));
        }
        Ok(())
    }

    fn forwardings(
        &mut self,
        engine: Engine,
        output: &[u8],
        domains: &Domains,
    ) -> Result<Vec<String>, SqlError> {
        let mut lists = Vec::new();
        let mut keys: HashMap<AliasKey, usize> = HashMap::new();
        let table = TABLES[FORWARDINGS_TABLE];
        for row in engine.rows::<6>(&FORWARDINGS, output) {
            let row = row?;
            if !row.flag(4)? {
                continue;
            }
            let (id, address, forwarding, column) =
                (row.integer(0)?, row.text(1)?, row.text(2)?, row.text(3)?);
            let domain = match column.is_empty() && !address.contains('@') {
                true => address.as_str(),
                false => column.as_str(),
            };
            if row.flag(5)? {
                lists.push(address.to_lowercase());
                continue;
            }
            let Some(state) = domains.state(domain) else {
                let loss = match address.contains('@') {
                    true => Loss::directory(format_args!(
                        "{table}:{id}: {address:?} is in {domain:?}, which is not in vmail.domain as stored; not migrated"
                    )),
                    false => Loss::directory(format_args!(
                        "{table}:{id}: the catch-all {address:?} is refused because its domain {domain:?} is not a vmail.domain row as stored (a final dot or another spelling); it may still work on the source; not migrated"
                    )),
                };
                self.postfix.losses.push(loss);
                continue;
            };
            let key = match address.contains('@') {
                true => engine
                    .address_key(&address)
                    .filter(|key| domains.owns(engine, domain, key.domain()))
                    .map(AliasKey::Address),
                false => engine
                    .domain_key(&address)
                    .filter(|name| name.as_str().eq_ignore_ascii_case(domain))
                    .map(AliasKey::Domain),
            };
            let Some(key) = key else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{id}: {address:?} is neither an address in its row's domain {domain:?} or that domain's alias domains, nor the domain's catch-all, {KEY_SPELLING}; it may still work on the source, but is refused so that no row takes over another domain's address; not migrated"
                )));
                continue;
            };
            if state != DomainState::Mail {
                continue;
            }
            let Ok(target) = EmailAddress::parse(&forwarding) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{id}: {key} has the invalid recipient {forwarding:?}; it is dropped"
                )));
                continue;
            };
            let line = u64::try_from(id).unwrap_or_default();
            match keys
                .get(&key)
                .and_then(|index| self.postfix.aliases.get_mut(*index))
            {
                Some(alias) => alias.recipients.push(Recipient::Address(target)),
                None => {
                    keys.insert(key.clone(), self.postfix.aliases.len());
                    let recipients: SmallVec<[Recipient; 1]> =
                        smallvec![Recipient::Address(target)];
                    self.postfix.aliases.push(Alias {
                        key,
                        recipients,
                        origin: Origin {
                            table: FORWARDINGS_TABLE,
                            line,
                        },
                    });
                }
            }
        }
        Ok(lists)
    }

    fn bcc(
        &mut self,
        engine: Engine,
        query: &Query,
        output: &[u8],
        what: Bcc,
    ) -> Result<(), SqlError> {
        for row in engine.rows::<3>(query, output) {
            let row = row?;
            if !row.flag(2)? {
                continue;
            }
            let verb = match what {
                Bcc::Sent => "sent from",
                Bcc::Received => "received by",
            };
            self.postfix.losses.push(Loss::directory(format_args!(
                "vmail.{}: a copy of every message {verb} {} goes to {}; automatic BCC is not migrated",
                query.table,
                row.text(0)?,
                row.text(1)?
            )));
        }
        Ok(())
    }
}
