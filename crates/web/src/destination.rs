/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;

use url::Url;
use vandelay_connect::exchange;
use vandelay_connect::plan::SecretSlot;
use vandelay_migrate::flow::fields::FieldId;
use vandelay_migrate::plan::{Plan, SourcePlan};

const SOURCE: &str = "source";
const TARGET: &str = "target";
const PROXY: &str = "proxy";
const ACCOUNTS_PREFIX: &str = "accounts/";
const MICROSOFT: &str = "Microsoft";
const GOOGLE: &str = "Google";
const TOKEN_SEPARATOR: char = '|';
const MAX_HOSTS: usize = 3;
const NO_OTHERS: [Option<&Url>; MAX_HOSTS - 1] = [None; MAX_HOSTS - 1];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination<'a> {
    Hosts { section: &'a str, hosts: Hosts<'a> },
    Unset { section: &'a str },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Hosts<'a> {
    first: &'a str,
    others: [Option<&'a str>; MAX_HOSTS - 1],
}

impl<'a> Hosts<'a> {
    pub fn new(first: &'a str, others: [Option<&'a str>; MAX_HOSTS - 1]) -> Hosts<'a> {
        let mut hosts = Hosts {
            first,
            others: [None; MAX_HOSTS - 1],
        };
        for host in others.into_iter().flatten() {
            if hosts.iter().any(|known| known.eq_ignore_ascii_case(host)) {
                continue;
            }
            if let Some(free) = hosts.others.iter_mut().find(|slot| slot.is_none()) {
                *free = Some(host);
            }
        }
        hosts
    }

    pub fn iter(self) -> impl Iterator<Item = &'a str> {
        iter::once(self.first).chain(self.others.into_iter().flatten())
    }

    fn slots(self) -> impl Iterator<Item = &'a str> {
        iter::once(self.first).chain(self.others.into_iter().map(Option::unwrap_or_default))
    }
}

impl<'a> Destination<'a> {
    pub fn of(plan: Option<&'a Plan>, key: &'a str) -> Destination<'a> {
        let field = FieldId::from_key(key.as_bytes());
        let (section, hosts) = match field {
            Some(FieldId::TargetPassword | FieldId::TargetToken) => (
                TARGET,
                plan.and_then(|plan| plan.target.as_ref())
                    .and_then(|target| Hosts::of_urls(&target.url, NO_OTHERS)),
            ),
            Some(FieldId::ProxyToken) => (
                PROXY,
                plan.and_then(|plan| plan.proxy.as_ref())
                    .and_then(|proxy| Hosts::of_urls(&proxy.admin_url, NO_OTHERS)),
            ),
            Some(
                FieldId::SourceApiKey
                | FieldId::SourceUserPassword
                | FieldId::SourceMasterPassword
                | FieldId::SourceAdminPassword
                | FieldId::SourceClientSecret
                | FieldId::SourceCertificateKey
                | FieldId::SourceServiceAccount,
            ) => (SOURCE, Hosts::of_source(plan, field)),
            None if key.starts_with(ACCOUNTS_PREFIX) => {
                let admin = match plan.and_then(|plan| plan.source.as_ref()) {
                    Some(SourcePlan::MailInABox(miab))
                        if SecretSlot::AccountPassword(&miab.admin).key() == key =>
                    {
                        Some(FieldId::SourceAdminPassword)
                    }
                    _ => None,
                };
                (SOURCE, Hosts::of_source(plan, admin))
            }
            Some(_) | None => (section(key), None),
        };
        match hosts {
            Some(hosts) => Destination::Hosts { section, hosts },
            None => Destination::Unset { section },
        }
    }

    pub fn token(&self) -> String {
        match *self {
            Destination::Hosts { section, hosts } => {
                let len = hosts.iter().map(str::len).sum::<usize>();
                let mut token = String::with_capacity(section.len() + len + MAX_HOSTS);
                token.push_str(section);
                for host in hosts.slots() {
                    token.push(TOKEN_SEPARATOR);
                    token.push_str(host);
                }
                token
            }
            Destination::Unset { section } => section.to_owned(),
        }
    }
}

impl<'a> Hosts<'a> {
    fn of_source(plan: Option<&'a Plan>, field: Option<FieldId>) -> Option<Hosts<'a>> {
        match plan?.source.as_ref()? {
            SourcePlan::Imap(plan) => Hosts::of_urls(&plan.imap, [plan.sieve.as_ref(), None]),
            SourcePlan::Dovecot(plan) => Hosts::of_urls(&plan.imap, [plan.sieve.as_ref(), None]),
            SourcePlan::DockerMailserver(plan) => {
                Hosts::of_urls(&plan.imap, [plan.sieve.as_ref(), None])
            }
            SourcePlan::IRedMail(plan) => Hosts::of_urls(&plan.imap, [plan.sieve.as_ref(), None]),
            SourcePlan::Modoboa(plan) => Hosts::of_urls(&plan.imap, [plan.sieve.as_ref(), None]),
            SourcePlan::Mailu(plan) => Hosts::of_urls(&plan.imap, [plan.sieve.as_ref(), None]),
            SourcePlan::MailInABox(plan) if field == Some(FieldId::SourceAdminPassword) => {
                Hosts::of_urls(&plan.url, NO_OTHERS)
            }
            SourcePlan::MailInABox(plan) => Hosts::of_urls(
                plan.imap.as_ref().unwrap_or(&plan.url),
                [
                    Some(plan.sieve.as_ref().unwrap_or(&plan.url)),
                    plan.nextcloud.as_ref().map(|_| &plan.url),
                ],
            ),
            SourcePlan::Zimbra(plan) => Hosts::of_urls(
                &plan.url,
                [
                    plan.mail.as_ref(),
                    Some(plan.imap.as_ref().unwrap_or(&plan.url)),
                ],
            ),
            SourcePlan::ExchangeOnPrem(plan) => match &plan.accounts {
                exchange::Accounts::Directory(directory) => {
                    Hosts::of_urls(&plan.ews, [Some(&directory.url), None])
                }
                exchange::Accounts::List(_) => Hosts::of_urls(&plan.ews, NO_OTHERS),
            },
            SourcePlan::Mailcow(plan) if field == Some(FieldId::SourceApiKey) => {
                Hosts::of_urls(&plan.url, NO_OTHERS)
            }
            SourcePlan::Mailcow(plan) => Hosts::of_urls(
                plan.imap.as_ref().unwrap_or(&plan.url),
                [plan.sieve.as_ref(), None],
            ),
            SourcePlan::Microsoft365(_) => Some(Hosts::new(MICROSOFT, [None; MAX_HOSTS - 1])),
            SourcePlan::Google(_) => Some(Hosts::new(GOOGLE, [None; MAX_HOSTS - 1])),
            #[cfg(feature = "synthetic")]
            SourcePlan::Synthetic(_) => None,
        }
    }

    fn of_urls(first: &'a Url, others: [Option<&'a Url>; MAX_HOSTS - 1]) -> Option<Hosts<'a>> {
        Some(Hosts::new(
            first.host_str()?,
            others.map(|other| other.and_then(Url::host_str)),
        ))
    }
}

fn section(key: &str) -> &str {
    key.split_once('.').map_or(key, |(section, _)| section)
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/destination/tests.rs"]
mod tests;
