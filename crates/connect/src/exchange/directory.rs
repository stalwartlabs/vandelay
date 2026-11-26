/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::fmt::Write as _;
use std::iter::repeat_n;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use url::Url;
use vandelay_engine::error::Error;
use vandelay_engine::net::http::LoggedUrl;
use vandelay_engine::net::ldap::client::{LDAP, LdapClient};
use vandelay_engine::net::ldap::error::LdapError;
use vandelay_engine::net::ldap::filter::{Assertion, Filter};
use vandelay_engine::net::ldap::proto::{Attribute, Entry};
use vandelay_engine::net::stream::{Cleartext, Connector, Endpoint};
use vandelay_engine::net::token::Secret;
use vandelay_engine::rules::ews::LegacyDns;

use super::ExchangeError;
use crate::error::ConnectError;
use crate::model::{Cx, Loss, LossKind};
use crate::plan::TlsTrust;

mod listing;
mod session;

const PAGE: NonZeroU32 = NonZeroU32::MIN.saturating_add(499);
const MAX_RECORDS: usize = 1_000_000;
const MAX_MEMBERS: usize = 1_000_000;
const ACCOUNT_DISABLED: u64 = 2;
const KIB: u64 = 1024;
const ANY_OBJECT: &str = "(objectClass=*)";
const RECIPIENTS: &str = "(|(msExchRecipientTypeDetails=*)(mail=*))";
const DATABASES: &str = "(objectClass=msExchPrivateMDB)";
const KIND: &str = "msExchRecipientTypeDetails";
const DISPLAY_TYPE: &str = "msExchRecipientDisplayType";
const OBJECT_CLASS: &str = "objectClass";
const GROUP_TYPE: &str = "groupType";
const SECURITY_ENABLED: i64 = 0x8000_0000;
const UNIVERSAL: i64 = 0x8;
const REMOTE_MAIL_USER: &str = "6";
const MAIL: &str = "mail";
const PROXIES: &str = "proxyAddresses";
const DISPLAY: &str = "displayName";
const ACCOUNT_CONTROL: &str = "userAccountControl";
const HOME_DATABASE: &str = "homeMDB";
const USE_DEFAULTS: &str = "mDBUseDefaults";
const HARD_LIMIT: &str = "mDBOverHardQuotaLimit";
const CAPACITY: &str = "msExchResourceCapacity";
const MEMBER: &str = "member";
const CONFIGURATION: &str = "configurationNamingContext";
const PARTITIONS: &str = "CN=Partitions,";
const CROSS_REFS: &str = "(objectClass=crossRef)";
const NC_NAME: &str = "nCName";
const SYSTEM_FLAGS: &str = "systemFlags";
const DOMAIN_NC: i64 = 2;
const NO_CONFIGURATION: &str = "the mailbox database limits and the other domains of the forest are not read, so mailboxes that use the database defaults get no quota and recipients in other domains, if there are any, are not listed";
const RECIPIENT_ATTRIBUTES: &[&str] = &[
    KIND,
    MAIL,
    PROXIES,
    DISPLAY,
    ACCOUNT_CONTROL,
    HOME_DATABASE,
    USE_DEFAULTS,
    HARD_LIMIT,
    CAPACITY,
    MEMBER,
    DISPLAY_TYPE,
    OBJECT_CLASS,
    GROUP_TYPE,
];
const RANGE: &str = ";range=";
const SMTP: &str = "smtp:";
const PRIMARY_SMTP: &str = "SMTP:";
const X500_PREFIX: &str = "X500:";
const LEGACY_DN: &str = "legacyExchangeDN";
const ALT_RECIPIENT: &str = "altRecipient";
const GENERIC_FORWARD: &str = "msExchGenericForwardingAddress";
const DELIVER_AND_REDIRECT: &str = "deliverAndRedirect";
const LEGACY_ATTRIBUTES: &[&str] = &[LEGACY_DN, PROXIES, MAIL];
const FORWARD_ATTRIBUTES: &[&str] = &[ALT_RECIPIENT, GENERIC_FORWARD, DELIVER_AND_REDIRECT];
const LEGACY_CHUNK: usize = 64;
const LEGACY_UNREADABLE: &str = "Active Directory could not resolve the recipients the inbox rules name by their Exchange address, so rules that name them are not migrated";
const FORWARD_UNFOUND: &str = "the mailbox is not found by its address under the ldap base, so its forwarding is not read and not migrated; set it again on the target if it has one";
const FORWARD_NO_ADDRESS: &str = "is not migrated, because the forwarding recipient has no email address in Active Directory; set it again on the target";
const FORWARD_NOT_SMTP: &str =
    "is not migrated, because it is not an SMTP address; set it again on the target";
