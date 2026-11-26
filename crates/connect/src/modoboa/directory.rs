/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use smallvec::{SmallVec, smallvec};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use super::sql::{
    ALIASES, DOMAIN_ALIASES, DOMAINS, MAILBOXES, MIGRATIONS, QUOTAS, RECIPIENTS, REPLIES, SENDERS,
    USERS,
};
use crate::dovecot::inventory::UsedSizes;
use crate::dovecot::passwd::User;
use crate::dovecot::postfix::{Alias, AliasKey, Origin, Postfix, Recipient};
use crate::error::ConnectError;
use crate::iredmail::sql::{Engine, Query, SqlError};
use crate::model::{Loss, RawHash};

const ALIASES_TABLE: usize = 0;
const DOMAIN_ALIASES_TABLE: usize = 1;
const TABLES: [&str; 2] = ["modoboa.admin_alias", "modoboa.admin_domainalias"];
const DOMAINS_TABLE: &str = "modoboa.admin_domain";
const MAILBOXES_TABLE: &str = "modoboa.admin_mailbox";
const MIB: u64 = 1 << 20;
const RELAY_DOMAIN: &str = "relaydomain";
const EXPIRES_LATER: i64 = 1;
const EXPIRED: i64 = 2;
const KEY_FIX: &str = "set up the key in Modoboa so that admin_domain names its file";
const KEY_SPELLING: &str = "in the form this migration accepts (no final dot, no upper-case letter outside ASCII, and on PostgreSQL no upper case at all)";
const SIEVE_REPLIES: &str = "0012_delete_arhistoric";
const MIGRATIONS_UNREAD: &str = "django_migrations could not be read, so the Modoboa version is not known; this migration assumes 2.4 or later, where automatic replies live in the Sieve scripts it copies; on 2.3 or older, automatic replies are not migrated";
const REPLIES_UNREAD: &str = "postfix_autoreply_armessage could not be read, so the automatic replies of this Modoboa 2.3 or older are not known; they are not migrated, so set them up again on the target";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Replies {
    Absent,
    Sieve,
    Table,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DkimFile {
    pub domain: DomainName,
    pub selector: Box<str>,
    pub path: PathBuf,
}

#[derive(Debug, Default)]
pub struct Tables {
    pub users: Vec<User>,
    pub names: Vec<Option<Box<str>>>,
    pub masters: Vec<Box<str>>,
    pub send_only: Vec<EmailAddress>,
    pub keys: Vec<DkimFile>,
    pub replies: Vec<EmailAddress>,
    pub postfix: Postfix,
    pub sizes: UsedSizes,
}

pub type Fetch<'f> = dyn FnMut(&Query) -> Result<Zeroizing<Vec<u8>>, ConnectError> + 'f;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DomainState {
    Mail,
    Disabled,
}

#[derive(Default)]
struct Domains {
    by_id: Vec<(i64, DomainName, DomainState)>,
    by_name: Vec<(DomainName, DomainState)>,
    aliases: Vec<DomainName>,
}

struct Account {
    id: i64,
    email: String,
    hash: Zeroizing<Vec<u8>>,
    name: Option<Box<str>>,
    active: bool,
}

impl DkimFile {
    pub fn find<'k>(keys: &'k [DkimFile], domain: &DomainName) -> Option<&'k DkimFile> {
        keys.binary_search_by(|key| key.domain.cmp(domain))
            .ok()
            .and_then(|index| keys.get(index))
    }
}

impl Domains {
    fn by_id(&self, id: i64) -> Option<(&DomainName, DomainState)> {
        self.by_id
            .binary_search_by_key(&id, |(known, _, _)| *known)
            .ok()
            .and_then(|index| self.by_id.get(index))
            .map(|(_, name, state)| (name, *state))
    }

    fn named(&self, name: &DomainName) -> Option<DomainState> {
        self.by_name
            .binary_search_by(|(known, _)| known.cmp(name))
            .ok()
            .and_then(|index| self.by_name.get(index))
            .map(|(_, state)| *state)
    }

    fn state(&self, name: &DomainName) -> Option<DomainState> {
        self.named(name).or_else(|| {
            self.aliases
                .binary_search(name)
                .is_ok()
                .then_some(DomainState::Mail)
        })
    }
}

fn line(id: i64) -> u64 {
    u64::try_from(id).unwrap_or_default()
}

fn display(first: &str, last: &str) -> Option<Box<str>> {
    match (first.trim(), last.trim()) {
        ("", "") => None,
        (name, "") | ("", name) => Some(name.into()),
        (first, last) => {
            let mut name = String::with_capacity(first.len() + 1 + last.len());
            name.push_str(first);
            name.push(' ');
            name.push_str(last);
            Some(name.into())
        }
    }
}

