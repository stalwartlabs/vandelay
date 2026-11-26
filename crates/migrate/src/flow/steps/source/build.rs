/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::PathBuf;

use vandelay_connect::dovecot::{self, Userdb};
use vandelay_connect::iredmail::{self, Database, Engine, Sql};
use vandelay_connect::mailinabox::{self, NextcloudPlan};
use vandelay_connect::microsoft::{self, AppCredentialRef, CertificateRef};
use vandelay_connect::plan::{HostAccessPlan, MasterUser, SecretRef, TlsTrust};
use vandelay_connect::{SourcePlan, SystemId};
use vandelay_connect::{dms, exchange, google, imap, mailcow, mailu, modoboa, zimbra};

use super::{HostKind, SourceDraft};
use crate::flow::error::{FieldError, FlowError};
use crate::flow::fields::FieldId;
use crate::plan::Plan;

impl SourceDraft {
    pub fn build_into(self, plan: &mut Plan) -> Result<(), FlowError> {
        if self.is_m365() {
            return self.build_m365_into(plan);
        }
        if self.is_google() {
            return self.build_google_into(plan);
        }
        if self.is_exchange() {
            return self.build_exchange_into(plan);
        }
        let imap_url = self.imap.ok_or(FieldId::SourceImap)?;
        let (master, master_password) = match self.master_name {
            Some(name) => (
                Some(MasterUser {
                    name,
                    password: self.master_password.ok_or(FieldId::SourceMasterPassword)?,
                    form: self.master_form.unwrap_or_default(),
                }),
                None,
            ),
            None if self.master_password.is_some() && self.system != Some(SystemId::Zimbra) => {
                return Err(FieldId::SourceMasterName.into());
            }
            None => (None, self.master_password),
        };
        let cleartext = self.cleartext.unwrap_or_default();
        let tls = self
            .tls_pin
            .map_or(TlsTrust::Verify, |sha256| TlsTrust::Pinned { sha256 });
        let source = match self.system.ok_or(FieldId::SourceSystem)? {
            SystemId::Imap => SourcePlan::Imap(imap::Plan {
                imap: imap_url,
                sieve: self.sieve,
                accounts: match (self.user_address, self.accounts) {
                    (Some(_), Some(_)) => return Err(exclusive(FieldId::SourceAccounts)),
                    (Some(_), None) if master.is_some() => {
                        return Err(exclusive(FieldId::SourceMasterName));
                    }
                    (Some(address), None) => imap::Accounts::User(imap::UserLogin {
                        address,
                        login: self.user_login,
                        password: self.user_password.ok_or(FieldId::SourceUserPassword)?,
                    }),
                    (None, accounts) => {
                        imap::Accounts::List(accounts.ok_or(FieldId::SourceAccounts)?)
                    }
                },
                master,
                cleartext,
                tls,
            }),
            SystemId::Dovecot if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::Dovecot => {
                let host = host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?;
                SourcePlan::Dovecot(dovecot::Plan {
                    imap: imap_url,
                    sieve: self.sieve,
                    master,
                    host,
                    userdb: Userdb {
                        driver: self.userdb_driver.ok_or(FieldId::SourceUserdbDriver)?,
                        path: self.userdb_path.ok_or(FieldId::SourceUserdbPath)?,
                    },
                    postfix: self.postfix.ok_or(FieldId::SourcePostfix)?.into_plan(),
                    opendkim: self.opendkim,
                    default_domain: self.default_domain,
                    cleartext,
                    tls,
                })
            }
            SystemId::DockerMailserver if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::DockerMailserver => SourcePlan::DockerMailserver(dms::Plan {
                imap: imap_url,
                sieve: self.sieve,
                master: master.ok_or(FieldId::SourceMasterName)?,
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?
                .ok_or(FieldId::SourceHostKind)?,
                config: self.config.ok_or(FieldId::SourceConfigDir)?,
                cleartext,
                tls,
            }),
            SystemId::Mailcow if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::Mailcow => SourcePlan::Mailcow(mailcow::Plan {
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?,
                url: self.url.ok_or(FieldId::SourceUrl)?,
                api_key: self.api_key.ok_or(FieldId::SourceApiKey)?,
                master,
                imap: Some(imap_url),
                sieve: self.sieve,
                sogo: match &mut plan.source {
                    Some(SourcePlan::Mailcow(before)) => before.sogo.take(),
                    _ => None,
                },
                cleartext,
                tls,
            }),
            SystemId::IRedMail if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::IRedMail => SourcePlan::IRedMail(iredmail::Plan {
                imap: imap_url,
                sieve: self.sieve,
                master: master.ok_or(FieldId::SourceMasterName)?,
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?
                .ok_or(FieldId::SourceHostKind)?,
                sql: sql(self.sql_engine, self.sql_database)?,
                sogo: match &mut plan.source {
                    Some(SourcePlan::IRedMail(before)) => before.sogo.take(),
                    _ => None,
                },
                cleartext,
                tls,
            }),
            SystemId::Modoboa if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::Modoboa => SourcePlan::Modoboa(modoboa::Plan {
                imap: imap_url,
                sieve: self.sieve,
                master: master.ok_or(FieldId::SourceMasterName)?,
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?
                .ok_or(FieldId::SourceHostKind)?,
                sql: sql(self.sql_engine, self.sql_database)?,
                cleartext,
                tls,
            }),
            SystemId::Mailu if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::Mailu if master.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceMasterName));
            }
            SystemId::Mailu => SourcePlan::Mailu(mailu::Plan {
                imap: imap_url,
                sieve: self.sieve,
                export: self.export.ok_or(FieldId::SourceMailuExport)?,
                dkim_selector: self.dkim_selector.ok_or(FieldId::SourceDkimSelector)?,
                radicale: self.radicale,
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?,
                cleartext,
                tls,
            }),
            SystemId::MailInABox if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::MailInABox => SourcePlan::MailInABox(mailinabox::Plan {
                url: self.url.ok_or(FieldId::SourceUrl)?,
                admin: self.admin.ok_or(FieldId::SourceAdmin)?,
                admin_password: self.admin_password.ok_or(FieldId::SourceAdminPassword)?,
                master: master.ok_or(FieldId::SourceMasterName)?,
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?,
                imap: Some(imap_url),
                sieve: self.sieve,
                nextcloud: self.nextcloud.map(|url| NextcloudPlan { url: Some(url) }),
                storage_root: self.storage_root,
                cleartext,
                tls,
            }),
            SystemId::Zimbra if self.user_address.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
            }
            SystemId::Zimbra if self.sieve.is_some() => {
                return Err(FlowError::NotVisible(FieldId::SourceSieve));
            }
            SystemId::Zimbra => SourcePlan::Zimbra(zimbra::Plan {
                url: self.url.ok_or(FieldId::SourceUrl)?,
                admin: self.admin.ok_or(FieldId::SourceAdmin)?.as_str().into(),
                password: master_password.ok_or(FieldId::SourceMasterPassword)?,
                imap: Some(imap_url),
                mail: self.mail_soap,
                host: host_plan(
                    self.host_kind,
                    self.host_root,
                    self.host_destination,
                    self.host_identity,
                    self.host_known_hosts,
                )?,
                cleartext,
                tls,
            }),
            _ => return Err(FieldId::SourceSystem.into()),
        };
        plan.source = Some(source);
        Ok(())
    }

    fn build_m365_into(self, plan: &mut Plan) -> Result<(), FlowError> {
        let credential = match (self.client_secret, self.certificate) {
            (Some(_), Some(_)) => {
                return Err(FlowError::Exclusive {
                    field: FieldId::SourceClientSecret,
                    other: FieldId::SourceCertificate,
                });
            }
            (Some(secret), None) => AppCredentialRef::Secret(secret),
            (None, Some(certificate)) => {
                let key = self.certificate_key.ok_or(FieldId::SourceCertificateKey)?;
                if key == SecretRef::Ask {
                    return Err(FlowError::Field {
                        field: FieldId::SourceCertificateKey,
                        error: FieldError::MultiLineAsk,
                    });
                }
                AppCredentialRef::Certificate(CertificateRef { certificate, key })
            }
            (None, None) => return Err(FieldId::SourceClientSecret.into()),
        };
        plan.source = Some(SourcePlan::Microsoft365(microsoft::Plan {
            tenant: self.tenant.ok_or(FieldId::SourceTenant)?,
            client_id: self.client_id.ok_or(FieldId::SourceClientId)?,
            credential,
        }));
        Ok(())
    }

    fn build_google_into(self, plan: &mut Plan) -> Result<(), FlowError> {
        if self.user_address.is_some() {
            return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
        }
        let service_account = self.service_account.ok_or(FieldId::SourceServiceAccount)?;
        if service_account == SecretRef::Ask {
            return Err(FlowError::Field {
                field: FieldId::SourceServiceAccount,
                error: FieldError::MultiLineAsk,
            });
        }
        plan.source = Some(SourcePlan::Google(google::Plan {
            service_account,
            admin: self.admin.ok_or(FieldId::SourceAdmin)?,
            route: self.route.unwrap_or_default(),
        }));
        Ok(())
    }

    fn build_exchange_into(self, plan: &mut Plan) -> Result<(), FlowError> {
        if self.user_address.is_some() {
            return Err(FlowError::NotVisible(FieldId::SourceUserAddress));
        }
        let accounts = match (self.accounts, self.ldap_url) {
            (Some(_), Some(_)) => {
                return Err(FlowError::Exclusive {
                    field: FieldId::SourceAccounts,
                    other: FieldId::SourceLdapUrl,
                });
            }
            (Some(path), None) => exchange::Accounts::List(path),
            (None, Some(url)) => exchange::Accounts::Directory(exchange::Directory {
                url,
                base: self.ldap_base.ok_or(FieldId::SourceLdapBase)?,
                tls: self
                    .ldap_tls_pin
                    .map_or(TlsTrust::Verify, |sha256| TlsTrust::Pinned { sha256 }),
            }),
            (None, None) => return Err(FieldId::SourceAccounts.into()),
        };
        plan.source = Some(SourcePlan::ExchangeOnPrem(exchange::Plan {
            ews: self.ews.ok_or(FieldId::SourceEws)?,
            user: self.service_user.ok_or(FieldId::SourceServiceUser)?,
            password: self.master_password.ok_or(FieldId::SourceMasterPassword)?,
            accounts,
            tls: self
                .tls_pin
                .map_or(TlsTrust::Verify, |sha256| TlsTrust::Pinned { sha256 }),
        }));
        Ok(())
    }

    pub fn keep_absent_defaults(before: &Plan, plan: &mut Plan, named: &[FieldId]) {
        let derived = |field: FieldId, same_url: bool, same_value: bool| {
            !named.contains(&field) || (same_url && same_value)
        };
        match (&before.source, &mut plan.source) {
            (Some(SourcePlan::Mailcow(before)), Some(SourcePlan::Mailcow(after)))
                if before.imap.is_none()
                    && derived(
                        FieldId::SourceImap,
                        after.url == before.url,
                        after.imap == before.imap_url().ok(),
                    ) =>
            {
                after.imap = None;
            }
            (Some(SourcePlan::Zimbra(before)), Some(SourcePlan::Zimbra(after)))
                if before.imap.is_none()
                    && derived(
                        FieldId::SourceImap,
                        after.url == before.url,
                        after.imap == before.imap_url().ok(),
                    ) =>
            {
                after.imap = None;
            }
            (Some(SourcePlan::MailInABox(before)), Some(SourcePlan::MailInABox(after))) => {
                let same_url = after.url == before.url;
                if before.imap.is_none()
                    && derived(
                        FieldId::SourceImap,
                        same_url,
                        after.imap == before.imap_url().ok(),
                    )
                {
                    after.imap = None;
                }
                if before.sieve.is_none()
                    && derived(
                        FieldId::SourceSieve,
                        same_url,
                        after.sieve == before.sieve_url().ok(),
                    )
                {
                    after.sieve = None;
                }
                if let Some(NextcloudPlan { url: None }) = &before.nextcloud
                    && let Some(nextcloud) = &mut after.nextcloud
                    && derived(
                        FieldId::SourceNextcloud,
                        same_url,
                        nextcloud.url == before.nextcloud_url().ok().flatten(),
                    )
                {
                    nextcloud.url = None;
                }
            }
            _ => {}
        }
    }
}

fn exclusive(other: FieldId) -> FlowError {
    FlowError::Exclusive {
        field: FieldId::SourceUserAddress,
        other,
    }
}

fn sql(engine: Option<Engine>, database: Option<Database>) -> Result<Sql, FlowError> {
    Sql::new(
        engine.ok_or(FieldId::SourceSqlEngine)?,
        database.ok_or(FieldId::SourceSqlDatabase)?,
    )
    .map_err(|_| FlowError::Field {
        field: FieldId::SourceSqlDatabase,
        error: FieldError::Invalid,
    })
}

fn host_plan(
    kind: Option<HostKind>,
    root: Option<PathBuf>,
    destination: Option<Box<str>>,
    identity: Option<PathBuf>,
    known_hosts: Option<PathBuf>,
) -> Result<Option<HostAccessPlan>, FlowError> {
    Ok(match kind {
        None => None,
        Some(HostKind::Local) => Some(HostAccessPlan::Local {
            root: root.ok_or(FieldId::SourceHostRoot)?,
        }),
        Some(HostKind::Ssh) => Some(HostAccessPlan::Ssh {
            destination: destination.ok_or(FieldId::SourceHostDestination)?,
            identity,
            known_hosts,
        }),
    })
}