const FORWARD_UNREADABLE: &str =
    "the forwarding of this mailbox is not readable in Active Directory and is not migrated";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Directory {
    pub url: Url,
    pub base: Box<str>,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    User,
    Linked,
    Shared,
    Room,
    Equipment,
    Contact,
    List,
    Security,
    Dynamic,
    PublicFolder,
    System,
    Other(u64),
    Undecided,
    NotRecipient,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    User,
    Contact,
    Group,
    Dynamic,
}

impl Kind {
    fn parse(text: &str) -> Option<Kind> {
        let code = text.parse::<u64>().ok()?;
        Some(match code {
            1 => Kind::User,
            2 => Kind::Linked,
            4 => Kind::Shared,
            16 => Kind::Room,
            32 => Kind::Equipment,
            64 | 128 => Kind::Contact,
            256 | 512 | 268_435_456 => Kind::List,
            1024 => Kind::Security,
            2048 => Kind::Dynamic,
            4096 => Kind::PublicFolder,
            8192 | 16_384 | 4_194_304 | 8_388_608 | 16_777_216 | 33_554_432 | 536_870_912
            | 1_073_741_824 | 68_719_476_736 | 549_755_813_888 | 4_398_046_511_104
            | 70_368_744_177_664 | 140_737_488_355_328 => Kind::System,
            _ => Kind::Other(code),
        })
    }

    fn of(entry: &Entry<'_>) -> Option<Kind> {
        match text(entry, KIND) {
            Some(details) => Kind::parse(details),
            None => Some(Kind::without_details(entry)),
        }
    }

