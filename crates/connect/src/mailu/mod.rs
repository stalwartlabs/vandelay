/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use url::Url;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::rules::RawRules;
use vandelay_stalwart::provision::desired::DomainName;
use zeroize::Zeroizing;

pub mod error;
pub mod export;
pub mod radicale;

pub use export::{Detail, Export};
use radicale::{Owner, Radicale};

use crate::dovecot::inventory::{Directory, Forward};
use crate::dovecot::passwd::User;
use crate::error::ConnectError;
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Carrier, Credential, Cx, DkimKey, Inventory,
    Loss, Method, Pacing, Principal, PrincipalKind, RawHash, Reason, Settings, SettingsCarrier,
    SettingsRows, Surfaces,
};
use crate::plan::{self as source_plan, Cleartext, HostAccessPlan, PlanSecrets, TlsTrust};

const DEFAULT_SELECTOR: &str = "dkim";
const FORWARDING_NAME: &str = "Mailu forwarding";
const RADICALE_NOT_CONFIGURED: &str = "the plan names no radicale URL (Mailu's webdav service, reached on the mailu_radicale Docker network)";
const RADICALE_NO_HOST: &str = "the plan has no host access, which is needed to list the users who have Radicale collections (reading the home of a user without one would create it on the source)";

enum Route<'a> {
    Missing,
    NoHost,
    Ready(Radicale<'a>, &'a HostAccessPlan),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub imap: Url,
    pub sieve: Option<Url>,
    pub export: PathBuf,
    #[serde(default = "default_selector")]
    pub dkim_selector: Box<str>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radicale: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostAccessPlan>,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

pub fn default_selector() -> Box<str> {
    DEFAULT_SELECTOR.into()
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        PlanSecrets::new()
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.imap)
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        source_plan::resolve(project_root, &mut self.export);
        if let Some(host) = &mut self.host {
            host.resolve_paths(project_root);
        }
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        self.host.as_ref()
    }
}

