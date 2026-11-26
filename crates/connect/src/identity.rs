/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::borrow::Cow;
use std::fmt::Write;
use std::path::{Path, PathBuf};

use url::{Position, Url};
use vandelay_engine::imap::session::IMAP;
use vandelay_engine::managesieve::session::SIEVE;
use vandelay_engine::net::http::LoggedUrl;
use vandelay_engine::net::stream::{Endpoint, Scheme};

use crate::dovecot::{Userdb, UserdbDriver};
use crate::host::HostAccess;
use crate::imap::Accounts;
use crate::{SourcePlan, SystemId, exchange, iredmail};

#[derive(Debug, Default)]
pub struct Identity(String);

impl Identity {
    pub fn text(mut self, key: &str, value: &str) -> Identity {
        let separator = if self.0.is_empty() { "" } else { ", " };
        let _ = write!(
            self.0,
            "{separator}{key} = {}",
            serde_json::Value::from(value)
        );
        self
    }

    pub fn base_url(self, key: &str, url: &Url) -> Identity {
        self.text(key, &base(url))
    }

    pub fn url(self, key: &str, url: &Url) -> Identity {
        let mut text = base(url);
        if let Some(query) = url.query() {
            let _ = write!(text, "?{query}");
        }
        self.text(key, &text)
    }

    pub fn finish(self) -> Box<str> {
        self.0.into_boxed_str()
    }

    pub fn logged<'a>(identity: &'a str, url_key: &str) -> Cow<'a, str> {
        let Some(rest) = identity
            .strip_prefix(url_key)
            .and_then(|rest| rest.strip_prefix(" = "))
        else {
            return Cow::Borrowed(identity);
        };
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Box<str>>();
        let Some(Ok(url)) = values.next() else {
            return Cow::Borrowed(identity);
        };
        let shown = LoggedUrl(&url).to_string();
        if shown == *url {
            return Cow::Borrowed(identity);
        }
        let mut text = Identity::default().text(url_key, &shown).0;
        text.push_str(rest.get(values.byte_offset()..).unwrap_or_default());
        Cow::Owned(text)
    }

    fn system(system: SystemId) -> Identity {
        Identity::default().text("system", system.name())
    }

    fn mail(self, imap: Option<&Url>, sieve: Option<&Url>) -> Identity {
        self.endpoint("imap", imap, &IMAP)
            .endpoint("sieve", sieve, &SIEVE)
    }

    fn endpoint(self, key: &str, url: Option<&Url>, scheme: &Scheme) -> Identity {
        let Some(url) = url else {
            return self;
        };
        match Endpoint::parse(url.as_str(), scheme) {
            Ok(endpoint) => self.text(
                key,
                &format!("{}://{}:{}", url.scheme(), endpoint.host, endpoint.port),
            ),
            Err(_) => self.text(key, url.scheme()),
        }
    }

    fn host(self, host: Option<&HostAccess>) -> Identity {
        match host {
            Some(HostAccess::Local { root }) => {
                self.text("host.kind", "local").path("host.root", root)
            }
            Some(HostAccess::Ssh { destination, .. }) => self
                .text("host.kind", "ssh")
                .text("host.destination", destination),
            None => self,
        }
    }

    fn path(self, key: &str, path: &Path) -> Identity {
        let path: PathBuf = path.components().collect();
        self.text(key, &path.to_string_lossy())
    }

    fn userdb(self, userdb: &Userdb) -> Identity {
        let identity = self.text("userdb.driver", userdb.driver.name());
        match userdb.driver {
            UserdbDriver::PasswdFile => identity.path("userdb.path", &userdb.path),
            UserdbDriver::Csv => identity,
        }
    }

    fn sql(self, sql: &iredmail::Sql) -> Identity {
        let location = sql.database().location();
        [
            ("sql.dbname", location.dbname),
            ("sql.host", location.host),
            ("sql.port", location.port),
        ]
        .into_iter()
        .fold(
            self.text("sql.engine", sql.engine().name()),
            |identity, (key, value)| match value {
                Some(value) => identity.text(key, value),
                None => identity,
            },
        )
    }
}

