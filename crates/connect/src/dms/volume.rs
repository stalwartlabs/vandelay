/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};

use vandelay_stalwart::provision::desired::DomainName;
use zeroize::Zeroizing;

use super::rspamd::RspamdError;
use crate::dovecot::lines;
use crate::dovecot::opendkim::OpendkimError;
use crate::dovecot::passwd::User;
use crate::dovecot::postfix::{AliasKey, Postfix, PostfixError, map_entries};
use crate::model::Loss;

pub const ACCOUNTS: &str = "postfix-accounts.cf";
pub const QUOTAS: &str = "dovecot-quotas.cf";
pub const MASTERS: &str = "dovecot-masters.cf";
pub const VIRTUAL: &str = "postfix-virtual.cf";
pub const REGEXP: &str = "postfix-regexp.cf";
pub const LOCAL_ALIASES: &str = "postfix-aliases.cf";
pub const SEND_ACCESS: &str = "postfix-send-access.cf";
pub const RECEIVE_ACCESS: &str = "postfix-receive-access.cf";
pub const OPENDKIM: &str = "opendkim";
pub const KEY_TABLE: &str = "KeyTable";
pub const CONTAINER_CONFIG: &str = "/tmp/docker-mailserver";
pub const CONTAINER_OPENDKIM: &str = "/etc/opendkim";
pub const TRUSTED: [&str; 5] = [ACCOUNTS, MASTERS, QUOTAS, VIRTUAL, OPENDKIM];
pub const USER_SIEVE: &str = ".dovecot.sieve";

const FIELD: u8 = b'|';
const COMMENT: u8 = b'#';
const QUOTA_SEPARATOR: u8 = b':';
const USERDB_SEPARATOR: u8 = b':';
const USERDB_FIELDS: &[u8] = b"::::::";
const QUOTA_FIELD: &[u8] = b" userdb_quota_storage_size=";
const WRITABLE_BY_OTHERS: u32 = 0o022;
const STICKY: u32 = 0o1000;
const ROOT_UID: u32 = 0;
const OCTAL: u32 = 8;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VolumeError {
    #[error(
        "not found; only the FILE account provisioner is supported (for LDAP, list the accounts in a CSV file and use the imap source)"
    )]
    NotFileProvisioner,
    #[error(
        "the master user {0:?} is not listed; create it with `setup dovecot-master add` and restart the container"
    )]
    MasterMissing(Box<str>),
    #[error(
        "not found, so no master user is set; create {0:?} with `setup dovecot-master add` and restart the container"
    )]
    MastersMissing(Box<str>),
    #[error("line {0}: the login is empty")]
    EmptyLogin(u64),
    #[error(
        "is not an absolute path; set config to the host directory mounted at /tmp/docker-mailserver"
    )]
    RelativeConfig,
    #[error(
        "can be written by users other than its owner (group or world writable), so its accounts, hashes and keys cannot be trusted; remove group and other write (`chmod go-w`) or copy the volume to a directory only its owner can write"
    )]
    Writable,
    #[error(
        "is not owned by root but sits in the shared directory {0:?}, so any local user could have created it; move the volume or set config to the real volume directory"
    )]
    Planted(PathBuf),
    #[error("stat printed no owner and mode for this path")]
    Stat,
    #[error("realpath did not print an absolute UTF-8 path")]
    Realpath,
    #[error(
        "resolves outside the config directory through a symbolic link, so it cannot be trusted; replace the link with the file"
    )]
    Escapes,
    #[error(
        "line {0}: the login or the password contains ':', which the Dovecot userdb cannot hold"
    )]
    Colon(u64),
    #[error("{0}")]
    Rspamd(#[from] RspamdError),
    #[error("{0}")]
    Key(OpendkimError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Send,
    Receive,
}

pub struct Quotas<'a>(HashMap<Box<[u8]>, &'a [u8]>);

#[derive(Debug, Clone, Copy)]
struct Mode {
    uid: u32,
    bits: u32,
}

struct Account<'a> {
    login: &'a [u8],
    password: &'a [u8],
    extra: &'a [u8],
}

impl Direction {
    const fn verb(self) -> &'static str {
        match self {
            Direction::Send => "send",
            Direction::Receive => "receive",
        }
    }
}

