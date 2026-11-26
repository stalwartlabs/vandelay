/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::Write as _;

use encodify::base64::STANDARD;
use pwhash::bcrypt::{self, BcryptSetup, BcryptVariant};
use pwhash::sha512_crypt;
use sha2::{Digest, Sha512};
use smallvec::{SmallVec, smallvec};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use vandelay_stalwart::secret::HashScheme;
use zeroize::Zeroizing;

use super::Plan;
use super::rng::{Rng, Stream};
use crate::dms::rspamd;
use crate::error::ConnectError;
use crate::model::{DkimKey, Domain, Inventory, PasswordSource, Principal, PrincipalKind, RawHash};

pub const DKIM_SELECTOR: &str = "synthetic";
const DOMAIN_PREFIX: &str = "synthetic";
const DOMAIN_SUFFIX: &str = ".test";
const SALT_CHARS: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const BCRYPT_COST: u32 = 5;
const SHA512_CRYPT_SALT: usize = 16;
const BCRYPT_SALT: usize = 22;
const SSHA512_SALT: usize = 8;
const ALIAS_PERCENT: u64 = 10;
const QUOTA_PERCENT: u64 = 50;
const GIB: u64 = 1 << 30;
const MAX_QUOTA_GIB: u64 = 10;
const MIN_LIST_MEMBERS: u64 = 2;
const MAX_LIST_MEMBERS: u64 = 20;
const SCHEMES: [Scheme; 4] = [
    Scheme::Ssha512,
    Scheme::Sha512Crypt,
    Scheme::Bcrypt,
    Scheme::Plain,
];
const NAMES: &[&str] = &[
    "Alex", "Sam", "Robin", "Kim", "Jordan", "Taylor", "Morgan", "Casey",
];
const UNICODE_NAMES: &[&str] = &[
    "Zoë Ångström",
    "José Núñez",
    "Jürgen Weiß",
    "Łukasz Żółw",
    "Søren Ørsted",
    "李小龍",
    "Ελένη Παπαδοπούλου",
    "Дмитрий Иванов",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    Ssha512,
    Sha512Crypt,
    Bcrypt,
    Plain,
}

