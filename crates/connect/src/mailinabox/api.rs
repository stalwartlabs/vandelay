/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde::de::IgnoredAny;
use smallvec::{SmallVec, smallvec};
use url::Host;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use super::store::{DKIM_KEY, DKIM_SELECTOR, Hashes};
use crate::dovecot::OpendkimError;
use crate::dovecot::inventory::{Directory, UsedSizes};
use crate::dovecot::passwd::User;
use crate::dovecot::postfix::{Alias, AliasKey, Origin, Postfix, Recipient};
use crate::host::Absence;
use crate::model::Loss;

pub const USERS: &str = "mail/users";
pub const ALIASES: &str = "mail/aliases";
pub const DOMAINS: &str = "mail/domains";

const KIB_SHIFT: u32 = 10;
const MIB_SHIFT: u32 = 20;
const GIB_SHIFT: u32 = 30;
const TIB_SHIFT: u32 = 40;
const MAX_SIZE_DIGITS: usize = 8;
const DKIM_NO_HOST: &str = "the key file is readable only through host access";
const DKIM_FIX: &str = "add `source.host` so the key is read from the storage root";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DkimReach<'a> {
    NoHost,
    Readable,
    Absent(&'a Path, Absence),
    Unusable(&'a Path, OpendkimError),
}

#[derive(Debug, Clone, Deserialize)]
pub struct DomainUsers {
    pub domain: Box<str>,
    #[serde(default)]
    pub users: Vec<UserRow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserRow {
    pub email: Box<str>,
    #[serde(default)]
    pub status: UserStatus,
    #[serde(default)]
    pub quota: Option<Box<str>>,
    #[serde(default)]
    pub box_size: Option<Reported>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Reported {
    Text(Box<str>),
    Other(IgnoredAny),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UserStatus {
    Active,
    Inactive,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DomainAliases {
    pub domain: Box<str>,
    #[serde(default)]
    pub aliases: Vec<AliasRow>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AliasRow {
    pub address: Box<str>,
    #[serde(default)]
    pub forwards_to: Vec<Box<str>>,
    #[serde(default)]
    pub permitted_senders: Option<Vec<Box<str>>>,
    #[serde(default)]
    pub auto: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Listing {
    pub users: Vec<UserRow>,
    pub aliases: Vec<AliasRow>,
    pub domains: Vec<Box<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Quota {
    Unlimited,
    Bytes(u64),
}

impl Quota {
    pub fn parse(text: &str) -> Option<Quota> {
        let (digits, shift) = match text.as_bytes().split_last()? {
            (b'M', digits) => (digits, MIB_SHIFT),
            (b'G', digits) => (digits, GIB_SHIFT),
            _ => (text.as_bytes(), 0),
        };
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        match str::from_utf8(digits)
            .ok()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1 << shift)?
        {
            0 => Some(Quota::Unlimited),
            bytes => Some(Quota::Bytes(bytes)),
        }
    }

    pub const fn bytes(self) -> Option<u64> {
        match self {
            Quota::Unlimited => None,
            Quota::Bytes(bytes) => Some(bytes),
        }
    }
}

pub fn quota_bytes(text: &str) -> Option<u64> {
    Quota::parse(text).and_then(Quota::bytes)
}

impl Reported {
    pub fn used_bytes(&self) -> Option<u64> {
        let Reported::Text(text) = self else {
            return None;
        };
        let text = text.trim();
        let (number, shift) = match text.as_bytes().last()? {
            b'K' => (text.strip_suffix('K')?, KIB_SHIFT),
            b'M' => (text.strip_suffix('M')?, MIB_SHIFT),
            b'G' => (text.strip_suffix('G')?, GIB_SHIFT),
            b'T' => (text.strip_suffix('T')?, TIB_SHIFT),
            _ => (text, 0),
        };
        let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
        let valid = !whole.is_empty()
            && number.len() <= MAX_SIZE_DIGITS
            && whole
                .bytes()
                .chain(fraction.bytes())
                .all(|byte| byte.is_ascii_digit());
        if !valid {
            return None;
        }
        let bytes = (number.parse::<f64>().ok()? * (1u64 << shift) as f64).round();
        (bytes < u64::MAX as f64).then_some(bytes as u64)
    }
}

fn ascii_address(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let Some((local, domain)) = text.rsplit_once('@') else {
        return Cow::Borrowed(text);
    };
    match Host::parse(domain) {
        Ok(Host::Domain(ascii)) => {
            let mut address = String::with_capacity(local.len() + 1 + ascii.len());
            address.push_str(local);
            address.push('@');
            address.push_str(&ascii);
            Cow::Owned(address)
        }
        _ => Cow::Borrowed(text),
    }
}

impl Listing {
    pub fn parse(users: Vec<DomainUsers>, aliases: Vec<DomainAliases>, domains: &[u8]) -> Listing {
        Listing {
            users: users.into_iter().flat_map(|domain| domain.users).collect(),
            aliases: aliases
                .into_iter()
                .flat_map(|domain| domain.aliases)
                .collect(),
            domains: domains
                .split(|byte| *byte == b'\n')
                .map(<[u8]>::trim_ascii)
                .filter(|line| !line.is_empty())
                .map(|line| String::from_utf8_lossy(line).into())
                .collect(),
        }
    }

    pub fn directory(&self, hashes: Option<&Hashes>, dkim: DkimReach<'_>) -> Directory {
        let mut losses = Vec::new();
        let users = self.accounts(hashes, &mut losses);
        let mut postfix = self.postfix(&users);
        postfix.losses.append(&mut losses);
        let mut directory = Directory::build(&users, Some(postfix), None);
        let inventory = &mut directory.inventory;
        UsedSizes::new(
            self.users
                .iter()
                .filter_map(|row| {
                    let bytes = row.box_size.as_ref()?.used_bytes()?;
                    Some((EmailAddress::parse(&row.email).ok()?, bytes))
                })
                .collect(),
        )
        .fill(&mut inventory.principals);
        match dkim {
            DkimReach::Readable => {
                for domain in &mut inventory.domains {
                    domain.dkim_selectors.push(DKIM_SELECTOR.into());
                }
            }
            DkimReach::NoHost => inventory
                .losses
                .extend(inventory.domains.iter().map(|domain| {
                    Loss::dkim_uncarried(
                        &domain.name,
                        DKIM_SELECTOR,
                        format_args!("{DKIM_NO_HOST}: {DKIM_KEY}"),
                        DKIM_FIX,
                    )
                })),
            DkimReach::Absent(path, absence) => inventory.losses.extend(
                inventory
                    .domains
                    .iter()
                    .map(|domain| Loss::dkim_absent(&domain.name, DKIM_SELECTOR, path, absence)),
            ),
            DkimReach::Unusable(path, error) => inventory.losses.extend(
                inventory
                    .domains
                    .iter()
                    .map(|domain| Loss::dkim_unusable(&domain.name, DKIM_SELECTOR, path, &error)),
            ),
        }
        directory
    }

    fn accounts(&self, hashes: Option<&Hashes>, losses: &mut Vec<Loss>) -> Vec<User> {
        let mut users = Vec::with_capacity(self.users.len());
        for (index, row) in self.users.iter().enumerate() {
            let Ok(address) = EmailAddress::parse(&row.email) else {
                losses.push(Loss::directory(format_args!(
                    "{USERS}: {:?} is not a valid address; not migrated",
                    row.email
                )));
                continue;
            };
            match row.status {
                UserStatus::Active => {}
                UserStatus::Inactive => {
                    losses.push(Loss::directory(format_args!(
                        "{address}: archived mailbox (status inactive); it has no account to sign in to, so its mail is not migrated"
                    )));
                    continue;
                }
                UserStatus::Other => {
                    losses.push(Loss::directory(format_args!(
                        "{address}: the Mail-in-a-Box status is neither active nor inactive; not migrated"
                    )));
                    continue;
                }
            }
            let quota = match row.quota.as_deref() {
                Some(text) => match Quota::parse(text) {
                    Some(quota) => quota.bytes(),
                    None => {
                        losses.push(Loss::directory(format_args!(
                            "{address}: quota {text:?} is not understood; migrated without a quota"
                        )));
                        None
                    }
                },
                None => None,
            };
            users.push(User {
                line: u64::try_from(index).map_or(u64::MAX, |line| line.saturating_add(1)),
                login: address.as_str().into(),
                login_forms: smallvec![address.as_str().into()],
                hash: hashes.and_then(|hashes| hashes.get(&address)).cloned(),
                quota,
                disabled: false,
                remote: None,
                address,
            });
        }
        users.sort_unstable_by(|a, b| a.address.cmp(&b.address));
        users.dedup_by(|a, b| a.address == b.address);
        users
    }

    fn postfix(&self, users: &[User]) -> Postfix {
        let mut postfix = Postfix {
            tables: vec![PathBuf::from(ALIASES)],
            ..Postfix::default()
        };
        postfix.mailbox_domains.reserve(self.domains.len());
        for name in &self.domains {
            match DomainName::parse(name) {
                Ok(domain) => postfix.mailbox_domains.push(domain),
                Err(_) => postfix.losses.push(Loss::directory(format_args!(
                    "{DOMAINS}: {name:?} is not a valid domain name; not migrated"
                ))),
            }
        }
        postfix.mailbox_domains.sort_unstable();
        postfix.mailbox_domains.dedup();
        let occupied = self.occupied_domains();
        let mut automatic = String::new();
        postfix.aliases.reserve(self.aliases.len());
        for (index, row) in self.aliases.iter().enumerate() {
            if row.auto {
                if let Some(AliasKey::Address(address)) =
                    AliasKey::parse(&ascii_address(&row.address))
                    && users
                        .binary_search_by(|user| user.address.cmp(&address))
                        .is_ok()
                {
                    continue;
                }
                automatic.push(' ');
                automatic.push_str(&row.address);
                continue;
            }
            let origin = Origin {
                table: 0,
                line: u64::try_from(index).map_or(u64::MAX, |line| line.saturating_add(1)),
            };
            let Some(key) = AliasKey::parse(&ascii_address(&row.address)) else {
                postfix.lose(
                    origin,
                    format_args!(
                        "{:?} is not a valid alias address; not migrated",
                        row.address
                    ),
                );
                continue;
            };
            let mut recipients = SmallVec::with_capacity(row.forwards_to.len());
            for target in &row.forwards_to {
                match Recipient::parse(&ascii_address(target)) {
                    Some(recipient) => recipients.push(recipient),
                    None => postfix.lose(
                        origin,
                        format_args!(
                            "{key}: forwarding target {target:?} is not a valid address; it is dropped"
                        ),
                    ),
                }
            }
            if let Some(senders) = row
                .permitted_senders
                .as_deref()
                .filter(|senders| !senders.is_empty())
            {
                let mut list = String::new();
                for sender in senders {
                    list.push(' ');
                    list.push_str(sender);
                }
                postfix.lose(
                    origin,
                    format_args!(
                        "{key} limits who may send as it (permitted senders:{list}); the restriction is not migrated"
                    ),
                );
            }
            if let (AliasKey::Domain(from), [Recipient::Domain(to)]) = (&key, recipients.as_slice())
                && from != to
                && occupied.binary_search(from).is_ok()
            {
                postfix.lose(
                    origin,
                    format_args!(
                        "{key} -> @{to}: {from} has its own mailboxes or aliases, which Mail-in-a-Box serves before this row; it may still work on the source, but is refused so that no row takes over another domain; not migrated as an alias domain"
                    ),
                );
                continue;
            }
            postfix.aliases.push(Alias {
                key,
                recipients,
                origin,
            });
        }
        if !automatic.is_empty() {
            postfix.losses.push(Loss::directory(format_args!(
                "Mail-in-a-Box automatic aliases are not migrated:{automatic}; create postmaster and abuse addresses on the target"
            )));
        }
        postfix
    }

    fn occupied_domains(&self) -> Vec<DomainName> {
        let users = self
            .users
            .iter()
            .filter_map(|row| EmailAddress::parse(&row.email).ok());
        let aliases = self
            .aliases
            .iter()
            .filter(|row| !row.auto)
            .filter_map(|row| match AliasKey::parse(&ascii_address(&row.address))? {
                AliasKey::Address(address) => Some(address),
                AliasKey::Domain(_) | AliasKey::Bare(_) => None,
            });
        let mut occupied: Vec<DomainName> = users
            .chain(aliases)
            .map(|address| address.domain().clone())
            .collect();
        occupied.sort_unstable();
        occupied.dedup();
        occupied
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailinabox/api/tests.rs"]
mod tests;
