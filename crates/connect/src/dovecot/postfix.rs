/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use smallvec::SmallVec;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use super::lines;
use super::passwd::User;
use crate::error::ConnectError;
use crate::model::Loss;

pub const MAX_MAP_ENTRIES: usize = 500_000;
const MAX_EXPANSION_DEPTH: u8 = 8;
const MAX_EXPANSION_STEPS: u32 = 4096;
const MAX_VALUE: usize = 64 << 10;
const COMMENT: u8 = b'#';
const MAIN_CF: &str = "main.cf";
const MYORIGIN: &str = "myorigin";
const MYDESTINATION: &str = "mydestination";
const DECLARED_DOMAIN: &str = "is read as a virtual_alias_domains domain, not as a bare-name alias";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PostfixError {
    #[error("{path}:{line}: the line is not UTF-8")]
    NotUtf8 { path: PathBuf, line: u64 },
    #[error("{path}:{line}: expected `name = value`")]
    Syntax { path: PathBuf, line: u64 },
    #[error("{path}: more than {MAX_MAP_ENTRIES} entries")]
    TooManyEntries { path: PathBuf },
    #[error(
        "{parameter}: the value is longer than {MAX_VALUE} bytes or nests too deeply after expansion"
    )]
    TooLong { parameter: &'static str },
}

pub struct MainCf {
    params: Vec<(Box<str>, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapEntry {
    pub line: u64,
    pub key: Box<str>,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AliasKey {
    Address(EmailAddress),
    Domain(DomainName),
    Bare(Box<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recipient {
    Address(EmailAddress),
    Domain(DomainName),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Alias {
    pub key: AliasKey,
    pub recipients: SmallVec<[Recipient; 1]>,
    pub origin: Origin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Origin {
    pub table: usize,
    pub line: u64,
}

pub struct Located<'p> {
    path: Option<&'p Path>,
    line: u64,
}

enum Parsed {
    Alias(Alias),
    Declaration,
    Lost(String),
}

struct Resolve<'a> {
    origin: Option<&'a DomainName>,
    alias_domains: &'a [DomainName],
}

impl fmt::Display for Located<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.path {
            Some(path) => write!(f, "{}:{}", path.display(), self.line),
            None => write!(f, "line {}", self.line),
        }
    }
}

impl fmt::Display for AliasKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AliasKey::Address(address) => f.write_str(address.as_str()),
            AliasKey::Domain(domain) => write!(f, "@{domain}"),
            AliasKey::Bare(name) => f.write_str(name),
        }
    }
}

#[derive(Debug, Default)]
pub struct Postfix {
    pub mailbox_domains: Vec<DomainName>,
    pub alias_domains: Vec<DomainName>,
    pub mailboxes: Vec<EmailAddress>,
    pub aliases: Vec<Alias>,
    pub fallback_domain: Option<DomainName>,
    pub local_domains: Vec<DomainName>,
    pub tables: Vec<PathBuf>,
    pub losses: Vec<Loss>,
}

pub type Reader<'r> = dyn Fn(&Path) -> Result<Zeroizing<Vec<u8>>, ConnectError> + 'r;

impl MainCf {
    pub fn parse(path: &Path, data: &[u8]) -> Result<MainCf, PostfixError> {
        let mut params: Vec<(Box<str>, String)> = Vec::new();
        for (line, bytes) in lines(data) {
            let trimmed = bytes.trim_ascii();
            if trimmed.is_empty() || trimmed.first() == Some(&COMMENT) {
                continue;
            }
            let text = str::from_utf8(bytes).map_err(|_| PostfixError::NotUtf8 {
                path: path.to_owned(),
                line,
            })?;
            if text.starts_with(char::is_whitespace) {
                let (_, value) = params.last_mut().ok_or_else(|| PostfixError::Syntax {
                    path: path.to_owned(),
                    line,
                })?;
                value.push(' ');
                value.push_str(text.trim());
                continue;
            }
            let (name, value) = text.split_once('=').ok_or_else(|| PostfixError::Syntax {
                path: path.to_owned(),
                line,
            })?;
            params.push((name.trim().into(), value.trim().to_owned()));
        }
        params.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(MainCf { params })
    }

    fn raw(&self, name: &str) -> Option<&str> {
        let end = self.params.partition_point(|(key, _)| **key <= *name);
        end.checked_sub(1)
            .and_then(|last| self.params.get(last))
            .filter(|(key, _)| **key == *name)
            .map(|(_, value)| value.as_str())
            .or_else(|| {
                hashify::map!(name.as_bytes(), &'static str,
                    "myorigin" => "$myhostname",
                    "mydestination" => "$myhostname, localhost.$mydomain, localhost",
                    "virtual_alias_domains" => "$virtual_alias_maps",
                    "virtual_mailbox_domains" => "$virtual_mailbox_maps",
                )
                .copied()
            })
    }

