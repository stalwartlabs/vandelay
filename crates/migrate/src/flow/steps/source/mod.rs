/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use url::Url;
use vandelay_connect::dms::rspamd;
use vandelay_connect::dovecot::{self, Userdb, UserdbDriver};
use vandelay_connect::google::Route;
use vandelay_connect::iredmail::{Database, Engine};
use vandelay_connect::microsoft::{AppCredentialRef, CertificateRef, ClientId, Tenant};
use vandelay_connect::plan::{Cleartext, HostAccessPlan, MasterForm, SecretRef, TlsTrust};
use vandelay_connect::{SourcePlan, SystemId, exchange, imap, mailu, modoboa};
use vandelay_engine::net::tls::CertFingerprint;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

use crate::flow::error::FieldError;
use crate::flow::fields::FieldId;
use crate::flow::msg::{Arg, Msg};
use crate::flow::value::Value;
use crate::flow::view::{Issue, Level};
use crate::plan::Plan;

mod build;
mod choice;

use self::choice::PostfixDir;
pub use self::choice::{
    CLEARTEXT, GOOGLE_ROUTES, HOST_KINDS, HostKind, SQL_ENGINES, SYSTEMS, USERDB_DRIVERS,
};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceDraft {
    pub system: Option<SystemId>,
    pub url: Option<Url>,
    pub api_key: Option<SecretRef>,
    pub imap: Option<Url>,
    pub sieve: Option<Url>,
    pub accounts: Option<PathBuf>,
    pub user_address: Option<EmailAddress>,
    pub user_login: Option<Box<str>>,
    pub user_password: Option<SecretRef>,
    pub master_name: Option<Box<str>>,
    pub master_password: Option<SecretRef>,
    pub master_form: Option<MasterForm>,
    pub cleartext: Option<Cleartext>,
    pub host_kind: Option<HostKind>,
    pub host_root: Option<PathBuf>,
    pub host_destination: Option<Box<str>>,
    pub host_identity: Option<PathBuf>,
    pub host_known_hosts: Option<PathBuf>,
    pub userdb_driver: Option<UserdbDriver>,
    pub userdb_path: Option<PathBuf>,
    pub postfix: Option<PostfixDir>,
    pub opendkim: Option<PathBuf>,
    pub default_domain: Option<DomainName>,
    pub config: Option<PathBuf>,
    pub sql_engine: Option<Engine>,
    pub sql_database: Option<Database>,
    pub export: Option<PathBuf>,
    pub dkim_selector: Option<Box<str>>,
    pub radicale: Option<Url>,
    pub admin_password: Option<SecretRef>,
    pub nextcloud: Option<Url>,
    pub storage_root: Option<PathBuf>,
    pub mail_soap: Option<Url>,
    pub ews: Option<Url>,
    pub service_user: Option<Box<str>>,
    pub ldap_url: Option<Url>,
    pub ldap_base: Option<Box<str>>,
    pub ldap_tls_pin: Option<CertFingerprint>,
    pub tls_pin: Option<CertFingerprint>,
    pub tenant: Option<Tenant>,
    pub client_id: Option<ClientId>,
    pub client_secret: Option<SecretRef>,
    pub certificate: Option<PathBuf>,
    pub certificate_key: Option<SecretRef>,
    pub service_account: Option<SecretRef>,
    pub admin: Option<EmailAddress>,
    pub route: Option<Route>,
}

