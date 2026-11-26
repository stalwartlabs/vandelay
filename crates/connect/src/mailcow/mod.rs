/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use url::Url;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

pub mod api;
pub mod error;
pub mod inventory;
mod login;
pub mod store;

use crate::error::ConnectError;
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Credential, Cx, DkimKey, Groupware,
    Inventory, Method, Pacing, Principal, PrincipalKind, Reason, Settings, SettingsCarrier,
    Surfaces,
};
use crate::plan::{
    Cleartext, HostAccessPlan, MasterUser, PlanSecrets, SecretRef, SecretSlot, TlsTrust,
};
use crate::rest::{RestAuth, RestClient, RestError, RestProfile, RestResponse};
use crate::sogo::{self, Sogo, SogoPlan};
use api::{AliasRow, DkimRow, DomainRow, Int, LoginState, OneRow, Rows};
use error::MailcowError;
use inventory::{DomainKey, Forward, KeyReach, Listing};
use login::RefusedLogin;
use store::Containers;

pub const API_KEY_HEADER: &str = "X-API-Key";
const API_PATH: &str = "api/v1";
const IMAPS: &str = "imaps";
const PROTO: &str = "mailcow";
const MAX_BODY: u64 = 256 << 20;
const RETRIES: u32 = 3;
const SOGO_INACTIVE: &str =
    "the mailbox is inactive, and SOGo does not resolve an inactive mailbox";
const SOGO_LOGIN_NAME: &str = "its address holds a character mailcow refuses in a login name";
const HOST_ACCESS_HINT: &str = "reading the mailcow password hashes through host access failed; fix host access (docker on the source host), or remove source.host from the plan to migrate without hashes (accounts get temporary passwords) and without the Redis DKIM fallback";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub url: Url,
    pub api_key: SecretRef,
    pub master: Option<MasterUser>,
    pub host: Option<HostAccessPlan>,
    pub imap: Option<Url>,
    pub sieve: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sogo: Option<SogoPlan>,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        let mut secrets = PlanSecrets::new();
        secrets.push((SecretSlot::ApiKey, &self.api_key));
        if let Some(master) = &self.master {
            secrets.push((SecretSlot::MasterPassword, &master.password));
        }
        if let Some(sogo) = &self.sogo {
            secrets.push((SecretSlot::AccountPassword(&sogo.user), &sogo.password));
        }
        secrets
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.url)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        self.host.as_ref()
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.api_key.resolve_paths(project_root);
        if let Some(master) = &mut self.master {
            master.resolve_paths(project_root);
        }
        if let Some(host) = &mut self.host {
            host.resolve_paths(project_root);
        }
        if let Some(sogo) = &mut self.sogo {
            sogo.resolve_paths(project_root);
        }
    }

    pub fn api_url(&self) -> Url {
        let mut url = self.url.clone();
        let mut path = String::with_capacity(url.path().len() + 1 + API_PATH.len());
        path.push_str(url.path().trim_end_matches('/'));
        path.push('/');
        path.push_str(API_PATH);
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);
        url
    }

    pub fn imap_url(&self) -> Result<Url, ConnectError> {
        match &self.imap {
            Some(imap) => Ok(imap.clone()),
            None => {
                let host = self.url.host_str().ok_or_else(|| ConnectError::SourceUrl {
                    field: "url",
                    url: self.url.as_str().into(),
                })?;
                let mut imap = String::with_capacity(IMAPS.len() + 3 + host.len());
                imap.push_str(IMAPS);
                imap.push_str("://");
                imap.push_str(host);
                Url::parse(&imap).map_err(|_| ConnectError::SourceUrl {
                    field: "imap",
                    url: imap.into(),
                })
            }
        }
    }
}

