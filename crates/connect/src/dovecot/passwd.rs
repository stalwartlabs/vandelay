/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::cell::OnceCell;
use std::fmt::{self, Write as _};
use std::net::{IpAddr, ToSocketAddrs};
use std::path::Path;

use smallvec::SmallVec;
use url::{Host, Url};
use vandelay_engine::imap::session::IMAP;
use vandelay_engine::net::stream::Endpoint;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::secret::HashScheme;

use super::lines;
use crate::model::{Loss, LossKind, PasswordSource, Principal, PrincipalKind, RawHash};

pub const MAX_ENTRIES: usize = 200_000;
const COMMENT: u8 = b'#';
const SEPARATOR: u8 = b':';
const MAX_SHOWN: usize = 64;
const TRUNCATED: char = '\u{2026}';
const FIELDS: usize = 8;
const ALL_MAILBOXES: &str = "*";
const KIB: u64 = 1024;
const UNNAMED_HOST: &str = "an unnamed host";
const UNRESOLVED: &str =
    " did not resolve; rerun discovery after fixing DNS to keep it if it is local";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExtraField {
    Nologin,
    Host,
    Port,
    Destuser,
    Proxy,
    ProxyMaybe,
    User,
    QuotaRule,
    QuotaStorageSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuotaLimit {
    Storage,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PasswdError {
    #[error("more than {MAX_ENTRIES} entries")]
    TooManyEntries,
    #[error("line {line}: the entry is not UTF-8")]
    NotUtf8 { line: u64 },
    #[error("line {line}: {user:?} is not a valid email address")]
    Address { line: u64, user: Box<str> },
    #[error(
        "line {line}: {user:?} has no domain and none can be derived; set default_domain or use a CSV userdb"
    )]
    BareName { line: u64, user: Box<str> },
    #[error(
        "line {line}: {user:?} matches several virtual mailboxes; set default_domain or use a CSV userdb"
    )]
    AmbiguousName { line: u64, user: Box<str> },
    #[error("line {line}: {user:?} is listed more than once")]
    Duplicate { line: u64, user: Box<str> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteForm {
    NologinHost,
    Proxy,
    ProxyMaybe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryLogin<'a> {
    Enabled,
    Disabled,
    Remote {
        form: RemoteForm,
        host: Option<&'a str>,
        target: ProxyTarget,
        nologin: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyTarget {
    Same,
    Port(u16),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Remote {
    pub form: RemoteForm,
    pub host: Option<Box<str>>,
    pub target: ProxyTarget,
}

pub struct SourceHost<'a> {
    host: Option<Host<&'a str>>,
    port: Option<u16>,
    resolved: OnceCell<Option<Box<[IpAddr]>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placement {
    Local,
    Remote,
    Unresolved,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Entry<'a> {
    pub line: u64,
    pub user: &'a str,
    pub password: &'a [u8],
    pub login: EntryLogin<'a>,
    pub rename: Option<&'a str>,
    pub quota: Option<u64>,
}

#[derive(Debug)]
pub struct User {
    pub line: u64,
    pub address: EmailAddress,
    pub login: Box<str>,
    pub login_forms: SmallVec<[Box<str>; 2]>,
    pub hash: Option<RawHash>,
    pub quota: Option<u64>,
    pub disabled: bool,
    pub remote: Option<Remote>,
}

impl fmt::Debug for Entry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("line", &self.line)
            .field("user", &shown(self.user))
            .field("password", &"<redacted>")
            .field("login", &self.login)
            .field("rename", &self.rename)
            .field("quota", &self.quota)
            .finish()
    }
}

fn shown(user: &str) -> Box<str> {
    let head = user
        .split(|c: char| matches!(c, '{' | '$' | ':') || c.is_whitespace() || c.is_control())
        .next()
        .unwrap_or_default();
    let (local, domain) = head.split_once('@').unzip();
    let mut text: String = local.unwrap_or(head).chars().take(MAX_SHOWN).collect();
    if domain.is_some() {
        text.push('@');
    }
    if text.len() < user.len() {
        text.push(TRUNCATED);
    }
    text.into_boxed_str()
}

impl<'a> Entry<'a> {
    pub fn iter(data: &'a [u8]) -> impl Iterator<Item = Result<Entry<'a>, PasswdError>> {
        lines(data).filter_map(|(line, bytes)| Entry::parse(line, bytes).transpose())
    }

    fn parse(line: u64, bytes: &'a [u8]) -> Result<Option<Entry<'a>>, PasswdError> {
        if bytes.trim_ascii().is_empty() || matches!(bytes.first(), Some(&(COMMENT | SEPARATOR))) {
            return Ok(None);
        }
        let utf8 =
            |field: &'a [u8]| str::from_utf8(field).map_err(|_| PasswdError::NotUtf8 { line });
        let mut fields = bytes.splitn(FIELDS, |byte| *byte == SEPARATOR);
        let user = utf8(fields.next().unwrap_or_default())?;
        let password = fields.next().unwrap_or_default();
        let mut entry = Entry {
            line,
            user,
            password,
            login: EntryLogin::Enabled,
            rename: None,
            quota: None,
        };
        let mut nologin = false;
        let mut host = None;
        let mut port = None;
        let mut destuser = None;
        let mut proxy = None;
        for field in utf8(fields.nth(FIELDS - 3).unwrap_or_default())?.split(' ') {
            let (key, value) = field.split_once('=').unwrap_or((field, ""));
            match hashify::map!(key.as_bytes(), ExtraField,
                "nologin" => ExtraField::Nologin,
                "host" => ExtraField::Host,
                "port" => ExtraField::Port,
                "destuser" => ExtraField::Destuser,
                "proxy" => ExtraField::Proxy,
                "proxy_maybe" => ExtraField::ProxyMaybe,
                "user" => ExtraField::User,
                "quota_rule" => ExtraField::QuotaRule,
                "userdb_quota_rule" => ExtraField::QuotaRule,
                "quota_storage_size" => ExtraField::QuotaStorageSize,
                "userdb_quota_storage_size" => ExtraField::QuotaStorageSize,
            ) {
                Some(ExtraField::Nologin) => nologin = true,
                Some(ExtraField::Host) => host = Some(value).filter(|host| !host.is_empty()),
                Some(ExtraField::Port) => port = Some(value),
                Some(ExtraField::Destuser) => destuser = Some(value),
                Some(ExtraField::Proxy) => proxy = proxy.or(Some(RemoteForm::Proxy)),
                Some(ExtraField::ProxyMaybe) => proxy = Some(RemoteForm::ProxyMaybe),
                Some(ExtraField::User) if !value.is_empty() => entry.rename = Some(value),
                Some(ExtraField::QuotaRule) => entry.quota = quota_rule(value).or(entry.quota),
                Some(ExtraField::QuotaStorageSize) => {
                    entry.quota = size(value, 1).filter(|bytes| *bytes > 0).or(entry.quota);
                }
                _ => {}
            }
        }
        let target = match (port, destuser) {
            (_, Some(destuser)) if destuser != user => ProxyTarget::Other,
            (None, _) => ProxyTarget::Same,
            (Some(port), _) => port.parse().map_or(ProxyTarget::Other, ProxyTarget::Port),
        };
        entry.login = match (proxy, nologin, host) {
            (Some(form), nologin, host) => EntryLogin::Remote {
                form,
                host,
                target,
                nologin,
            },
            (None, true, Some(host)) => EntryLogin::Remote {
                form: RemoteForm::NologinHost,
                host: Some(host),
                target,
                nologin: true,
            },
            (None, true, None) => EntryLogin::Disabled,
            (None, false, _) => EntryLogin::Enabled,
        };
        Ok(Some(entry))
    }

    fn identity(&self) -> &'a str {
        self.rename.unwrap_or(self.user)
    }
}

impl RemoteForm {
    pub const fn as_str(self) -> &'static str {
        match self {
            RemoteForm::NologinHost => "nologin+host",
            RemoteForm::Proxy => "proxy",
            RemoteForm::ProxyMaybe => "proxy_maybe",
        }
    }
}

impl<'a> SourceHost<'a> {
    pub fn of(url: &'a Url) -> SourceHost<'a> {
        SourceHost {
            host: url.host().map(|host| match host {
                Host::Domain(name) => Host::Domain(without_root(name)),
                literal => literal,
            }),
            port: Endpoint::parse(url.as_str(), &IMAP)
                .ok()
                .map(|endpoint| endpoint.port),
            resolved: OnceCell::new(),
        }
    }

    fn place(&self, host: &str) -> Placement {
        let host = without_root(host);
        let literal = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host)
            .parse::<IpAddr>()
            .map(|ip| ip.to_canonical());
        let local = match (&self.host, literal) {
            (Some(Host::Domain(name)), _) if name.eq_ignore_ascii_case(host) => true,
            (Some(Host::Domain(name)), Ok(ip)) => match self.resolved(name) {
                Some(addresses) => addresses.contains(&ip),
                None => return Placement::Unresolved,
            },
            (Some(Host::Ipv4(address)), Ok(ip)) => ip == IpAddr::V4(*address),
            (Some(Host::Ipv6(address)), Ok(ip)) => ip == IpAddr::V6(*address).to_canonical(),
            _ => false,
        };
        if local {
            Placement::Local
        } else {
            Placement::Remote
        }
    }

    fn resolved(&self, name: &str) -> Option<&[IpAddr]> {
        self.resolved
            .get_or_init(|| {
                let addresses: Box<[IpAddr]> = (name, 0)
                    .to_socket_addrs()
                    .ok()?
                    .map(|address| address.ip().to_canonical())
                    .collect();
                (!addresses.is_empty()).then_some(addresses)
            })
            .as_deref()
    }

    fn name(&self) -> Option<&str> {
        match &self.host {
            Some(Host::Domain(name)) => Some(name),
            _ => None,
        }
    }
}

impl Remote {
    fn place(&self, source: &SourceHost<'_>) -> Placement {
        match (self.form, self.host.as_deref(), self.target) {
            (RemoteForm::ProxyMaybe, Some(host), ProxyTarget::Same) => source.place(host),
            (RemoteForm::ProxyMaybe, Some(host), ProxyTarget::Port(port))
                if source.port == Some(port) =>
            {
                source.place(host)
            }
            _ => Placement::Remote,
        }
    }
}

fn without_root(host: &str) -> &str {
    host.strip_suffix('.').unwrap_or(host)
}

fn quota_rule(rule: &str) -> Option<u64> {
    let (mailbox, limits) = rule.split_once(':')?;
    if mailbox != ALL_MAILBOXES {
        return None;
    }
    limits.split(':').find_map(|limit| {
        let (key, value) = limit.split_once('=')?;
        let unit = match hashify::map!(key.as_bytes(), QuotaLimit,
            "storage" => QuotaLimit::Storage,
            "bytes" => QuotaLimit::Bytes,
        )? {
            QuotaLimit::Storage => KIB,
            QuotaLimit::Bytes => 1,
        };
        size(value, unit).filter(|bytes| *bytes > 0)
    })
}

fn size(value: &str, unit: u64) -> Option<u64> {
    let number = value.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let suffix = value.strip_prefix(number)?;
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let multiplier = match suffix {
        "" => unit,
        _ => *hashify::map_ignore_case!(suffix.as_bytes(), u64,
            "b" => 1,
            "k" => KIB,
            "kb" => KIB,
            "ki" => KIB,
            "kib" => KIB,
            "m" => KIB * KIB,
            "mb" => KIB * KIB,
            "mi" => KIB * KIB,
            "mib" => KIB * KIB,
            "g" => KIB * KIB * KIB,
            "gb" => KIB * KIB * KIB,
            "gi" => KIB * KIB * KIB,
            "gib" => KIB * KIB * KIB,
            "t" => KIB * KIB * KIB * KIB,
            "tb" => KIB * KIB * KIB * KIB,
            "ti" => KIB * KIB * KIB * KIB,
            "tib" => KIB * KIB * KIB * KIB,
        )?,
    };
    number.parse::<u64>().ok()?.checked_mul(multiplier)
}

pub struct BareNames<'a> {
    pub mailboxes: &'a [EmailAddress],
    pub default_domain: Option<&'a DomainName>,
    pub fallback_domain: Option<&'a DomainName>,
}

impl BareNames<'_> {
    fn resolve(&self, line: u64, name: &str) -> Result<EmailAddress, PasswdError> {
        let name = match name.bytes().any(|byte| byte.is_ascii_uppercase()) {
            true => Cow::Owned(name.to_ascii_lowercase()),
            false => Cow::Borrowed(name),
        };
        let name = &*name;
        let start = self
            .mailboxes
            .partition_point(|mailbox| mailbox.local() < name);
        let mut matches = self
            .mailboxes
            .get(start..)
            .unwrap_or_default()
            .iter()
            .take_while(|mailbox| mailbox.local() == name);
        match (matches.next(), matches.next()) {
            (Some(address), None) => return Ok(address.clone()),
            (Some(_), Some(_)) => {
                return Err(PasswdError::AmbiguousName {
                    line,
                    user: shown(name),
                });
            }
            (None, _) => {}
        }
        let domain = self
            .default_domain
            .or(self.fallback_domain)
            .ok_or_else(|| PasswdError::BareName {
                line,
                user: shown(name),
            })?;
        let mut address = String::with_capacity(name.len() + 1 + domain.as_str().len());
        address.push_str(name);
        address.push('@');
        address.push_str(domain.as_str());
        EmailAddress::parse(&address).map_err(|_| PasswdError::Address {
            line,
            user: shown(name),
        })
    }
}

