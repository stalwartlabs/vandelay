/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};
use smallvec::{SmallVec, smallvec};
use time::Date;
use time::format_description::BorrowedFormatItem;
use time::macros::{date, format_description};
use vandelay_engine::jmap::wire::vacation_response::VacationResponse;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use crate::dovecot::inventory::{Forward, LocalCopy};
use crate::dovecot::opendkim;
use crate::dovecot::passwd::User;
use crate::dovecot::postfix::{Alias, AliasKey, Origin, Postfix, Recipient};
use crate::model::{DkimKey, Loss, LossKind, RawHash};

const USER_TABLE: usize = 0;
const ALIAS_TABLE: usize = 1;
const DOMAIN_TABLE: usize = 2;
const TABLES: [&str; 3] = [
    "config-export user",
    "config-export alias",
    "config-export domain",
];
const CATCH_ALL: &str = "%";
const WILDCARDS: [char; 2] = ['%', '_'];
const KEY_FIX: &str = "export the domain's key again with `flask mailu config-export -j -s -f`";
const FIRST_REPLY_DAY: Date = date!(1900 - 01 - 01);
const LAST_REPLY_DAY: Date = date!(2999 - 12 - 31);
const REPLY_DAY: &[BorrowedFormatItem<'static>] = format_description!("[year]-[month]-[day]");

#[derive(Deserialize)]
struct Document {
    #[serde(default)]
    domain: Vec<DomainRow>,
    #[serde(default)]
    user: Vec<UserRow>,
    #[serde(default)]
    alias: Vec<AliasRow>,
    #[serde(default)]
    relay: Vec<RelayRow>,
}

#[derive(Deserialize)]
struct DomainRow {
    name: Box<str>,
    #[serde(default)]
    alternatives: Vec<Box<str>>,
    #[serde(default)]
    dkim_key: Option<Sensitive>,
}

#[derive(Deserialize)]
struct UserRow {
    email: Box<str>,
    #[serde(default)]
    displayed_name: Option<Box<str>>,
    enabled: bool,
    enable_imap: bool,
    enable_pop: bool,
    quota_bytes: i64,
    #[serde(default)]
    password: Option<Sensitive>,
    forward_enabled: bool,
    forward_destination: Vec<Box<str>>,
    forward_keep: bool,
    reply_enabled: bool,
    #[serde(default)]
    reply_subject: Option<String>,
    #[serde(default)]
    reply_body: Option<String>,
    reply_startdate: Box<str>,
    reply_enddate: Box<str>,
    global_admin: bool,
    allow_spoofing: bool,
    tokens: Vec<IgnoredAny>,
    fetches: Vec<IgnoredAny>,
    manager_of: Vec<IgnoredAny>,
}

#[derive(Deserialize)]
struct AliasRow {
    email: Box<str>,
    #[serde(default)]
    destination: Vec<Box<str>>,
    #[serde(default)]
    wildcard: bool,
}

#[derive(Deserialize)]
struct RelayRow {
    name: Box<str>,
}

struct Sensitive(Zeroizing<String>);

impl<'de> Deserialize<'de> for Sensitive {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Sensitive, D::Error> {
        String::deserialize(deserializer).map(|text| Sensitive(Zeroizing::new(text)))
    }
}

impl Sensitive {
    fn text(&self) -> Option<&str> {
        Some(self.0.as_str()).filter(|text| !text.trim().is_empty())
    }
}

#[derive(Debug)]
pub struct Detail {
    pub name: Option<Box<str>>,
    pub vacation: VacationResponse,
    pub forward: Option<Forward>,
}

#[derive(Debug, Default)]
pub struct Export {
    pub users: Vec<User>,
    pub details: Vec<Detail>,
    pub postfix: Postfix,
    pub keys: Vec<(DomainName, DkimKey)>,
}

impl Export {
    pub fn parse(path: &Path, data: &[u8], selector: &str) -> Result<Export, serde_json::Error> {
        let document: Document = serde_json::from_slice(data)?;
        let mut export = Export {
            postfix: Postfix {
                tables: TABLES.iter().map(PathBuf::from).collect(),
                ..Postfix::default()
            },
            ..Export::default()
        };
        export.domains(path, document.domain, selector);
        export.users(document.user);
        export.aliases(document.alias);
        for relay in document.relay {
            export.lose(format_args!(
                "relayed domain {} is not migrated; set up its relay on the target",
                relay.name
            ));
        }
        Ok(export)
    }

    fn lose(&mut self, detail: fmt::Arguments<'_>) {
        self.lose_as(LossKind::Directory, detail);
    }

    fn lose_as(&mut self, kind: LossKind, detail: fmt::Arguments<'_>) {
        self.postfix.losses.push(Loss::new(kind, detail));
    }

    fn domains(&mut self, path: &Path, rows: Vec<DomainRow>, selector: &str) {
        for (index, row) in (1u64..).zip(rows) {
            let Ok(domain) = DomainName::parse(&row.name) else {
                self.lose(format_args!(
                    "{} {index}: {:?} is not a domain name; not migrated",
                    TABLES[DOMAIN_TABLE], row.name
                ));
                continue;
            };
            for alternative in &row.alternatives {
                let Ok(alternative) = DomainName::parse(alternative) else {
                    self.lose(format_args!(
                        "{} {index}: alternative {alternative:?} of {domain} is not a domain name; not migrated",
                        TABLES[DOMAIN_TABLE]
                    ));
                    continue;
                };
                self.postfix.alias_domains.push(alternative.clone());
                self.postfix.aliases.push(Alias {
                    key: AliasKey::Domain(alternative),
                    recipients: smallvec![Recipient::Domain(domain.clone())],
                    origin: Origin {
                        table: DOMAIN_TABLE,
                        line: index,
                    },
                });
            }
            if let Some(pem) = row.dkim_key.as_ref().and_then(Sensitive::text) {
                match opendkim::private_key(pem.as_bytes()) {
                    Ok((algorithm, private_key)) => self.keys.push((
                        domain.clone(),
                        DkimKey {
                            selector: selector.into(),
                            algorithm,
                            private_key,
                        },
                    )),
                    Err(error) => self.postfix.losses.push(Loss::dkim_uncarried(
                        &domain,
                        selector,
                        format_args!("{}: {error}", path.display()),
                        KEY_FIX,
                    )),
                }
            }
            self.postfix.mailbox_domains.push(domain);
        }
        self.postfix.mailbox_domains.sort_unstable();
        self.postfix.mailbox_domains.dedup();
        self.postfix.alias_domains.sort_unstable();
        self.postfix.alias_domains.dedup();
        self.keys.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.keys.dedup_by(|a, b| a.0 == b.0);
    }

    fn users(&mut self, rows: Vec<UserRow>) {
        let mut users: Vec<(User, Detail)> = Vec::with_capacity(rows.len());
        for (index, mut row) in (1u64..).zip(rows) {
            let Ok(address) = EmailAddress::parse(&row.email) else {
                self.lose(format_args!(
                    "{} {index}: {:?} is not an email address; not migrated",
                    TABLES[USER_TABLE], row.email
                ));
                continue;
            };
            if !row.fetches.is_empty() {
                self.lose(format_args!(
                    "{}: {} fetchmail job(s) have no counterpart on Stalwart; not migrated",
                    address.as_str(),
                    row.fetches.len()
                ));
            }
            if !row.manager_of.is_empty() {
                self.lose(format_args!(
                    "{}: manages {} domain(s) in Mailu; domain managers have no counterpart on Stalwart; not migrated",
                    address.as_str(),
                    row.manager_of.len()
                ));
            }
            if !row.tokens.is_empty() {
                self.lose(format_args!(
                    "{}: {} Mailu authentication token(s) (app passwords) have no counterpart on Stalwart; not migrated; clients that sign in with them need new app passwords",
                    address.as_str(),
                    row.tokens.len()
                ));
            }
            if row.allow_spoofing {
                self.lose(format_args!(
                    "{}: allow_spoofing lets the user send as any address in Mailu; sender permissions are not migrated",
                    address.as_str()
                ));
            }
            if row.global_admin {
                self.lose(format_args!(
                    "{}: global_admin is set in Mailu; administrator rights are not migrated",
                    address.as_str()
                ));
            }
            for (enabled, field, protocol) in [
                (row.enable_imap, "enable_imap", "IMAP"),
                (row.enable_pop, "enable_pop", "POP3"),
            ] {
                if !enabled {
                    self.lose(format_args!(
                        "{}: {field} is false in Mailu, but the restriction is not migrated; {protocol} is open to the account on the target",
                        address.as_str()
                    ));
                }
            }
            let detail = Detail {
                forward: self.forward(&address, &row),
                vacation: self.vacation(&address, &mut row),
                name: row
                    .displayed_name
                    .take()
                    .filter(|name| !name.trim().is_empty()),
            };
            users.push((
                User {
                    line: index,
                    login: address.as_str().into(),
                    login_forms: smallvec![address.as_str().into()],
                    hash: row
                        .password
                        .as_ref()
                        .and_then(Sensitive::text)
                        .map(|hash| RawHash::new(hash.as_bytes())),
                    quota: u64::try_from(row.quota_bytes)
                        .ok()
                        .filter(|quota| *quota > 0),
                    disabled: !row.enabled,
                    remote: None,
                    address,
                },
                detail,
            ));
        }
        users.sort_by(|a, b| a.0.address.cmp(&b.0.address));
        for (user, detail) in users {
            if self
                .users
                .last()
                .is_some_and(|last| last.address == user.address)
            {
                self.lose(format_args!(
                    "{} {}: {} is listed twice; only its first entry is migrated",
                    TABLES[USER_TABLE],
                    user.line,
                    user.address.as_str()
                ));
                continue;
            }
            self.users.push(user);
            self.details.push(detail);
        }
    }

    fn forward(&mut self, address: &EmailAddress, row: &UserRow) -> Option<Forward> {
        if !row.forward_enabled {
            return None;
        }
        let mut copy = if row.forward_keep {
            LocalCopy::Kept
        } else {
            LocalCopy::None
        };
        let mut targets = Vec::with_capacity(row.forward_destination.len());
        for recipient in self.recipients(address.as_str(), &row.forward_destination) {
            if let Recipient::Address(target) = recipient {
                if target == *address {
                    copy = LocalCopy::Kept;
                } else {
                    targets.push(target);
                }
            }
        }
        (!targets.is_empty()).then(|| Forward {
            address: address.clone(),
            targets,
            copy,
        })
    }

    fn vacation(&mut self, address: &EmailAddress, row: &mut UserRow) -> VacationResponse {
        let mut vacation = VacationResponse {
            is_enabled: row.reply_enabled,
            subject: row
                .reply_subject
                .take()
                .filter(|text| !text.trim().is_empty()),
            text_body: row.reply_body.take().filter(|text| !text.trim().is_empty()),
            ..VacationResponse::default()
        };
        let start = self.reply_day(address, "reply_startdate", &row.reply_startdate);
        let end = self.reply_day(address, "reply_enddate", &row.reply_enddate);
        let (Some(start), Some(end)) = (start, end) else {
            vacation.is_enabled = false;
            return vacation;
        };
        vacation.from_date = (start > FIRST_REPLY_DAY).then(|| utc_midnight(start));
        vacation.to_date = (end < LAST_REPLY_DAY)
            .then(|| end.next_day())
            .flatten()
            .map(utc_midnight);
        vacation
    }

    fn reply_day(&mut self, address: &EmailAddress, field: &str, text: &str) -> Option<Date> {
        match Date::parse(text.trim(), REPLY_DAY) {
            Ok(day) => Some(day),
            Err(_) => {
                self.lose_as(
                    LossKind::Setting,
                    format_args!(
                        "{}: {field} {text:?} is not a date; the automatic reply is migrated turned off",
                        address.as_str()
                    ),
                );
                None
            }
        }
    }

    fn recipients(&mut self, key: &str, targets: &[Box<str>]) -> SmallVec<[Recipient; 1]> {
        let mut recipients = SmallVec::with_capacity(targets.len());
        for target in targets {
            match EmailAddress::parse(target.trim()) {
                Ok(address) => recipients.push(Recipient::Address(address)),
                Err(_) => self.lose(format_args!(
                    "{key}: destination {target:?} is not an email address; it is dropped"
                )),
            }
        }
        recipients
    }

    fn aliases(&mut self, rows: Vec<AliasRow>) {
        for (index, row) in (1u64..).zip(rows) {
            let origin = Origin {
                table: ALIAS_TABLE,
                line: index,
            };
            let key = match row.email.rsplit_once('@') {
                Some((CATCH_ALL, domain)) if row.wildcard => match DomainName::parse(domain) {
                    Ok(domain) => AliasKey::Domain(domain),
                    Err(_) => {
                        self.lose(format_args!(
                            "{} {index}: {:?} is not a valid catch-all; not migrated",
                            TABLES[ALIAS_TABLE], row.email
                        ));
                        continue;
                    }
                },
                Some((local, _)) if row.wildcard && local.contains(WILDCARDS) => {
                    self.lose(format_args!(
                        "{} {index}: wildcard alias {} has no counterpart on Stalwart; not migrated",
                        TABLES[ALIAS_TABLE], row.email
                    ));
                    continue;
                }
                _ => match EmailAddress::parse(&row.email) {
                    Ok(address) => AliasKey::Address(address),
                    Err(_) => {
                        self.lose(format_args!(
                            "{} {index}: {:?} is not an email address; not migrated",
                            TABLES[ALIAS_TABLE], row.email
                        ));
                        continue;
                    }
                },
            };
            let recipients = self.recipients(&row.email, &row.destination);
            self.postfix.aliases.push(Alias {
                key,
                recipients,
                origin,
            });
        }
    }
}

fn utc_midnight(day: Date) -> String {
    let mut text = String::with_capacity(20);
    let _ = write!(text, "{day}T00:00:00Z");
    text
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailu/export/tests.rs"]
mod tests;