impl<'a> Quotas<'a> {
    pub fn parse(path: &Path, data: &'a [u8], losses: &mut Vec<Loss>) -> Quotas<'a> {
        let mut quotas = HashMap::new();
        for (number, line) in lines(data) {
            if skipped(line) {
                continue;
            }
            let mut fields = line.split(|byte| *byte == QUOTA_SEPARATOR);
            let (Some(address), Some(size), None) = (fields.next(), fields.next(), fields.next())
            else {
                losses.push(Loss::directory(format_args!(
                    "{}:{number}: not an `address:size` line; no quota is set from it",
                    path.display()
                )));
                continue;
            };
            if size.is_empty() || !size.iter().all(u8::is_ascii_alphanumeric) {
                losses.push(Loss::directory(format_args!(
                    "{}:{number}: the quota {:?} is not a size; the user gets no quota",
                    path.display(),
                    String::from_utf8_lossy(size)
                )));
                continue;
            }
            quotas
                .entry(address.to_ascii_lowercase().into_boxed_slice())
                .or_insert(size);
        }
        Quotas(quotas)
    }

    fn get(&self, login: &[u8], key: &mut Vec<u8>) -> Option<&'a [u8]> {
        key.clear();
        key.extend_from_slice(login);
        key.make_ascii_lowercase();
        self.0.get(key.as_slice()).copied()
    }
}

impl<'a> Account<'a> {
    fn parse(line: u64, bytes: &'a [u8]) -> Result<Option<Account<'a>>, VolumeError> {
        if skipped(bytes) {
            return Ok(None);
        }
        let mut fields = bytes.splitn(3, |byte| *byte == FIELD);
        let account = Account {
            login: fields.next().unwrap_or_default(),
            password: fields.next().unwrap_or_default(),
            extra: fields.next().unwrap_or_default(),
        };
        if account.login.trim_ascii().is_empty() {
            return Err(VolumeError::EmptyLogin(line));
        }
        if account.login.contains(&USERDB_SEPARATOR) || account.password.contains(&USERDB_SEPARATOR)
        {
            return Err(VolumeError::Colon(line));
        }
        Ok(Some(account))
    }

    fn userdb_len(&self, quota: Option<&[u8]>) -> usize {
        self.login.len()
            + 1
            + self.password.len()
            + USERDB_FIELDS.len()
            + self.extra.len()
            + quota.map_or(0, |quota| QUOTA_FIELD.len() + quota.len())
    }
}

fn skipped(line: &[u8]) -> bool {
    let line = line.trim_ascii();
    line.is_empty() || line.first() == Some(&COMMENT)
}

pub fn userdb(accounts: &[u8], quotas: &Quotas<'_>) -> Result<Zeroizing<Vec<u8>>, VolumeError> {
    let mut key = Vec::new();
    let mut len = 0;
    for (line, bytes) in lines(accounts) {
        len += 1;
        if let Some(account) = Account::parse(line, bytes)? {
            len += account.userdb_len(quotas.get(account.login, &mut key));
        }
    }
    let mut userdb = Zeroizing::new(Vec::with_capacity(len));
    for (line, bytes) in lines(accounts) {
        if let Some(account) = Account::parse(line, bytes)? {
            userdb.extend_from_slice(account.login);
            userdb.push(USERDB_SEPARATOR);
            userdb.extend_from_slice(account.password);
            userdb.extend_from_slice(USERDB_FIELDS);
            userdb.extend_from_slice(account.extra);
            if let Some(quota) = quotas.get(account.login, &mut key) {
                userdb.extend_from_slice(QUOTA_FIELD);
                userdb.extend_from_slice(quota);
            }
        }
        userdb.push(b'\n');
    }
    Ok(userdb)
}

pub fn has_master(masters: &[u8], name: &str) -> bool {
    lines(masters).any(|(_, line)| {
        !skipped(line)
            && line
                .split(|byte| *byte == FIELD)
                .next()
                .is_some_and(|login| login.eq_ignore_ascii_case(name.as_bytes()))
    })
}

impl Mode {
    fn parse(line: &[u8]) -> Option<Mode> {
        let (uid, bits) = str::from_utf8(line).ok()?.split_once(' ')?;
        Some(Mode {
            uid: uid.parse().ok()?,
            bits: u32::from_str_radix(bits, OCTAL).ok()?,
        })
    }

    const fn shared(self) -> bool {
        self.bits & WRITABLE_BY_OTHERS != 0
    }