    pub fn get(&self, parameter: &'static str) -> Result<Option<String>, PostfixError> {
        let Some(raw) = self.raw(parameter) else {
            return Ok(None);
        };
        let mut out = String::with_capacity(raw.len());
        let mut steps = MAX_EXPANSION_STEPS;
        self.expand(raw, MAX_EXPANSION_DEPTH, &mut steps, &mut out);
        if out.len() > MAX_VALUE || steps == 0 {
            return Err(PostfixError::TooLong { parameter });
        }
        Ok(Some(out))
    }

    fn expand(&self, mut value: &str, depth: u8, steps: &mut u32, out: &mut String) {
        while let Some((before, after)) = value.split_once('$') {
            out.push_str(before);
            let (name, rest) = match after.as_bytes().first() {
                Some(b'{') => after
                    .get(1..)
                    .and_then(|inner| inner.split_once('}'))
                    .unwrap_or((after, "")),
                Some(b'(') => after
                    .get(1..)
                    .and_then(|inner| inner.split_once(')'))
                    .unwrap_or((after, "")),
                Some(b'$') => {
                    out.push('$');
                    value = after.get(1..).unwrap_or_default();
                    continue;
                }
                _ => {
                    let end = after
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(after.len());
                    after.split_at_checked(end).unwrap_or((after, ""))
                }
            };
            value = rest;
            let Some(left) = steps.checked_sub(1) else {
                return;
            };
            *steps = left;
            if out.len() <= MAX_VALUE
                && let Some(inner) = depth.checked_sub(1).and_then(|_| self.raw(name))
            {
                self.expand(inner, depth - 1, steps, out);
            }
        }
        out.push_str(value);
    }

    fn fallback_domain(&self) -> Result<Option<DomainName>, PostfixError> {
        let Some(mydomain) = self.get("mydomain")? else {
            return Ok(None);
        };
        let Ok(domain) = DomainName::parse(mydomain.trim()) else {
            return Ok(None);
        };
        let listed = self.get(MYDESTINATION)?.is_some_and(|destinations| {
            list_items(&destinations)
                .any(|item| DomainName::parse(item).is_ok_and(|destination| destination == domain))
        });
        Ok(listed.then_some(domain))
    }

    fn domains(
        &self,
        parameter: &'static str,
        read: &Reader<'_>,
        losses: &mut Vec<Loss>,
    ) -> Result<Vec<DomainName>, ConnectError> {
        let Some(value) = self.get(parameter)? else {
            return Ok(Vec::new());
        };
        let mut domains = Vec::new();
        let literal = |item: &str, domains: &mut Vec<DomainName>, losses: &mut Vec<Loss>| {
            match DomainName::parse(item) {
                Ok(domain) => domains.push(domain),
                Err(_) => losses.push(Loss::directory(format_args!(
                    "{parameter}: {item:?} is not a domain name; mail for it is not migrated"
                ))),
            }
        };
        for item in list_items(&value) {
            if item.starts_with('/') {
                let path = Path::new(item);
                let data = read(path)?;
                for (line, bytes) in lines(&data) {
                    let text = str::from_utf8(bytes).map_err(|_| PostfixError::NotUtf8 {
                        path: path.to_owned(),
                        line,
                    })?;
                    let text = text.split_once('#').map_or(text, |(text, _)| text);
                    for item in list_items(text) {
                        literal(item, &mut domains, losses);
                    }
                }
            } else if item.contains(':') {
                let Some(path) = table_source(item) else {
                    losses.push(Loss::directory(format_args!(
                        "{parameter}: the lookup table {item:?} cannot be read; its domains are not migrated"
                    )));
                    continue;
                };
                let data = read(&path)?;
                for entry in map_entries(&path, &data)? {
                    if entry.key.contains('@') || !entry.key.contains('.') {
                        continue;
                    }
                    literal(&entry.key, &mut domains, losses);
                }
            } else {
                literal(item, &mut domains, losses);
            }
        }
        domains.sort_unstable();
        domains.dedup();
        Ok(domains)
    }

    fn tables(
        &self,
        parameter: &'static str,
        read: &Reader<'_>,
        losses: &mut Vec<Loss>,
    ) -> Result<Vec<(PathBuf, Vec<MapEntry>)>, ConnectError> {
        let Some(value) = self.get(parameter)? else {
            return Ok(Vec::new());
        };
        let mut tables = Vec::new();
        for item in list_items(&value) {
            let Some(path) = table_source(item) else {
                losses.push(Loss::directory(format_args!(
                    "{parameter}: the lookup table {item:?} cannot be read; its entries are not migrated"
                )));
                continue;
            };
            let data = read(&path)?;
            let entries = map_entries(&path, &data)?;
            tables.push((path, entries));
        }
        Ok(tables)
    }
}