impl User {
    pub fn parse_all(data: &[u8], bare: &BareNames<'_>) -> Result<Vec<User>, PasswdError> {
        let mut entries = Entry::iter(data)
            .take(MAX_ENTRIES + 1)
            .collect::<Result<Vec<_>, _>>()?;
        if entries.len() > MAX_ENTRIES {
            return Err(PasswdError::TooManyEntries);
        }
        entries.sort_unstable_by(|a, b| {
            (a.identity(), a.rename.is_some(), a.line).cmp(&(
                b.identity(),
                b.rename.is_some(),
                b.line,
            ))
        });
        let mut users: Vec<User> = Vec::with_capacity(entries.len());
        let mut current = None;
        for entry in &entries {
            let user = match users.last_mut() {
                Some(user) if current == Some(entry.identity()) => user,
                _ => {
                    current = Some(entry.identity());
                    users.push(User::from_entry(entry, bare)?);
                    continue;
                }
            };
            if entry.rename.is_none() {
                return Err(PasswdError::Duplicate {
                    line: entry.line,
                    user: shown(entry.user),
                });
            }
            user.add_login_form(entry.user);
            user.quota = user.quota.or(entry.quota);
            if user.hash.is_none() && !entry.password.is_empty() {
                user.hash = Some(RawHash::new(entry.password));
            }
        }
        users.sort_unstable_by(|a, b| a.address.cmp(&b.address));
        for pair in users.windows(2) {
            if let [first, second] = pair
                && first.address == second.address
            {
                return Err(PasswdError::Duplicate {
                    line: first.line.max(second.line),
                    user: shown(second.address.as_str()),
                });
            }
        }
        Ok(users)
    }