impl SourceDraft {
    pub fn from_plan(plan: &Plan) -> SourceDraft {
        let mut draft = SourceDraft::default();
        let Some(source) = &plan.source else {
            return draft;
        };
        draft.system = Some(source.system());
        let tls = match source {
            SourcePlan::Imap(imap) => imap.tls,
            SourcePlan::Dovecot(dovecot) => dovecot.tls,
            SourcePlan::DockerMailserver(dms) => dms.tls,
            SourcePlan::IRedMail(iredmail) => iredmail.tls,
            SourcePlan::Modoboa(modoboa) => modoboa.tls,
            SourcePlan::Mailu(mailu) => mailu.tls,
            SourcePlan::MailInABox(miab) => miab.tls,
            SourcePlan::Zimbra(zimbra) => zimbra.tls,
            SourcePlan::ExchangeOnPrem(exchange) => exchange.tls,
            SourcePlan::Microsoft365(m365) => {
                draft.tenant = Some(m365.tenant.clone());
                draft.client_id = Some(m365.client_id.clone());
                match &m365.credential {
                    AppCredentialRef::Secret(secret) => draft.client_secret = Some(secret.clone()),
                    AppCredentialRef::Certificate(CertificateRef { certificate, key }) => {
                        draft.certificate = Some(certificate.clone());
                        draft.certificate_key = Some(key.clone());
                    }
                }
                return draft;
            }
            SourcePlan::Google(google) => {
                draft.service_account = Some(google.service_account.clone());
                draft.admin = Some(google.admin.clone());
                draft.route = Some(google.route);
                return draft;
            }
            SourcePlan::Mailcow(mailcow) => mailcow.tls,
            #[cfg(feature = "synthetic")]
            SourcePlan::Synthetic(_) => return draft,
        };
        draft.tls_pin = match tls {
            TlsTrust::Verify => None,
            TlsTrust::Pinned { sha256 } => Some(sha256),
        };
        let master = match source {
            SourcePlan::Imap(imap) => {
                draft.imap = Some(imap.imap.clone());
                draft.sieve.clone_from(&imap.sieve);
                match &imap.accounts {
                    imap::Accounts::List(path) => draft.accounts = Some(path.clone()),
                    imap::Accounts::User(user) => {
                        draft.user_address = Some(user.address.clone());
                        draft.user_login.clone_from(&user.login);
                        draft.user_password = Some(user.password.clone());
                    }
                }
                draft.cleartext = Some(imap.cleartext);
                imap.master.as_ref()
            }
            SourcePlan::Dovecot(dovecot) => {
                draft.imap = Some(dovecot.imap.clone());
                draft.sieve.clone_from(&dovecot.sieve);
                draft.cleartext = Some(dovecot.cleartext);
                draft.userdb_driver = Some(dovecot.userdb.driver);
                draft.userdb_path = Some(dovecot.userdb.path.clone());
                draft.postfix = Some(PostfixDir::from_plan(dovecot.postfix.as_ref()));
                draft.opendkim.clone_from(&dovecot.opendkim);
                draft.default_domain.clone_from(&dovecot.default_domain);
                if let Some(host) = &dovecot.host {
                    draft.fill_host(host);
                }
                dovecot.master.as_ref()
            }
            SourcePlan::DockerMailserver(dms) => {
                draft.imap = Some(dms.imap.clone());
                draft.sieve.clone_from(&dms.sieve);
                draft.cleartext = Some(dms.cleartext);
                draft.config = Some(dms.config.clone());
                draft.fill_host(&dms.host);
                Some(&dms.master)
            }
            SourcePlan::Mailcow(mailcow) => {
                draft.url = Some(mailcow.url.clone());
                draft.api_key = Some(mailcow.api_key.clone());
                draft.imap = mailcow.imap_url().ok();
                draft.sieve.clone_from(&mailcow.sieve);
                draft.cleartext = Some(mailcow.cleartext);
                if let Some(host) = &mailcow.host {
                    draft.fill_host(host);
                }
                mailcow.master.as_ref()
            }
            SourcePlan::IRedMail(iredmail) => {
                draft.imap = Some(iredmail.imap.clone());
                draft.sieve.clone_from(&iredmail.sieve);
                draft.cleartext = Some(iredmail.cleartext);
                draft.sql_engine = Some(iredmail.sql.engine());
                draft.sql_database = Some(iredmail.sql.database().clone());
                draft.fill_host(&iredmail.host);
                Some(&iredmail.master)
            }
            SourcePlan::Modoboa(modoboa) => {
                draft.imap = Some(modoboa.imap.clone());
                draft.sieve.clone_from(&modoboa.sieve);
                draft.cleartext = Some(modoboa.cleartext);
                draft.sql_engine = Some(modoboa.sql.engine());
                draft.sql_database = Some(modoboa.sql.database().clone());
                draft.fill_host(&modoboa.host);
                Some(&modoboa.master)
            }
            SourcePlan::Mailu(mailu) => {
                draft.imap = Some(mailu.imap.clone());
                draft.sieve.clone_from(&mailu.sieve);
                draft.cleartext = Some(mailu.cleartext);
                draft.export = Some(mailu.export.clone());
                draft.dkim_selector = Some(mailu.dkim_selector.clone());
                draft.radicale.clone_from(&mailu.radicale);
                if let Some(host) = &mailu.host {
                    draft.fill_host(host);
                }
                None
            }
            SourcePlan::MailInABox(miab) => {
                draft.url = Some(miab.url.clone());
                draft.admin = Some(miab.admin.clone());
                draft.admin_password = Some(miab.admin_password.clone());
                draft.imap = miab.imap_url().ok();
                draft.sieve = miab.sieve_url().ok();
                draft.nextcloud = miab.nextcloud_url().ok().flatten().or_else(|| {
                    miab.nextcloud
                        .as_ref()
                        .and_then(|nextcloud| nextcloud.url.clone())
                });
                draft.storage_root.clone_from(&miab.storage_root);
                draft.cleartext = Some(miab.cleartext);
                if let Some(host) = &miab.host {
                    draft.fill_host(host);
                }
                Some(&miab.master)
            }
            SourcePlan::Zimbra(zimbra) => {
                draft.url = Some(zimbra.url.clone());
                draft.admin = EmailAddress::parse(&zimbra.admin).ok();
                draft.master_password = Some(zimbra.password.clone());
                draft.imap = zimbra.imap_url().ok();
                draft.mail_soap.clone_from(&zimbra.mail);
                draft.cleartext = Some(zimbra.cleartext);
                if let Some(host) = &zimbra.host {
                    draft.fill_host(host);
                }
                None
            }
            SourcePlan::ExchangeOnPrem(exchange) => {
                draft.ews = Some(exchange.ews.clone());
                draft.service_user = Some(exchange.user.clone());
                draft.master_password = Some(exchange.password.clone());
                match &exchange.accounts {
                    exchange::Accounts::List(path) => draft.accounts = Some(path.clone()),
                    exchange::Accounts::Directory(directory) => {
                        draft.ldap_url = Some(directory.url.clone());
                        draft.ldap_base = Some(directory.base.clone());
                        draft.ldap_tls_pin = match directory.tls {
                            TlsTrust::Verify => None,
                            TlsTrust::Pinned { sha256 } => Some(sha256),
                        };
                    }
                }
                None
            }
            SourcePlan::Microsoft365(_) => return draft,
            SourcePlan::Google(_) => return draft,
            #[cfg(feature = "synthetic")]
            SourcePlan::Synthetic(_) => return draft,
        };
        if let Some(master) = master {
            draft.master_name = Some(master.name.clone());
            draft.master_password = Some(master.password.clone());
            draft.master_form = Some(master.form);
        }
        draft
    }