    fn without_details(entry: &Entry<'_>) -> Kind {
        let Some(display) = text(entry, DISPLAY_TYPE) else {
            return Kind::NotRecipient;
        };
        let class = entry.attribute(OBJECT_CLASS).and_then(|attribute| {
            attribute.texts().filter_map(Result::ok).find_map(|class| {
                hashify::map_ignore_case!(
                    class.as_bytes(),
                    Class,
                    "user" => Class::User,
                    "contact" => Class::Contact,
                    "group" => Class::Group,
                    "msExchDynamicDistributionList" => Class::Dynamic,
                )
                .copied()
            })
        });
        match class {
            Some(Class::Group) => match text(entry, GROUP_TYPE).and_then(|t| t.parse::<i64>().ok())
            {
                Some(flags) if flags & SECURITY_ENABLED != 0 && flags & UNIVERSAL != 0 => {
                    Kind::Security
                }
                Some(_) => Kind::List,
                None => Kind::Undecided,
            },
            Some(Class::Contact) => Kind::Contact,
            Some(Class::User) if display == REMOTE_MAIL_USER => Kind::Contact,
            Some(Class::Dynamic) => Kind::Dynamic,
            Some(Class::User) | None => Kind::Undecided,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quota {
    Database,
    Own(Option<u64>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub dn: Box<str>,
    pub kind: Kind,
    pub mail: Option<Box<str>>,
    pub proxies: Vec<Box<str>>,
    pub display: Option<Box<str>>,
    pub disabled: bool,
    pub database: Option<Box<str>>,
    pub quota: Quota,
    pub capacity: Option<u32>,
    pub members: Vec<Box<str>>,
    pub unreadable: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Forward {
    pub address: Box<str>,
    pub keep_copy: bool,
}

#[derive(Debug, Default)]
pub struct Lookup {
    pub legacy: LegacyDns,
    pub forward: Option<Forward>,
}

#[derive(Debug, Default)]
pub struct Listing {
    pub records: Vec<Record>,
    pub databases: HashMap<Box<str>, u64>,
    pub not_recipients: usize,
}

struct Session<'c, 'a> {
    client: LdapClient,
    cx: &'c Cx<'a>,
}

impl Directory {
    pub fn checked(&self) -> Result<(), ExchangeError> {
        let url = &self.url;
        if !matches!(url.scheme(), "ldaps" | "ldap")
            || url.host_str().is_none_or(str::is_empty)
            || !url.username().is_empty()
            || url.password().is_some()
            || !matches!(url.path(), "" | "/")
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ExchangeError::DirectoryUrl(
                LoggedUrl(url.as_str()).to_string().into(),
            ));
        }
        if self.base.trim().is_empty() {
            return Err(ExchangeError::DirectoryBase);
        }
        Ok(())
    }

    pub fn read(
        &self,
        user: &str,
        password: &Secret,
        cx: &Cx<'_>,
        losses: &mut Vec<Loss>,
    ) -> Result<Listing, ConnectError> {
        let mut session = self.session(user, password, cx)?;
        let listing = session.list(&self.base, losses);
        session.client.unbind();
        listing
    }

    pub fn lookup(
        &self,
        user: &str,
        password: &Secret,
        mailbox: &str,
        dns: &[&str],
        cx: &Cx<'_>,
        losses: &mut Vec<Loss>,
    ) -> Result<Lookup, ConnectError> {
        let mut session = self.session(user, password, cx)?;
        let mut found = Lookup::default();
        let outcome = session.lookup_in(&self.base, mailbox, dns, losses, &mut found);
        session.client.unbind();
        outcome.map(|()| found)
    }

    fn session<'c, 'a>(
        &self,
        user: &str,
        password: &Secret,
        cx: &'c Cx<'a>,
    ) -> Result<Session<'c, 'a>, ConnectError> {
        let endpoint = Endpoint::parse(self.url.as_str(), &LDAP)?;
        let connector = Connector::new(&self.tls.policy(&self.url))
            .map_err(|error| failed(LdapError::from(error)))?;
        let mut client =
            LdapClient::connect(&connector, &endpoint, Cleartext::Forbid, cx.logger.clone())
                .map_err(failed)?;
        client.bind(user, password).map_err(|error| {
            if error.is_auth_failed() {
                ConnectError::from(ExchangeError::DirectoryBind)
            } else {
                failed(error)
            }
        })?;
        Ok(Session { client, cx })
    }
}

fn soft(
    outcome: Result<(), LdapError>,
    losses: &mut Vec<Loss>,
    what: &str,
) -> Result<bool, ConnectError> {
    match outcome {
        Ok(()) => Ok(true),
        Err(error @ LdapError::Result { .. }) => {
            let mut detail = String::with_capacity(what.len() + 64);
            let _ = write!(detail, "{what} ({error})");
            losses.push(rule_loss(detail));
            Ok(false)
        }
        Err(error) => Err(failed(error)),
    }
}

fn primary<'a>(entry: &Entry<'a>) -> Option<&'a str> {
    entry
        .attribute(PROXIES)
        .and_then(|proxies| {
            proxies
                .texts()
                .filter_map(Result::ok)
                .find_map(|proxy| proxy.strip_prefix(PRIMARY_SMTP))
        })
        .or_else(|| text(entry, MAIL))
}

pub(super) fn rule_loss(detail: String) -> Loss {
    Loss {
        kind: LossKind::Rule,
        detail: detail.into(),
    }
}

fn equal(attr: &str, value: Vec<u8>) -> Filter {
    Filter::Equal(Assertion {
        attr: attr.into(),
        value,
    })
}

fn legacy_entry(entry: &Entry<'_>, found: &mut LegacyDns) {
    let Some(primary) = primary(entry) else {
        return;
    };
    if let Some(dn) = text(entry, LEGACY_DN) {
        found.insert(dn, primary);
    }
    let proxies = entry
        .attribute(PROXIES)
        .into_iter()
        .flat_map(Attribute::texts);
    for proxy in proxies.filter_map(Result::ok) {
        if let Some((prefix, dn)) = proxy.split_at_checked(X500_PREFIX.len())
            && prefix.eq_ignore_ascii_case(X500_PREFIX)
        {
            found.insert(dn, primary);
        }
    }
}

fn unreadable(
    error: LdapError,
    losses: &mut Vec<Loss>,
    what: &str,
    effect: &str,
) -> Result<(), ConnectError> {
    match error {
        LdapError::Result { .. } => {
            losses.push(Loss::directory(format_args!("{what} ({error}); {effect}")));
            Ok(())
        }
        error => Err(failed(error)),
    }
}

fn outside(base: &str, domains: &[Box<str>], losses: &mut Vec<Loss>) {
    let base = dn_key(base);
    let folded: SmallVec<[Box<str>; 4]> = domains.iter().map(|domain| dn_key(domain)).collect();
    let home = folded
        .iter()
        .filter(|domain| {
            base.strip_suffix(&***domain)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with(','))
        })
        .max_by_key(|domain| domain.len());
    for (domain, key) in domains.iter().zip(&folded) {
        if home != Some(key) {
            losses.push(Loss::directory(format_args!(
                "recipients in the Active Directory domain {domain} are not listed, because a domain controller lists its own domain only; migrate them with a second migration project whose ldap url is a domain controller of that domain and whose base is that domain; if the ldap url is a Global Catalog and the base contains that domain, its recipients are listed already and this line does not apply"
            )));
        }
    }
}