    fn from_entry(entry: &Entry<'_>, bare: &BareNames<'_>) -> Result<User, PasswdError> {
        let identity = entry.identity();
        let address = if identity.contains('@') {
            EmailAddress::parse(identity).map_err(|_| PasswdError::Address {
                line: entry.line,
                user: shown(identity),
            })?
        } else {
            bare.resolve(entry.line, identity)?
        };
        let mut user = User {
            line: entry.line,
            login: entry.user.into(),
            login_forms: SmallVec::new(),
            hash: (!entry.password.is_empty()).then(|| RawHash::new(entry.password)),
            quota: entry.quota,
            disabled: false,
            remote: None,
            address,
        };
        match (entry.rename, entry.login) {
            (Some(_), _) | (None, EntryLogin::Enabled) => {}
            (None, EntryLogin::Disabled) => user.disabled = true,
            (
                None,
                EntryLogin::Remote {
                    form,
                    host,
                    target,
                    nologin,
                },
            ) => {
                user.disabled = nologin;
                user.remote = Some(Remote {
                    form,
                    host: host.map(Box::from),
                    target,
                });
            }
        }
        user.login_forms.push(user.address.as_str().into());
        user.add_login_form(identity);
        user.add_login_form(entry.user);
        Ok(user)
    }

    fn add_login_form(&mut self, form: &str) {
        if !self.login_forms.iter().any(|known| **known == *form) {
            self.login_forms.push(form.into());
        }
    }