impl Tables {
    pub fn read(
        engine: Engine,
        mut fetch: impl FnMut(&Query) -> Result<Zeroizing<Vec<u8>>, ConnectError>,
    ) -> Result<Tables, ConnectError> {
        Tables::read_inner(engine, &mut fetch)
    }

    fn read_inner(engine: Engine, fetch: &mut Fetch<'_>) -> Result<Tables, ConnectError> {
        let mut tables = Tables {
            postfix: Postfix {
                tables: TABLES.iter().map(PathBuf::from).collect(),
                ..Postfix::default()
            },
            ..Tables::default()
        };
        let sql = ConnectError::Modoboa;
        let mut domains = tables.domains(engine, &fetch(&DOMAINS)?).map_err(sql)?;
        tables
            .domain_aliases(engine, &fetch(&DOMAIN_ALIASES)?, &mut domains)
            .map_err(sql)?;
        let accounts = tables.accounts(engine, &fetch(&USERS)?).map_err(sql)?;
        tables
            .mailboxes(engine, &fetch(&MAILBOXES)?, &domains, &accounts)
            .map_err(sql)?;
        tables.senders(engine, &fetch(&SENDERS)?).map_err(sql)?;
        let recipients = Tables::recipients(engine, &fetch(&RECIPIENTS)?).map_err(sql)?;
        tables
            .aliases(engine, &fetch(&ALIASES)?, &domains, &recipients)
            .map_err(sql)?;
        tables.alias_senders();
        tables.sizes = match fetch(&QUOTAS) {
            Ok(output) => engine.used_sizes(&QUOTAS, &output).unwrap_or_default(),
            Err(error) if error.is_cancelled() => return Err(error),
            Err(_) => UsedSizes::default(),
        };
        match fetch(&MIGRATIONS) {
            Ok(output) => {
                if Replies::store(engine, &output).map_err(sql)? == Replies::Table {
                    match fetch(&REPLIES) {
                        Ok(output) => tables.replies(engine, &output).map_err(sql)?,
                        Err(error) if error.is_cancelled() => return Err(error),
                        Err(_) => tables
                            .postfix
                            .losses
                            .push(Loss::directory(format_args!("{REPLIES_UNREAD}"))),
                    }
                }
            }
            Err(error) if error.is_cancelled() => return Err(error),
            Err(_) => tables
                .postfix
                .losses
                .push(Loss::directory(format_args!("{MIGRATIONS_UNREAD}"))),
        }
        Ok(tables)
    }

    fn recipients(engine: Engine, output: &[u8]) -> Result<Vec<(i64, String)>, SqlError> {
        let mut recipients = Vec::new();
        for row in engine.rows::<2>(&RECIPIENTS, output) {
            let row = row?;
            recipients.push((row.integer(0)?, row.text(1)?));
        }
        recipients.sort_by_key(|(alias, _)| *alias);
        Ok(recipients)
    }