    fn fill_host(&mut self, host: &HostAccessPlan) {
        match host {
            HostAccessPlan::Local { root } => {
                self.host_kind = Some(HostKind::Local);
                self.host_root = Some(root.clone());
            }
            HostAccessPlan::Ssh {
                destination,
                identity,
                known_hosts,
            } => {
                self.host_kind = Some(HostKind::Ssh);
                self.host_destination = Some(destination.clone());
                self.host_identity.clone_from(identity);
                self.host_known_hosts.clone_from(known_hosts);
            }
        }
    }

    pub fn is_imap(&self) -> bool {
        self.system == Some(SystemId::Imap)
    }

    pub fn is_dovecot(&self) -> bool {
        self.system == Some(SystemId::Dovecot)
    }

    pub fn is_dms(&self) -> bool {
        self.system == Some(SystemId::DockerMailserver)
    }

    pub fn is_iredmail(&self) -> bool {
        self.system == Some(SystemId::IRedMail)
    }

    pub fn is_modoboa(&self) -> bool {
        self.system == Some(SystemId::Modoboa)
    }

    pub fn is_mailu(&self) -> bool {
        self.system == Some(SystemId::Mailu)
    }

    pub fn is_miab(&self) -> bool {
        self.system == Some(SystemId::MailInABox)
    }