pub struct Source {
    plan: Plan,
    imap: Url,
    api: RestClient,
    containers: Containers,
    sogo: Option<Sogo>,
}

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let key = cx.secret(SecretSlot::ApiKey, &plan.api_key)?;
        if key.expose().trim().is_empty() {
            return Err(ConnectError::Secret(
                "the mailcow API key is empty; mailcow answers an empty key with an empty listing"
                    .into(),
            ));
        }
        let api = RestClient::new(
            &plan.api_url(),
            RestAuth::header(API_KEY_HEADER, key),
            cx.client_options(RetryPolicy::new(RETRIES)),
            RestProfile {
                proto: PROTO,
                max_body: MAX_BODY,
            },
        )?;
        let source = Source {
            imap: plan.imap_url()?,
            plan: plan.clone(),
            api,
            containers: Containers::default(),
            sogo: plan
                .sogo
                .as_ref()
                .map(|sogo| Sogo::new(PROTO, &sogo.user, &sogo.password, &plan.url)),
        };
        source.mail().validate()?;
        Ok(source)
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.imap,
            sieve: self.plan.sieve.as_ref(),
            master: self.plan.master.as_ref(),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn rows<T: DeserializeOwned>(&self, path: &'static str) -> Result<Vec<T>, ConnectError> {
        Ok(self.api.get(path).fetch::<Rows<T>>()?.0)
    }

    fn domain_aliases(&self, address: &EmailAddress) -> Result<Vec<AliasRow>, ConnectError> {
        Ok(self
            .api
            .get(api::ALIASES)
            .segment(address.domain().as_str())
            .fetch::<Rows<AliasRow>>()?
            .0)
    }

    fn dkim_row(&self, domain: &str) -> Result<RestResponse, ConnectError> {
        Ok(self.api.get(api::DKIM).segment(domain).redacted().send()?)
    }

    fn domain_keys(
        &self,
        domains: &[DomainRow],
        cx: &Cx<'_>,
    ) -> Result<Vec<DomainKey>, ConnectError> {
        let mut keys = Vec::with_capacity(domains.len());
        for row in domains.iter().filter(|row| !row.backupmx.is_set()) {
            let Ok(domain) = DomainName::parse(&row.domain_name) else {
                continue;
            };
            let response = self.dkim_row(domain.as_str())?;
            let dkim: DkimRow<'_> = response.json()?;
            let Some(selector) = dkim.dkim_selector.0 else {
                continue;
            };
            let shown = dkim.privkey.as_ref().filter(|key| !key.is_empty());
            let reach = match (shown, cx.host) {
                (Some(key), _) => match key.decode() {
                    Some(pem) => KeyReach::of(&pem),
                    None => KeyReach::Undecodable,
                },
                (None, None) => KeyReach::Hidden,
                (None, Some(host)) => {
                    let pem = self
                        .containers
                        .dkim_pem(&domain, &selector, host, cx.cancel);
                    if pem.is_err() {
                        cx.logger.warn(format_args!("{HOST_ACCESS_HINT}"));
                    }
                    match pem? {
                        Some(pem) => KeyReach::of(&pem),
                        None => KeyReach::Absent,
                    }
                }
            };
            keys.push(DomainKey {
                domain,
                selector,
                reach,
            });
        }
        Ok(keys)
    }

    pub fn listing(&self, cx: &Cx<'_>) -> Result<Listing, ConnectError> {
        let domains: Vec<DomainRow> = self.rows(api::DOMAINS)?;
        Ok(Listing {
            dkim: self.domain_keys(&domains, cx)?,
            domains,
            alias_domains: self.rows(api::ALIAS_DOMAINS)?,
            mailboxes: self.rows(api::MAILBOXES)?,
            aliases: self.rows(api::ALIASES)?,
            resources: self.rows(api::RESOURCES)?,
            groups: match self.rows(api::GROUPS) {
                Err(ConnectError::Rest(RestError::NotFound { .. })) => {
                    cx.logger.info(format_args!(
                        "mailcow has no mailbox groups route (releases before 2026-11); no groups listed"
                    ));
                    Vec::new()
                }
                groups => groups?,
            },
            bcc_maps: self.rows(api::BCC_MAPS)?,
            recipient_maps: self.rows(api::RECIPIENT_MAPS)?,
        })
    }

    fn login<'a>(&'a self, account: &'a Principal) -> Result<Login<'a>, ConnectError> {
        Login::choose(self.plan.master.as_ref(), None, &account.address)
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let discovery = match self.api.get(api::DOMAINS).fetch::<Rows<DomainRow>>() {
            Ok(_) => Access::Yes(Method::RestApi),
            Err(error) if error.is_auth_failed() || matches!(error, RestError::Cancelled) => {
                return Err(error.into());
            }
            Err(error) => Access::failed(error),
        };
        let mail = self.mail();
        let (mail_access, sieve) = match self.plan.master {
            Some(_) => (
                mail.probe_imap(cx),
                match self.plan.sieve {
                    Some(_) => Access::Untested,
                    None => Access::No(Reason::NotConfigured),
                },
            ),
            None => (
                Access::No(Reason::NeedsMasterUser),
                Access::No(Reason::NeedsMasterUser),
            ),
        };
        let dav = match self.plan.sogo {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail_access,
                settings: sieve.clone(),
                sieve,
                calendars: dav.clone(),
                contacts: dav,
                files: Access::No(Reason::NotProvided),
                hashes: match self.plan.host {
                    Some(_) => Access::Untested,
                    None => Access::No(Reason::NeedsHostAccess),
                },
                dkim: Access::Untested,
                discovery,
            },
            settings_carrier: SettingsCarrier::Sieve,
            pacing: Pacing::Unlimited,
            host_connections: None,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let listing = self.listing(cx)?;
        let passwords = match cx.host {
            Some(host) => {
                let passwords = self.containers.passwords(host, cx.cancel);
                if passwords.is_err() {
                    cx.logger.warn(format_args!("{HOST_ACCESS_HINT}"));
                }
                Some(passwords?)
            }
            None => None,
        };
        Ok(listing.inventory(passwords))
    }

    fn refuses_login(&self, account: &Principal) -> Result<bool, ConnectError> {
        if !matches!(account.kind, PrincipalKind::User | PrincipalKind::Shared) {
            return Ok(false);
        }
        let Some(key) = api::path_value(account.address.as_str()) else {
            return Ok(false);
        };
        let row: OneRow<LoginState> = self.api.get(api::MAILBOX).segment(&key).fetch()?;
        Ok(row
            .0
            .filter(|row| {
                row.username
                    .as_deref()
                    .and_then(|username| EmailAddress::parse(username).ok())
                    .as_ref()
                    == Some(&account.address)
            })
            .and_then(|row| row.active)
            .is_some_and(Int::refuses_login))
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        if let Some(refused) = RefusedLogin::of(&account.address) {
            cx.logger.info(format_args!("{refused}"));
            let mut losses = vec![refused.loss()];
            if cx.groupware == Groupware::Read {
                losses.push(sogo::loss(&account.address, SOGO_LOGIN_NAME));
            }
            return Ok(AccountAccess {
                imports: SmallVec::new(),
                losses,
            });
        }
        if self.refuses_login(account)? {
            cx.logger.info(format_args!(
                "mailcow refuses every login to the inactive mailbox {}; nothing is imported",
                account.address
            ));
            let mut access = AccountAccess::disabled(account);
            if cx.groupware == Groupware::Read {
                access
                    .losses
                    .push(sogo::loss(&account.address, SOGO_INACTIVE));
            }
            return Ok(access);
        }
        let mut access = AccountAccess {
            imports: self
                .mail()
                .imports(self.login(account)?, account.address.as_str(), cx)?,
            losses: Vec::new(),
        };
        self.sogo_access(account, cx, &mut access)?;
        Ok(access)
    }

    fn sogo_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        if cx.groupware == Groupware::Skip {
            return Ok(());
        }
        match &self.sogo {
            Some(sogo) => sogo.access(&account.address, cx, access),
            None => {
                access
                    .losses
                    .push(sogo::loss(&account.address, sogo::NOT_CONFIGURED));
                Ok(())
            }
        }
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        if RefusedLogin::of(&account.address).is_some() {
            return Err(ConnectError::LoginNameRefused(
                account.address.as_str().into(),
            ));
        }
        let login = self.login(account)?;
        if self.refuses_login(account)? {
            return login.disabled_check(account);
        }
        if let Some(sogo) = &self.sogo
            && cx.groupware == Groupware::Read
        {
            sogo.check(cx)?;
        }
        self.mail().check(login, account.address.as_str(), cx)
    }

    pub fn credential(&self, account: &Principal, cx: &Cx<'_>) -> Result<Credential, ConnectError> {
        match cx.host {
            Some(host) => self
                .containers
                .credential(&account.address, host, cx.cancel),
            None => Ok(Credential::None),
        }
    }

    pub fn settings(&self, account: &Principal, _cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        let rows = match api::path_value(account.address.as_str()) {
            Some(key) => match self.api.get(api::ALIAS).segment(&key).fetch()? {
                OneRow::<AliasRow>(Some(row))
                    if EmailAddress::parse(&row.address).ok().as_ref()
                        != Some(&account.address) =>
                {
                    self.domain_aliases(&account.address)?
                }
                OneRow(row) => row.into_iter().collect(),
            },
            None => self.domain_aliases(&account.address)?,
        };
        let losses = rows
            .iter()
            .filter_map(|row| Forward::of(row, &account.address))
            .map(|forward| forward.loss())
            .collect();
        Ok(Settings { rows: None, losses })
    }

    pub fn dkim(&self, domain: &DomainName, cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        let response = self.dkim_row(domain.as_str())?;
        let row: DkimRow<'_> = response.json()?;
        let Some(selector) = row.dkim_selector.0 else {
            return Ok(None);
        };
        match (row.privkey.filter(|key| !key.is_empty()), cx.host) {
            (Some(key), _) => {
                let pem = key
                    .decode()
                    .ok_or_else(|| MailcowError::DkimEncoding(domain.clone()))?;
                store::dkim_key(domain, &selector, &pem).map(Some)
            }
            (None, Some(host)) => self.containers.dkim(domain, &selector, host, cx.cancel),
            (None, None) => Ok(None),
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailcow/tests.rs"]
mod tests;