    fn domains(&mut self, engine: Engine, output: &[u8]) -> Result<Domains, SqlError> {
        let mut domains = Domains::default();
        for row in engine.rows::<9>(&DOMAINS, output) {
            let row = row?;
            let (id, raw) = (row.integer(0)?, row.text(1)?);
            let Some(name) = engine.domain_key(&raw) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{DOMAINS_TABLE}:{id}: {raw:?} is not a domain name {KEY_SPELLING}; not migrated, nor are its mailboxes and aliases"
                )));
                continue;
            };
            let state = match row.flag(2)? {
                true => {
                    self.postfix.mailbox_domains.push(name.clone());
                    DomainState::Mail
                }
                false => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{name}: the domain is disabled in Modoboa; its mailboxes are carried as disabled and its aliases, forwards and catch-all are not migrated"
                    )));
                    DomainState::Disabled
                }
            };
            if row.text(3)? == RELAY_DOMAIN {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{name}: a relay domain in Modoboa; mail for its addresses that have no mailbox is relayed to another server, which is not migrated, so set up that routing on the target"
                )));
            }
            let quota = row.integer(4)?;
            if quota > 0 {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{name}: a domain quota of {quota} MB in Modoboa is not migrated; mailbox quotas are"
                )));
            }
            let limit = row.integer(5)?;
            if limit >= 0 {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{name}: may send at most {limit} messages a day in Modoboa; sending limits are not migrated"
                )));
            }
            if state == DomainState::Mail && row.flag(6)? {
                let (selector, path) = (row.text(7)?, row.text(8)?);
                if selector.trim().is_empty() || !Path::new(&path).is_absolute() {
                    self.postfix.losses.push(Loss::dkim_uncarried(
                        &name,
                        &selector,
                        format_args!("admin_domain names no key file for it"),
                        KEY_FIX,
                    ));
                } else {
                    self.keys.push(DkimFile {
                        domain: name.clone(),
                        selector: selector.into(),
                        path: path.into(),
                    });
                }
            }
            domains.by_name.push((name.clone(), state));
            domains.by_id.push((id, name, state));
        }
        domains.by_id.sort_unstable_by_key(|(id, _, _)| *id);
        domains.by_name.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        domains.by_name.dedup_by(|a, b| a.0 == b.0);
        self.postfix.mailbox_domains.sort_unstable();
        self.postfix.mailbox_domains.dedup();
        self.keys.sort_unstable_by(|a, b| a.domain.cmp(&b.domain));
        self.keys.dedup_by(|a, b| a.domain == b.domain);
        Ok(domains)
    }

    fn domain_aliases(
        &mut self,
        engine: Engine,
        output: &[u8],
        domains: &mut Domains,
    ) -> Result<(), SqlError> {
        let table = TABLES[DOMAIN_ALIASES_TABLE];
        for row in engine.rows::<4>(&DOMAIN_ALIASES, output) {
            let row = row?;
            if !row.flag(3)? {
                continue;
            }
            let (id, raw) = (row.integer(0)?, row.text(1)?);
            let Some(name) = engine.domain_key(&raw) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{id}: the alias domain {raw:?} is not a domain name {KEY_SPELLING}; not migrated"
                )));
                continue;
            };
            if domains.named(&name).is_some() {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{id}: the alias domain {raw:?} is itself a domain in admin_domain; it is refused so that no row takes over another domain; not migrated as an alias domain"
                )));
                continue;
            }
            let target = match domains.by_id(row.integer(2)?) {
                Some((target, DomainState::Mail)) => target.clone(),
                Some((target, DomainState::Disabled)) => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{table}:{id}: the alias domain {raw:?} points at {target}, which is disabled in Modoboa; not migrated"
                    )));
                    continue;
                }
                None => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{table}:{id}: the alias domain {raw:?} points at no Modoboa domain this migration reads; not migrated"
                    )));
                    continue;
                }
            };
            domains.aliases.push(name.clone());
            self.postfix.alias_domains.push(name.clone());
            self.postfix.aliases.push(Alias {
                key: AliasKey::Domain(name),
                recipients: smallvec![Recipient::Domain(target)],
                origin: Origin {
                    table: DOMAIN_ALIASES_TABLE,
                    line: line(id),
                },
            });
        }
        domains.aliases.sort_unstable();
        domains.aliases.dedup();
        self.postfix.alias_domains.sort_unstable();
        self.postfix.alias_domains.dedup();
        Ok(())
    }

    fn accounts(&mut self, engine: Engine, output: &[u8]) -> Result<Vec<Account>, SqlError> {
        let mut accounts = Vec::new();
        for row in engine.rows::<7>(&USERS, output) {
            let row = row?;
            let email = row.text(1)?;
            let active = row.flag(5)?;
            if active && row.flag(6)? {
                self.masters.push(email.as_str().into());
            }
            accounts.push(Account {
                id: row.integer(0)?,
                hash: row.secret(2)?,
                name: display(&row.text(3)?, &row.text(4)?),
                email,
                active,
            });
        }
        accounts.sort_unstable_by_key(|account| account.id);
        Ok(accounts)
    }

    fn mailboxes(
        &mut self,
        engine: Engine,
        output: &[u8],
        domains: &Domains,
        accounts: &[Account],
    ) -> Result<(), SqlError> {
        let mut users: Vec<(User, Option<Box<str>>, bool)> = Vec::new();
        let mut address = String::new();
        for row in engine.rows::<7>(&MAILBOXES, output) {
            let row = row?;
            let (id, local) = (row.integer(0)?, row.text(1)?);
            let Some((domain, state)) = domains.by_id(row.integer(2)?) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{MAILBOXES_TABLE}:{id}: {local:?} is in no Modoboa domain this migration reads; not migrated"
                )));
                continue;
            };
            address.clear();
            let _ = write!(address, "{local}@{domain}");
            let Some(key) = engine.address_key(&address) else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{MAILBOXES_TABLE}:{id}: {address:?} is not an email address {KEY_SPELLING}; not migrated"
                )));
                continue;
            };
            let user_id = row.integer(3)?;
            let Some(account) = accounts
                .binary_search_by_key(&user_id, |account| account.id)
                .ok()
                .and_then(|index| accounts.get(index))
            else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{MAILBOXES_TABLE}:{id}: {key} has no Modoboa account; not migrated"
                )));
                continue;
            };
            if !engine.finds(&account.email, key.as_str()) {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{key}: its account signs in as {:?}, and Dovecot finds a mailbox only under the address it signs in with, so nothing can sign in to it; not migrated",
                    account.email
                )));
                continue;
            }
            let send_only = row.flag(5)?;
            if send_only {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{key}: a send-only mailbox in Modoboa; Dovecot refuses it IMAP even to the master user, so its mail is not read; its Sieve scripts are"
                )));
            }
            let limit = row.integer(6)?;
            if limit >= 0 {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{key}: may send at most {limit} messages a day in Modoboa; sending limits are not migrated"
                )));
            }
            users.push((
                User {
                    line: line(id),
                    login: key.as_str().into(),
                    login_forms: smallvec![key.as_str().into()],
                    hash: (!account.hash.is_empty()).then(|| RawHash::new(&account.hash)),
                    quota: u64::try_from(row.integer(4)?)
                        .ok()
                        .filter(|quota| *quota > 0)
                        .and_then(|quota| quota.checked_mul(MIB)),
                    disabled: !account.active || state == DomainState::Disabled,
                    remote: None,
                    address: key,
                },
                account.name.clone(),
                send_only,
            ));
        }
        users.sort_by(|a, b| a.0.address.cmp(&b.0.address));
        self.users.reserve(users.len());
        self.names.reserve(users.len());
        for (user, name, send_only) in users {
            if self
                .users
                .last()
                .is_some_and(|last| last.address == user.address)
            {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{MAILBOXES_TABLE}:{}: {} is listed again; Dovecot signs in only one of them; not migrated",
                    user.line, user.address
                )));
                continue;
            }
            if send_only {
                self.send_only.push(user.address.clone());
            }
            self.names.push(name);
            self.users.push(user);
        }
        Ok(())
    }

    fn senders(&mut self, engine: Engine, output: &[u8]) -> Result<(), SqlError> {
        let ids = MailboxIds::new(&self.users);
        for row in engine.rows::<2>(&SENDERS, output) {
            let row = row?;
            let (id, sender) = (row.integer(0)?, row.text(1)?);
            if let Some(mailbox) = ids.find(id) {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{mailbox}: may send as {sender:?} in Modoboa; sender permissions are not migrated"
                )));
            }
        }
        Ok(())
    }

    fn replies(&mut self, engine: Engine, output: &[u8]) -> Result<(), SqlError> {
        let ids = MailboxIds::new(&self.users);
        for row in engine.rows::<2>(&REPLIES, output) {
            let row = row?;
            if row.flag(1)?
                && let Some(mailbox) = ids.find(row.integer(0)?)
            {
                self.replies.push(mailbox.clone());
            }
        }
        self.replies.sort_unstable();
        self.replies.dedup();
        Ok(())
    }

    fn alias_senders(&mut self) {
        let mut members: Vec<&EmailAddress> = Vec::new();
        let mut list = String::new();
        for alias in &self.postfix.aliases {
            if alias.origin.table != ALIASES_TABLE {
                continue;
            }
            if let (AliasKey::Address(key), [Recipient::Address(target)]) =
                (&alias.key, alias.recipients.as_slice())
                && key != target
                && User::find(&self.users, key).is_none()
                && User::find(&self.users, target).is_some()
            {
                continue;
            }
            members.clear();
            members.extend(
                alias
                    .recipients
                    .iter()
                    .filter_map(|recipient| match recipient {
                        Recipient::Address(address)
                            if !matches!(&alias.key, AliasKey::Address(key) if key == address)
                                && User::find(&self.users, address).is_some() =>
                        {
                            Some(address)
                        }
                        _ => None,
                    }),
            );
            if members.is_empty() {
                continue;
            }
            members.sort_unstable();
            members.dedup();
            list.clear();
            for (index, member) in members.iter().enumerate() {
                if index > 0 {
                    list.push_str(", ");
                }
                list.push_str(member.as_str());
            }
            let key = &alias.key;
            self.postfix.losses.push(match key {
                AliasKey::Domain(_) => Loss::directory(format_args!(
                    "{key}: Modoboa lets the catch-all's mailbox recipients send as any address in the domain ({list}); sender permissions are not migrated"
                )),
                AliasKey::Address(_) | AliasKey::Bare(_) => Loss::directory(format_args!(
                    "{key}: Modoboa lets its mailbox recipients send as it ({list}); sender permissions are not migrated"
                )),
            });
        }
    }

    fn aliases(
        &mut self,
        engine: Engine,
        output: &[u8],
        domains: &Domains,
        recipients: &[(i64, String)],
    ) -> Result<(), SqlError> {
        let table = TABLES[ALIASES_TABLE];
        let mut keys: HashMap<AliasKey, usize> = HashMap::new();
        for row in engine.rows::<5>(&ALIASES, output) {
            let row = row?;
            let (id, raw) = (row.integer(0)?, row.text(1)?);
            let (enabled, internal, expiry) = (row.flag(2)?, row.flag(3)?, row.integer(4)?);
            if !enabled || expiry == EXPIRED || (internal && raw.starts_with('@')) {
                continue;
            }
            let parsed = match raw.strip_prefix('@') {
                Some(domain) => engine
                    .domain_key(domain)
                    .map(|name| (name.clone(), AliasKey::Domain(name))),
                None => engine
                    .address_key(&raw)
                    .map(|address| (address.domain().clone(), AliasKey::Address(address))),
            };
            let Some((domain, key)) = parsed else {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{id}: {raw:?} is neither an address nor a catch-all {KEY_SPELLING}; not migrated"
                )));
                continue;
            };
            match domains.state(&domain) {
                Some(DomainState::Mail)
                    if matches!(key, AliasKey::Domain(_)) && domains.named(&domain).is_none() =>
                {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{table}:{id}: {key} is a catch-all on an alias domain, which this migration does not carry; not migrated"
                    )));
                    continue;
                }
                Some(DomainState::Mail) => {}
                Some(DomainState::Disabled) => continue,
                None => {
                    self.postfix.losses.push(Loss::directory(format_args!(
                        "{table}:{id}: {key} is not in a Modoboa domain this migration reads; not migrated"
                    )));
                    continue;
                }
            }
            if expiry == EXPIRES_LATER {
                self.postfix.losses.push(Loss::directory(format_args!(
                    "{table}:{id}: {key} expires on the source; the target keeps it until it is removed there"
                )));
            }
            let start = recipients.partition_point(|(alias, _)| *alias < id);
            let mut found: SmallVec<[Recipient; 1]> = SmallVec::new();
            for (_, text) in recipients
                .get(start..)
                .unwrap_or_default()
                .iter()
                .take_while(|(alias, _)| *alias == id)
            {
                let recipient = match text.strip_prefix('@') {
                    Some(domain) => DomainName::parse(domain).ok().map(Recipient::Domain),
                    None => EmailAddress::parse(text).ok().map(Recipient::Address),
                };
                match recipient {
                    Some(recipient) => found.push(recipient),
                    None => self.postfix.losses.push(Loss::directory(format_args!(
                        "{table}:{id}: {key} has the invalid recipient {text:?}; it is dropped"
                    ))),
                }
            }
            match keys
                .get(&key)
                .and_then(|index| self.postfix.aliases.get_mut(*index))
            {
                Some(alias) => alias.recipients.extend(found),
                None => {
                    keys.insert(key.clone(), self.postfix.aliases.len());
                    self.postfix.aliases.push(Alias {
                        key,
                        recipients: found,
                        origin: Origin {
                            table: ALIASES_TABLE,
                            line: line(id),
                        },
                    });
                }
            }
        }
        Ok(())
    }
}