    pub fn is_zimbra(&self) -> bool {
        self.system == Some(SystemId::Zimbra)
    }

    pub fn is_exchange(&self) -> bool {
        self.system == Some(SystemId::ExchangeOnPrem)
    }

    pub fn offers_directory(&self) -> bool {
        self.is_exchange() && (self.ldap_url.is_some() || self.accounts.is_none())
    }

    pub fn uses_directory(&self) -> bool {
        self.is_exchange() && self.ldap_url.is_some()
    }

    pub fn has_admin_url(&self) -> bool {
        self.is_mailcow() || self.is_miab() || self.is_zimbra()
    }

    pub fn has_admin(&self) -> bool {
        self.is_google() || self.is_miab() || self.is_zimbra()
    }

    pub fn has_sieve(&self) -> bool {
        self.is_mail_server() && !self.is_zimbra()
    }

    pub fn takes_master_password(&self) -> bool {
        self.needs_master_password() || (self.has_master_login() && !self.has_user())
    }

    pub fn needs_master_password(&self) -> bool {
        self.has_master()
            || self.is_zimbra()
            || self.is_exchange()
            || self.is_dms()
            || self.is_iredmail()
            || self.is_modoboa()
            || self.is_miab()
    }

    pub fn has_sql(&self) -> bool {
        self.is_iredmail() || self.is_modoboa()
    }

    pub fn is_m365(&self) -> bool {
        self.system == Some(SystemId::Microsoft365)
    }

    pub fn is_google(&self) -> bool {
        self.system == Some(SystemId::Google)
    }

    pub fn is_mail_server(&self) -> bool {
        !self.is_m365() && !self.is_google() && !self.is_exchange()
    }

    pub fn has_master_login(&self) -> bool {
        self.is_mail_server() && !self.is_mailu() && !self.is_zimbra()
    }

    pub fn takes_detected(&self, field: FieldId) -> bool {
        !(self.is_mailu() && matches!(field, FieldId::SourceImap | FieldId::SourceSieve))
    }

    pub fn has_certificate(&self) -> bool {
        self.is_m365() && self.certificate.is_some()
    }

    pub fn is_mailcow(&self) -> bool {
        self.system == Some(SystemId::Mailcow)
    }

    pub fn has_tls(&self) -> bool {
        self.is_imap() || self.is_exchange() || self.has_host()
    }

    pub fn has_host(&self) -> bool {
        self.is_dovecot()
            || self.is_dms()
            || self.is_mailcow()
            || self.is_iredmail()
            || self.is_modoboa()
            || self.is_mailu()
            || self.is_miab()
            || self.is_zimbra()
    }

    pub fn has_master(&self) -> bool {
        self.master_name.is_some()
    }

    pub fn has_user(&self) -> bool {
        self.user_address.is_some()
    }

    pub fn lists_accounts(&self) -> bool {
        (self.is_imap() && (self.accounts.is_some() || !self.has_user()))
            || (self.is_exchange() && (self.accounts.is_some() || self.ldap_url.is_none()))
    }