pub fn list_items(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|c: char| c == ',' || c.is_ascii_whitespace())
        .filter(|item| !item.is_empty())
}

pub fn table_source(item: &str) -> Option<PathBuf> {
    let item = item.strip_prefix("proxy:").unwrap_or(item);
    let (kind, name) = item.split_once(':')?;
    hashify::set!(
        kind.as_bytes(),
        "hash",
        "btree",
        "lmdb",
        "cdb",
        "dbm",
        "sdbm",
        "texthash"
    )
    .then_some(name)
    .filter(|name| name.starts_with('/'))
    .map(PathBuf::from)
}

pub fn map_entries(path: &Path, data: &[u8]) -> Result<Vec<MapEntry>, PostfixError> {
    let mut entries: Vec<MapEntry> = Vec::new();
    for (line, bytes) in lines(data) {
        let trimmed = bytes.trim_ascii();
        if trimmed.is_empty() || trimmed.first() == Some(&COMMENT) {
            continue;
        }
        let text = str::from_utf8(bytes).map_err(|_| PostfixError::NotUtf8 {
            path: path.to_owned(),
            line,
        })?;
        let trimmed = text.trim();
        if text.starts_with(char::is_whitespace) {
            let entry = entries.last_mut().ok_or_else(|| PostfixError::Syntax {
                path: path.to_owned(),
                line,
            })?;
            entry.value.push(' ');
            entry.value.push_str(trimmed);
            continue;
        }
        if entries.len() == MAX_MAP_ENTRIES {
            return Err(PostfixError::TooManyEntries {
                path: path.to_owned(),
            });
        }
        let (key, value) = trimmed
            .split_once(char::is_whitespace)
            .unwrap_or((trimmed, ""));
        entries.push(MapEntry {
            line,
            key: key.to_ascii_lowercase().into(),
            value: value.trim().to_owned(),
        });
    }
    Ok(entries)
}

impl Postfix {
    pub fn read(dir: &Path, read: &Reader<'_>) -> Result<Postfix, ConnectError> {
        let main_path = dir.join(MAIN_CF);
        let main = MainCf::parse(&main_path, &read(&main_path)?)?;
        let mut postfix = Postfix {
            fallback_domain: main.fallback_domain()?,
            ..Postfix::default()
        };
        let losses = &mut postfix.losses;
        postfix.mailbox_domains = main.domains("virtual_mailbox_domains", read, losses)?;
        postfix.alias_domains = main.domains("virtual_alias_domains", read, losses)?;
        let origin = main.domains(MYORIGIN, read, losses)?;
        postfix.local_domains = main.domains(MYDESTINATION, read, losses)?;
        postfix.local_domains.extend(origin.iter().cloned());
        postfix.local_domains.sort_unstable();
        postfix.local_domains.dedup();
        for (path, entries) in main.tables("virtual_mailbox_maps", read, losses)? {
            for entry in entries {
                match EmailAddress::parse(&entry.key) {
                    Ok(address) if !entry.key.starts_with('@') => postfix.mailboxes.push(address),
                    _ => losses.push(Loss::directory(format_args!(
                        "{}:{}: virtual_mailbox_maps key {:?} is not an address; not migrated",
                        path.display(),
                        entry.line,
                        entry.key
                    ))),
                }
            }
        }
        postfix
            .mailboxes
            .sort_unstable_by(|a, b| (a.local(), a.domain()).cmp(&(b.local(), b.domain())));
        postfix.mailboxes.dedup();
        if postfix.mailbox_domains.len() == 1 {
            postfix.fallback_domain = postfix.mailbox_domains.first().cloned();
        } else if !postfix.mailbox_domains.is_empty() {
            postfix.fallback_domain = None;
        }
        for (path, entries) in main.tables("virtual_alias_maps", read, &mut postfix.losses)? {
            postfix.add_alias_table(path, entries, origin.first());
        }
        postfix.first_match_only();
        Ok(postfix)
    }

    pub(crate) fn add_alias_table(
        &mut self,
        path: PathBuf,
        entries: Vec<MapEntry>,
        origin: Option<&DomainName>,
    ) {
        let resolve = Resolve {
            origin,
            alias_domains: &self.alias_domains,
        };
        let table = self.tables.len();
        for entry in entries {
            match Alias::from_entry(table, &entry, &resolve) {
                Parsed::Alias(alias) => self.aliases.push(alias),
                Parsed::Declaration => {}
                Parsed::Lost(reason) => self.losses.push(Loss::directory(format_args!(
                    "{}:{}: virtual_alias_maps key {:?} {reason}; not migrated",
                    path.display(),
                    entry.line,
                    entry.key
                ))),
            }
        }
        self.tables.push(path);
    }