impl Scheme {
    const fn hash_scheme(self) -> HashScheme {
        match self {
            Scheme::Ssha512 => HashScheme::Ssha512,
            Scheme::Sha512Crypt => HashScheme::Sha512Crypt,
            Scheme::Bcrypt => HashScheme::Bcrypt,
            Scheme::Plain => HashScheme::Plain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mailbox {
    User(Scheme),
    Shared,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub address: EmailAddress,
    pub ordinal: u64,
    pub mailbox: Mailbox,
}

pub struct Directory {
    pub accounts: Vec<Account>,
    pub inventory: Inventory,
}

impl Directory {
    pub fn build(plan: &Plan) -> Result<Directory, ConnectError> {
        let seed = plan.seed;
        let domains = (0..plan.domains.get())
            .map(domain_name)
            .collect::<Result<Vec<_>, _>>()?;
        let mut accounts = Vec::with_capacity(plan.total_accounts());
        let mut principals = Vec::with_capacity(plan.total_accounts() + plan.lists as usize);
        let mut name = String::new();
        for user in 0..u64::from(plan.accounts) {
            let domain = pick_domain(&domains, user).ok_or(ConnectError::SyntheticEmpty)?;
            let address = address(&mut name, "user", user, domain)?;
            let mut rng = Rng::new(seed, Stream::Directory, &[user]);
            let scheme = SCHEMES
                .get(usize::try_from(user % SCHEMES.len() as u64).unwrap_or(0))
                .copied()
                .unwrap_or(Scheme::Plain);
            let display = plan.display_name(&mut rng, user);
            let aliases = if rng.below(100) < ALIAS_PERCENT {
                smallvec![self::address(&mut name, "alias", user, domain)?]
            } else {
                SmallVec::new()
            };
            let quota =
                (rng.below(100) < QUOTA_PERCENT).then(|| rng.between(1, MAX_QUOTA_GIB) * GIB);
            principals.push(Principal {
                display: Some(display),
                aliases,
                quota,
                password: PasswordSource::Hash {
                    scheme: Some(scheme.hash_scheme()),
                },
                ..Principal::new(PrincipalKind::User, address.clone())
            });
            accounts.push(Account {
                address,
                ordinal: user,
                mailbox: Mailbox::User(scheme),
            });
        }
        for shared in 0..u64::from(plan.shared) {
            let domain = pick_domain(&domains, shared).ok_or(ConnectError::SyntheticEmpty)?;
            let address = address(&mut name, "shared", shared, domain)?;
            let ordinal = u64::from(plan.accounts) + shared;
            let mut display = String::new();
            let _ = write!(display, "Shared mailbox {shared}");
            principals.push(Principal {
                display: Some(display.into_boxed_str()),
                ..Principal::new(PrincipalKind::Shared, address.clone())
            });
            accounts.push(Account {
                address,
                ordinal,
                mailbox: Mailbox::Shared,
            });
        }
        let users = accounts.get(..plan.accounts as usize).unwrap_or_default();
        for list in 0..u64::from(plan.lists) {
            let domain = pick_domain(&domains, list).ok_or(ConnectError::SyntheticEmpty)?;
            let address = address(&mut name, "list", list, domain)?;
            let mut rng = Rng::new(seed, Stream::Directory, &[u64::MAX, list]);
            let wanted = rng.between(MIN_LIST_MEMBERS, MAX_LIST_MEMBERS);
            let mut recipients: Vec<EmailAddress> = (0..wanted)
                .filter_map(|_| rng.pick(users))
                .map(|account| account.address.clone())
                .collect();
            recipients.sort_unstable();
            recipients.dedup();
            principals.push(Principal::new(PrincipalKind::List { recipients }, address));
        }
        let catch_all = users.first().map(|account| account.address.clone());
        let mut domains: Vec<Domain> = domains
            .into_iter()
            .enumerate()
            .map(|(index, name)| Domain {
                dkim_selectors: if index < usize::from(plan.signed_domains) {
                    smallvec![DKIM_SELECTOR.into()]
                } else {
                    SmallVec::new()
                },
                catch_all: catch_all
                    .as_ref()
                    .filter(|address| index == 0 && *address.domain() == name)
                    .cloned(),
                ..Domain::new(name)
            })
            .collect();
        domains.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        principals.sort_unstable_by(|a, b| a.address.cmp(&b.address));
        accounts.sort_unstable_by(|a, b| a.address.cmp(&b.address));
        Ok(Directory {
            accounts,
            inventory: Inventory {
                domains,
                principals,
                memberships: Vec::new(),
                losses: Vec::new(),
            },
        })
    }

    pub fn position(&self, address: &EmailAddress) -> Option<usize> {
        self.accounts
            .binary_search_by(|account| account.address.cmp(address))
            .ok()
    }

    pub fn account(&self, address: &EmailAddress) -> Result<&Account, ConnectError> {
        self.position(address)
            .and_then(|index| self.accounts.get(index))
            .ok_or_else(|| ConnectError::UnknownAccount(address.as_str().into()))
    }

    pub fn signed(&self, domain: &DomainName) -> Option<usize> {
        self.inventory
            .domains
            .binary_search_by(|entry| entry.name.cmp(domain))
            .ok()
            .filter(|index| {
                self.inventory
                    .domains
                    .get(*index)
                    .is_some_and(|entry| !entry.dkim_selectors.is_empty())
            })
    }
}

impl Account {
    pub fn password(&self, seed: u64) -> Zeroizing<String> {
        let mut rng = Rng::new(seed, Stream::Account, &[self.ordinal, 0]);
        let mut password = Zeroizing::new(String::with_capacity(28));
        let _ = write!(password, "synthetic-{:016x}", rng.next_u64());
        password
    }

    pub fn hash(&self, seed: u64) -> Result<Option<RawHash>, ConnectError> {
        let Mailbox::User(scheme) = self.mailbox else {
            return Ok(None);
        };
        let password = self.password(seed);
        let mut rng = Rng::new(seed, Stream::Account, &[self.ordinal, 1]);
        let hash = match scheme {
            Scheme::Ssha512 => {
                let mut salt = [0u8; SSHA512_SALT];
                rng.fill(&mut salt);
                let mut digest = Sha512::new();
                digest.update(password.as_bytes());
                digest.update(salt);
                let mut raw = Zeroizing::new(digest.finalize().to_vec());
                raw.extend_from_slice(&salt);
                let mut out = Zeroizing::new(String::from("{SSHA512}"));
                STANDARD.encode_append(raw.as_slice(), &mut *out);
                out
            }
            Scheme::Sha512Crypt => {
                let mut params = String::from("$6$");
                salt_chars(&mut rng, SHA512_CRYPT_SALT, &mut params);
                params.push('$');
                Zeroizing::new(
                    sha512_crypt::hash_with(params.as_str(), password.as_bytes())
                        .map_err(|error| hash_error(self, error))?,
                )
            }
            Scheme::Bcrypt => {
                let mut salt = String::with_capacity(BCRYPT_SALT);
                salt_chars(&mut rng, BCRYPT_SALT, &mut salt);
                let setup = BcryptSetup {
                    salt: Some(&salt),
                    cost: Some(BCRYPT_COST),
                    variant: Some(BcryptVariant::V2b),
                };
                Zeroizing::new(
                    bcrypt::hash_with(setup, password.as_bytes())
                        .map_err(|error| hash_error(self, error))?,
                )
            }
            Scheme::Plain => {
                let mut out = Zeroizing::new(String::from("{PLAIN}"));
                out.push_str(&password);
                out
            }
        };
        Ok(Some(RawHash::new(hash.as_bytes())))
    }
}

pub fn dkim_key(seed: u64, index: usize, domain: &DomainName) -> Result<DkimKey, ConnectError> {
    let mut secret = Zeroizing::new(Rng::bytes32(seed, Stream::Dkim, &[index as u64]));
    let encoded = Zeroizing::new(STANDARD.encode(secret.as_slice()));
    secret.fill(0);
    let (algorithm, private_key) =
        rspamd::private_key(encoded.as_bytes()).map_err(|error| ConnectError::Synthetic {
            what: domain.as_str().into(),
            error: error.to_string().into(),
        })?;
    Ok(DkimKey {
        selector: DKIM_SELECTOR.into(),
        algorithm,
        private_key,
    })
}

fn hash_error(account: &Account, error: pwhash::error::Error) -> ConnectError {
    ConnectError::Synthetic {
        what: account.address.as_str().into(),
        error: error.to_string().into(),
    }
}

fn salt_chars(rng: &mut Rng, len: usize, out: &mut String) {
    out.extend((0..len).filter_map(|_| rng.pick(SALT_CHARS).map(|&byte| char::from(byte))));
}

fn domain_name(index: u16) -> Result<DomainName, ConnectError> {
    let mut name = String::with_capacity(DOMAIN_PREFIX.len() + DOMAIN_SUFFIX.len() + 5);
    let _ = write!(name, "{DOMAIN_PREFIX}{index}{DOMAIN_SUFFIX}");
    DomainName::parse(&name).map_err(|error| ConnectError::Synthetic {
        what: name.into(),
        error: error.to_string().into(),
    })
}

fn pick_domain(domains: &[DomainName], index: u64) -> Option<&DomainName> {
    let position = index.checked_rem(domains.len() as u64)?;
    domains.get(usize::try_from(position).ok()?)
}

fn address(
    buffer: &mut String,
    prefix: &str,
    index: u64,
    domain: &DomainName,
) -> Result<EmailAddress, ConnectError> {
    buffer.clear();
    let _ = write!(buffer, "{prefix}{index:05}@{domain}");
    EmailAddress::parse(buffer).map_err(|error| ConnectError::Synthetic {
        what: buffer.as_str().into(),
        error: error.to_string().into(),
    })
}

impl Plan {
    fn display_name(&self, rng: &mut Rng, index: u64) -> Box<str> {
        let table = if rng.chance(self.unicode) {
            UNICODE_NAMES
        } else {
            NAMES
        };
        let mut display = String::new();
        let _ = write!(
            display,
            "{} {index}",
            rng.pick(table).copied().unwrap_or_default()
        );
        display.into_boxed_str()
    }
}