pub struct Source {
    plan: Plan,
    users: Vec<User>,
    details: Vec<Detail>,
    keys: Vec<(DomainName, DkimKey)>,
    directory: Directory,
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let data = Zeroizing::new(
            fs::read(&plan.export).map_err(|error| ConnectError::io(&plan.export, &error))?,
        );
        let export = Export::parse(&plan.export, &data, &plan.dkim_selector).map_err(|error| {
            ConnectError::Io {
                path: plan.export.clone(),
                error: format!("not a Mailu `config-export -j -s -f` file: {error}").into(),
            }
        })?;
        Source::from_export(plan, export)
    }

    pub fn from_export(plan: &Plan, export: Export) -> Result<Source, ConnectError> {
        let Export {
            users,
            details,
            postfix,
            keys,
        } = export;
        let mut directory = Directory::build(&users, Some(postfix), None);
        for principal in &mut directory.inventory.principals {
            if principal.kind == PrincipalKind::User
                && let Some(name) = User::position(&users, &principal.address)
                    .and_then(|index| details.get(index))
                    .and_then(|detail| detail.name.as_ref())
            {
                principal.display = Some(name.clone());
            }
        }
        for domain in &mut directory.inventory.domains {
            if let Ok(index) = keys.binary_search_by(|(name, _)| name.cmp(&domain.name))
                && let Some((_, key)) = keys.get(index)
            {
                domain.dkim_selectors = SmallVec::from_elem(key.selector.clone(), 1);
            }
        }
        let source = Source {
            plan: plan.clone(),
            users,
            details,
            keys,
            directory,
        };
        source.mail().validate()?;
        if let Some(url) = &source.plan.radicale {
            Radicale::new(url, source.plan.cleartext).validate()?;
        }
        Ok(source)
    }

    fn route<'a>(&'a self, host: Option<&'a HostAccessPlan>) -> Route<'a> {
        match (&self.plan.radicale, host) {
            (None, _) => Route::Missing,
            (Some(_), None) => Route::NoHost,
            (Some(url), Some(host)) => Route::Ready(Radicale::new(url, self.plan.cleartext), host),
        }
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.plan.imap,
            sieve: self.plan.sieve.as_ref(),
            master: None,
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn user(&self, account: &Principal) -> Result<&User, ConnectError> {
        User::find(&self.users, &account.address)
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let mail = self.mail();
        let sieve = match self.plan.sieve {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        let dav = match self.route(cx.host) {
            Route::Missing => Access::No(Reason::NotConfigured),
            Route::NoHost => Access::No(Reason::NeedsHostAccess),
            Route::Ready(..) => Access::Untested,
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail.probe_imap(cx),
                settings: Access::Yes(Method::MailuExport),
                sieve,
                calendars: dav.clone(),
                contacts: dav,
                files: Access::No(Reason::NotProvided),
                hashes: Access::Yes(Method::MailuExport),
                dkim: if self.keys.is_empty() {
                    Access::No(Reason::NotProvided)
                } else {
                    Access::Yes(Method::MailuExport)
                },
                discovery: Access::Yes(Method::MailuExport),
            },
            settings_carrier: SettingsCarrier::Mixed {
                vacation: Carrier::Api,
                forwarding: Carrier::Api,
            },
            pacing: Pacing::Unlimited,
            host_connections: mail.host_connections,
        })
    }

    pub fn inventory(&self, _cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        Ok(self.directory.inventory.clone())
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let user = self.user(account)?;
        let mut access = AccountAccess {
            imports: self.mail().imports(Login::Passwordless, &user.login, cx)?,
            losses: Vec::new(),
        };
        let address = &account.address;
        match self.route(cx.host) {
            Route::Missing => access
                .losses
                .push(radicale::loss(address, RADICALE_NOT_CONFIGURED)),
            Route::NoHost => access
                .losses
                .push(radicale::loss(address, RADICALE_NO_HOST)),
            Route::Ready(radicale, host) => match radicale.owner(address, host, cx.cancel)? {
                Owner::Listed => radicale.imports(address, &mut access)?,
                owner => access.losses.extend(owner.loss(address)),
            },
        }
        Ok(access)
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let user = self.user(account)?;
        let mut check = self.mail().check(Login::Passwordless, &user.login, cx)?;
        check.dav = match self.route(cx.host) {
            Route::Missing => Access::No(Reason::NotConfigured),
            Route::NoHost => Access::No(Reason::NeedsHostAccess),
            Route::Ready(radicale, host) => radicale
                .owner(&account.address, host, cx.cancel)?
                .access(&account.address),
        };
        Ok(check)
    }

    pub fn credential(
        &self,
        account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        Ok(match &self.user(account)?.hash {
            Some(hash) => Credential::Hash(RawHash::new(hash.expose())),
            None => Credential::None,
        })
    }

    pub fn settings(&self, account: &Principal, _cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        let mut losses: Vec<Loss> = Forward::of(&self.directory.forwards, &account.address)
            .iter()
            .map(Forward::loss)
            .collect();
        let Some(detail) =
            User::position(&self.users, &account.address).and_then(|index| self.details.get(index))
        else {
            return Ok(Settings { rows: None, losses });
        };
        let forwarding = detail
            .forward
            .as_ref()
            .map(|forward| forward.rules(FORWARDING_NAME, &mut losses))
            .unwrap_or_default();
        Ok(Settings {
            rows: Some(SettingsRows {
                url: self.plan.imap.as_str().into(),
                identities: None,
                vacation: Some(detail.vacation.clone()),
                rules: Some(RawRules::Empty),
                forwarding: Some(forwarding),
                sieve: None,
            }),
            losses,
        })
    }

    pub fn dkim(&self, domain: &DomainName, _cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        Ok(self
            .keys
            .binary_search_by(|(name, _)| name.cmp(domain))
            .ok()
            .and_then(|index| self.keys.get(index))
            .map(|(_, key)| key.clone()))
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/mailu/tests.rs"]
mod tests;