    pub(crate) fn first_match_only(&mut self) {
        let mut first: HashMap<&AliasKey, Origin> = HashMap::with_capacity(self.aliases.len());
        let mut later: Vec<(usize, Origin)> = Vec::new();
        for (index, alias) in self.aliases.iter().enumerate() {
            if let Some(origin) = first.get(&alias.key) {
                later.push((index, *origin));
            } else {
                first.insert(&alias.key, alias.origin);
            }
        }
        drop(first);
        if later.is_empty() {
            return;
        }
        for (index, kept) in &later {
            if let Some(alias) = self.aliases.get(*index) {
                let loss = Loss::directory(format_args!(
                    "{}: {} is listed again; Postfix uses the first match at {}; not migrated",
                    self.located(alias.origin),
                    alias.key,
                    self.located(*kept)
                ));
                self.losses.push(loss);
            }
        }
        let mut dropped = later.iter().map(|(index, _)| *index).peekable();
        let mut index = 0;
        self.aliases.retain(|_| {
            let keep = dropped.next_if_eq(&index).is_none();
            index += 1;
            keep
        });
    }

    pub fn located(&self, origin: Origin) -> Located<'_> {
        Located {
            path: self.tables.get(origin.table).map(PathBuf::as_path),
            line: origin.line,
        }
    }

    pub fn lose(&mut self, origin: Origin, reason: fmt::Arguments<'_>) {
        let loss = self.loss(origin, reason);
        self.losses.push(loss);
    }

    pub(crate) fn loss(&self, origin: Origin, reason: fmt::Arguments<'_>) -> Loss {
        Loss::directory(format_args!("{}: {reason}", self.located(origin)))
    }

    pub(crate) fn known_domains<'a>(&'a self, users: &'a [User]) -> Vec<&'a DomainName> {
        let mut known: Vec<&DomainName> = users
            .iter()
            .map(|user| user.address.domain())
            .chain(&self.mailbox_domains)
            .chain(&self.alias_domains)
            .collect();
        known.sort_unstable();
        known.dedup();
        known
    }
}

impl AliasKey {
    pub fn parse(text: &str) -> Option<AliasKey> {
        match text.strip_prefix('@') {
            Some(domain) => DomainName::parse(domain).ok().map(AliasKey::Domain),
            None => EmailAddress::parse(text).ok().map(AliasKey::Address),
        }
    }
}

impl Recipient {
    pub fn parse(text: &str) -> Option<Recipient> {
        match text.strip_prefix('@') {
            Some(domain) => DomainName::parse(domain).ok().map(Recipient::Domain),
            None => EmailAddress::parse(text).ok().map(Recipient::Address),
        }
    }
}

impl Alias {
    fn from_entry(table: usize, entry: &MapEntry, resolve: &Resolve<'_>) -> Parsed {
        let key = match entry.key.strip_prefix('@') {
            Some(domain) => match DomainName::parse(domain) {
                Ok(domain) => AliasKey::Domain(domain),
                Err(_) => return Parsed::Lost("is not a valid @domain key".into()),
            },
            None if entry.key.contains('@') => match EmailAddress::parse(&entry.key) {
                Ok(address) => AliasKey::Address(address),
                Err(_) => return Parsed::Lost("is not a valid address".into()),
            },
            None if DomainName::parse(&entry.key)
                .is_ok_and(|domain| resolve.alias_domains.contains(&domain)) =>
            {
                return match entry.value.contains('@') {
                    true => Parsed::Lost(DECLARED_DOMAIN.into()),
                    false => Parsed::Declaration,
                };
            }
            None => AliasKey::Bare(entry.key.clone()),
        };
        let mut recipients = SmallVec::new();
        let mut address = String::new();
        for item in list_items(&entry.value) {
            let recipient = match item.contains('@') {
                true => Recipient::parse(item),
                false => {
                    let Some(origin) = resolve.origin else {
                        let mut reason = String::new();
                        let _ = write!(
                            reason,
                            "has the recipient {item:?} without a domain and $myorigin is unknown"
                        );
                        return Parsed::Lost(reason);
                    };
                    address.clear();
                    let _ = write!(address, "{item}@{origin}");
                    EmailAddress::parse(&address).ok().map(Recipient::Address)
                }
            };
            let Some(recipient) = recipient else {
                let mut reason = String::new();
                let _ = write!(reason, "has the invalid recipient {item:?}");
                return Parsed::Lost(reason);
            };
            recipients.push(recipient);
        }
        if recipients.is_empty() {
            return Parsed::Lost("has no recipients".into());
        }
        Parsed::Alias(Alias {
            key,
            recipients,
            origin: Origin {
                table,
                line: entry.line,
            },
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dovecot/postfix/tests.rs"]
mod tests;