fn failed(error: LdapError) -> ConnectError {
    ConnectError::Engine(Error::from(error))
}

fn collect(attribute: &Attribute<'_>, into: &mut Vec<Box<str>>, unreadable: &mut u32) -> bool {
    for text in attribute.texts() {
        match text {
            Ok(_) if into.len() >= MAX_MEMBERS => return false,
            Ok(text) => into.push(text.into()),
            Err(_) => *unreadable = unreadable.saturating_add(1),
        }
    }
    true
}

fn text<'a>(entry: &Entry<'a>, name: &str) -> Option<&'a str> {
    entry.attribute(name)?.texts().find_map(Result::ok)
}

fn is_member(name: &str) -> bool {
    let attribute = name
        .split_once(';')
        .map_or(name, |(attribute, _)| attribute);
    attribute.eq_ignore_ascii_case(MEMBER)
}

pub fn range_next(name: &str) -> Option<u64> {
    let (_, range) = name.split_once(RANGE)?;
    let (_, high) = range.split_once('-')?;
    high.parse::<u64>().ok()?.checked_add(1)
}

fn kilobytes(text: &str) -> Option<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|&limit| limit > 0)?
        .checked_mul(KIB)
}

fn folded(text: &str) -> Box<str> {
    text.chars()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .into_boxed_str()
}

fn dn_key(dn: &str) -> Box<str> {
    let mut key = String::with_capacity(dn.len());
    let mut spaces = 0usize;
    let mut separated = true;
    let mut escaped = false;
    for ch in dn.chars().flat_map(char::to_lowercase) {
        if escaped {
            escaped = false;
        } else if ch == ' ' {
            spaces += 1;
            continue;
        } else if matches!(ch, ',' | '=') {
            spaces = 0;
            separated = true;
            key.push(ch);
            continue;
        } else if ch == '\\' {
            escaped = true;
        }
        if !separated {
            key.extend(repeat_n(' ', spaces));
        }
        spaces = 0;
        separated = false;
        key.push(ch);
    }
    key.into_boxed_str()
}

fn lowered<'a>(text: &str, buffer: &'a mut String) -> &'a str {
    buffer.clear();
    buffer.extend(text.chars().flat_map(char::to_lowercase));
    buffer
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/exchange/directory/tests.rs"]
mod tests;