    pub fn offers_user(&self) -> bool {
        self.is_imap() || (self.has_user() && self.is_mail_server())
    }

    pub fn is_local_host(&self) -> bool {
        self.has_host() && self.host_kind == Some(HostKind::Local)
    }

    pub fn is_ssh_host(&self) -> bool {
        self.has_host() && self.host_kind == Some(HostKind::Ssh)
    }

    pub fn fill_defaults_of(&mut self, system: Option<SystemId>) {
        self.system = system;
        self.fill_defaults();
        self.system = None;
    }

    pub fn forget_defaults_of(&mut self, before: Option<SystemId>, edited: &[FieldId]) {
        if before == self.system {
            return;
        }
        let mut defaults = SourceDraft::default();
        defaults.fill_defaults_of(before);
        if !edited.contains(&FieldId::SourceSqlEngine) && self.sql_engine == defaults.sql_engine {
            self.sql_engine = None;
        }
        if !edited.contains(&FieldId::SourceSqlDatabase)
            && self.sql_database == defaults.sql_database
        {
            self.sql_database = None;
        }
    }

    pub fn fill_defaults(&mut self) {
        self.master_form.get_or_insert_default();
        self.cleartext.get_or_insert_default();
        if self.userdb_driver.is_none() && self.userdb_path.is_none() {
            let Userdb { driver, path } = Userdb::default();
            self.userdb_driver = Some(driver);
            self.userdb_path = Some(path);
        }
        self.postfix
            .get_or_insert_with(|| PostfixDir::Dir(PathBuf::from(dovecot::POSTFIX_DIR)));
        if self.is_mailu() {
            self.dkim_selector
                .get_or_insert_with(mailu::default_selector);
        }
        if self.is_modoboa() {
            let sql = modoboa::default_sql();
            self.sql_engine.get_or_insert(sql.engine());
            self.sql_database
                .get_or_insert_with(|| sql.database().clone());
        } else {
            self.sql_engine.get_or_insert_default();
            self.sql_database.get_or_insert_default();
        }
        self.route.get_or_insert_default();
    }

    pub fn check(plan: &Plan, issues: &mut Vec<Issue>) {
        if let Some(SourcePlan::Mailu(mailu)) = &plan.source
            && mailu.cleartext == Cleartext::Forbid
            && let Some(radicale) = &mailu.radicale
            && radicale.scheme() == "http"
        {
            issues.push(Issue {
                field: Some(FieldId::SourceRadicale),
                level: Level::Warn,
                msg: Msg::IssueRadicaleCleartext,
                args: Box::new([
                    Arg::Text(radicale.as_str().into()),
                    Arg::Msg(Msg::FieldSourceCleartext),
                    Arg::Msg(Msg::CleartextAllow),
                ]),
            });
        }
    }

    pub fn parse_login(value: &Value) -> Result<Box<str>, FieldError> {
        let login = value.to_text()?;
        if login.chars().any(char::is_control) {
            return Err(FieldError::Invalid);
        }
        Ok(login)
    }

    pub fn parse_service_user(value: &Value) -> Result<Box<str>, FieldError> {
        let user = SourceDraft::parse_login(value)?;
        if user.contains(':') {
            return Err(FieldError::Invalid);
        }
        Ok(user)
    }

    pub fn parse_selector(value: &Value) -> Result<Box<str>, FieldError> {
        let selector = value.to_text()?;
        if !rspamd::is_selector(&selector) {
            return Err(FieldError::Invalid);
        }
        Ok(selector)
    }

    pub fn parse_system(value: &Value) -> Result<SystemId, FieldError> {
        match value {
            Value::Choice(name) | Value::Text(name) => SystemId::from_name(name)
                .filter(|system| system.has_connector())
                .ok_or(FieldError::Choice),
            _ => Err(FieldError::WrongKind),
        }
    }
}