    const fn sticky(self) -> bool {
        self.bits & STICKY != 0
    }
}

pub fn trusted<'p>(
    chain: &[&'p Path],
    files: &[&'p Path],
    stat: &[u8],
) -> Result<(), (&'p Path, VolumeError)> {
    let mut modes = stat.split(|byte| *byte == b'\n').map(Mode::parse);
    let mut child: Option<(&Path, Mode)> = None;
    for path in chain {
        let mode = modes.next().flatten().ok_or((*path, VolumeError::Stat))?;
        if mode.shared() && (child.is_none() || !mode.sticky()) {
            return Err((path, VolumeError::Writable));
        }
        if let Some((entry, entry_mode)) = child
            && mode.shared()
            && entry_mode.uid != ROOT_UID
        {
            return Err((entry, VolumeError::Planted(path.to_path_buf())));
        }
        child = Some((path, mode));
    }
    for path in files {
        let mode = modes.next().flatten().ok_or((*path, VolumeError::Stat))?;
        if mode.shared() {
            return Err((path, VolumeError::Writable));
        }
    }
    Ok(())
}

pub fn resolved(output: &[u8]) -> Option<PathBuf> {
    let path = Path::new(str::from_utf8(output.strip_suffix(b"\n")?).ok()?);
    path.is_absolute().then(|| path.to_path_buf())
}

pub fn unmigrated(name: &[u8]) -> Option<&'static str> {
    hashify::map!(
        name,
        &'static str,
        "before.dovecot.sieve" => "the global Sieve script run before every user's filter is not migrated",
        "after.dovecot.sieve" => "the global Sieve script run after every user's filter is not migrated",
        "sieve-filter" => "the Sieve extprograms filter scripts are not migrated",
        "sieve-pipe" => "the Sieve extprograms pipe scripts are not migrated",
        "fetchmail.cf" => "fetchmail polling of external mailboxes is not migrated; mail from them stops arriving after the switch",
        "getmail" => "getmail polling of external mailboxes is not migrated; mail from them stops arriving after the switch",
        "postfix-relaymap.cf" => "the outbound relay map is not migrated",
        "postfix-sasl-password.cf" => "the relay host credentials are not migrated (the file is not read)",
        "dovecot.cf" => "the Dovecot overrides are not migrated; if they enable ACLs or shared namespaces, shared folders are not discovered",
        "postfix-main.cf" => "the Postfix main.cf overrides are not migrated",
        "postfix-master.cf" => "the Postfix master.cf overrides are not migrated",
    )
    .copied()
}

pub fn sieve_login(name: &[u8]) -> Option<&[u8]> {
    name.strip_suffix(USER_SIEVE.as_bytes())
        .filter(|login| !login.is_empty())
}

pub fn unsupported_lines(path: &Path, data: &[u8], what: &str, losses: &mut Vec<Loss>) {
    for (number, line) in lines(data) {
        if skipped(line) {
            continue;
        }
        losses.push(Loss::directory(format_args!(
            "{}:{number}: {what} {:?} is not migrated",
            path.display(),
            String::from_utf8_lossy(line.trim_ascii())
        )));
    }
}

pub fn listed(names: &[u8], name: &str) -> bool {
    !name.is_empty()
        && names
            .split(|byte| *byte == b'\n')
            .any(|listed| listed == name.as_bytes())
}

pub fn virtual_aliases(
    path: PathBuf,
    data: Option<&[u8]>,
    users: &[User],
) -> Result<Postfix, PostfixError> {
    let mut postfix = Postfix::default();
    if let Some(data) = data {
        let entries = map_entries(&path, data)?;
        postfix.add_alias_table(path, entries, None);
        postfix.first_match_only();
    }
    let mut domains: Vec<DomainName> = users
        .iter()
        .map(|user| user.address.domain().clone())
        .chain(postfix.aliases.iter().filter_map(|alias| match &alias.key {
            AliasKey::Address(address) => Some(address.domain().clone()),
            AliasKey::Domain(domain) => Some(domain.clone()),
            AliasKey::Bare(_) => None,
        }))
        .collect();
    domains.sort_unstable();
    domains.dedup();
    postfix.mailbox_domains = domains;
    Ok(postfix)
}

pub fn restrictions(
    path: &Path,
    data: &[u8],
    direction: Direction,
    losses: &mut Vec<Loss>,
) -> Result<(), PostfixError> {
    for entry in map_entries(path, data)? {
        losses.push(Loss::directory(format_args!(
            "{}:{}: {} has the access action {:?} for mail it may {}; restrictions are not migrated",
            path.display(),
            entry.line,
            entry.key,
            entry.value,
            direction.verb()
        )));
    }
    Ok(())
}

pub fn key_path(config: &Path, path: &Path) -> Option<PathBuf> {
    below(path, CONTAINER_OPENDKIM).map(|relative| config.join(OPENDKIM).join(relative))
}

pub(super) fn below<'p>(path: &'p Path, prefix: &str) -> Option<&'p Path> {
    let relative = path.strip_prefix(prefix).ok()?;
    let mut components = relative.components().peekable();
    components.peek()?;
    components
        .all(|component| matches!(component, Component::Normal(_)))
        .then_some(relative)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dms/volume/tests.rs"]
mod tests;