    pub fn principal(&self) -> Principal {
        Principal {
            login_forms: self.login_forms.clone(),
            quota: self.quota,
            disabled: self.disabled,
            password: match &self.hash {
                Some(hash) => PasswordSource::Hash {
                    scheme: HashScheme::of(hash.expose()),
                },
                None => PasswordSource::None,
            },
            ..Principal::new(PrincipalKind::User, self.address.clone())
        }
    }

    pub fn remote_loss(&self, source: &SourceHost<'_>, path: &Path) -> Option<Loss> {
        let remote = self.remote.as_ref()?;
        let placement = remote.place(source);
        if placement == Placement::Local {
            return None;
        }
        let mut detail = format!(
            "{}: mailbox on {} (Dovecot {}, {}:{}); migrate it from that server",
            self.address.as_str(),
            remote.host.as_deref().unwrap_or(UNNAMED_HOST),
            remote.form.as_str(),
            path.display(),
            self.line
        );
        if let (Placement::Unresolved, Some(name)) = (placement, source.name()) {
            let _ = write!(detail, "; the source host {name}{UNRESOLVED}");
        }
        Some(Loss {
            kind: LossKind::Directory,
            detail: detail.into(),
        })
    }

    pub fn position(users: &[User], address: &EmailAddress) -> Option<usize> {
        users
            .binary_search_by(|user| user.address.cmp(address))
            .ok()
    }

    pub fn find<'u>(users: &'u [User], address: &EmailAddress) -> Option<&'u User> {
        User::position(users, address).and_then(|index| users.get(index))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/dovecot/passwd/tests.rs"]
mod tests;