impl SourcePlan {
    pub fn identity(&self) -> Box<str> {
        let identity = Identity::system(self.system());
        match self {
            SourcePlan::Imap(plan) => {
                let identity = identity.mail(Some(&plan.imap), plan.sieve.as_ref());
                match &plan.accounts {
                    Accounts::List(_) => identity,
                    Accounts::User(user) => identity.text("user.address", user.address.as_str()),
                }
            }
            SourcePlan::Dovecot(plan) => identity
                .mail(Some(&plan.imap), plan.sieve.as_ref())
                .host(plan.host.as_ref())
                .userdb(&plan.userdb),
            SourcePlan::DockerMailserver(plan) => identity
                .mail(Some(&plan.imap), plan.sieve.as_ref())
                .host(Some(&plan.host))
                .path("config", &plan.config),
            SourcePlan::IRedMail(plan) => {
                let identity = identity
                    .mail(Some(&plan.imap), plan.sieve.as_ref())
                    .host(Some(&plan.host))
                    .sql(&plan.sql);
                match &plan.sogo {
                    Some(sogo) => identity.base_url("sogo.url", &sogo.url),
                    None => identity,
                }
            }
            SourcePlan::Modoboa(plan) => identity
                .mail(Some(&plan.imap), plan.sieve.as_ref())
                .host(Some(&plan.host))
                .sql(&plan.sql),
            SourcePlan::Mailu(plan) => {
                let identity = identity
                    .mail(Some(&plan.imap), plan.sieve.as_ref())
                    .host(plan.host.as_ref());
                match &plan.radicale {
                    Some(radicale) => identity.base_url("radicale", radicale),
                    None => identity,
                }
            }
            SourcePlan::MailInABox(plan) => {
                let identity = identity
                    .base_url("url", &plan.url)
                    .mail(plan.imap.as_ref(), plan.sieve.as_ref())
                    .host(plan.host.as_ref())
                    .path("storage_root", plan.storage_root());
                let explicit = plan
                    .nextcloud
                    .as_ref()
                    .and_then(|nextcloud| nextcloud.url.as_ref());
                match (plan.nextcloud_url(), explicit) {
                    (Ok(Some(nextcloud)), _) => identity.base_url("nextcloud", &nextcloud),
                    (Err(_), Some(nextcloud)) => identity.base_url("nextcloud", nextcloud),
                    (Ok(None) | Err(_), _) => identity,
                }
            }
            SourcePlan::Zimbra(plan) => {
                let identity = identity
                    .base_url("url", &plan.url)
                    .mail(plan.imap.as_ref(), None)
                    .host(plan.host.as_ref());
                match (plan.mail_url(), &plan.mail) {
                    (Ok(mail), _) => identity.base_url("mail", &mail),
                    (Err(_), Some(mail)) => identity.base_url("mail", mail),
                    (Err(_), None) => identity,
                }
            }
            SourcePlan::ExchangeOnPrem(plan) => {
                let identity = identity.base_url("ews", &plan.ews);
                match &plan.accounts {
                    exchange::Accounts::Directory(directory) => identity
                        .base_url("ldap", &directory.url)
                        .text("ldap.base", directory.base.trim()),
                    exchange::Accounts::List(_) => identity,
                }
            }
            SourcePlan::Mailcow(plan) => identity
                .base_url("url", &plan.url)
                .mail(plan.imap.as_ref(), plan.sieve.as_ref())
                .host(plan.host.as_ref()),
            SourcePlan::Microsoft365(plan) => identity.text("tenant", plan.tenant.as_str()),
            SourcePlan::Google(plan) => identity.text("route", plan.route.name()),
            #[cfg(feature = "synthetic")]
            SourcePlan::Synthetic(plan) => identity.text("seed", &plan.seed.to_string()),
        }
        .finish()
    }
}

fn base(url: &Url) -> String {
    let location = url[Position::BeforeHost..Position::AfterPath].trim_end_matches('/');
    format!("{}://{location}", url.scheme())
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/connect/src/identity/tests.rs"]
mod tests;