struct MailboxIds<'u>(Vec<(u64, &'u EmailAddress)>);

impl<'u> MailboxIds<'u> {
    fn new(users: &'u [User]) -> MailboxIds<'u> {
        let mut ids: Vec<(u64, &EmailAddress)> = users
            .iter()
            .map(|user| (user.line, &user.address))
            .collect();
        ids.sort_unstable_by_key(|(id, _)| *id);
        MailboxIds(ids)
    }

    fn find(&self, id: i64) -> Option<&'u EmailAddress> {
        let id = u64::try_from(id).ok()?;
        self.0
            .binary_search_by_key(&id, |(known, _)| *known)
            .ok()
            .and_then(|index| self.0.get(index))
            .map(|(_, address)| *address)
    }
}

impl Replies {
    fn store(engine: Engine, output: &[u8]) -> Result<Replies, SqlError> {
        let mut store = Replies::Absent;
        for row in engine.rows::<2>(&MIGRATIONS, output) {
            let row = row?;
            let app = row.text(0)?;
            if !hashify::set!(
                app.as_bytes(),
                "autoreply",
                "postfix_autoreply",
                "modoboa_postfix_autoreply"
            ) {
                continue;
            }
            if row.text(1)? == SIEVE_REPLIES {
                return Ok(Replies::Sieve);
            }
            store = Replies::Table;
        }
        Ok(store)
    }
}
