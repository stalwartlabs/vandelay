/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::Path;

use serde::{Deserialize, Serialize};
use smallvec::smallvec;
use url::Url;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

pub mod sogo;
pub mod sql;
pub mod vmail;

pub use sogo::SogoPlan;
pub use sql::{Database, Engine, SqlError};

use crate::dovecot::inventory::{Directory, Forward};
use crate::dovecot::passwd::User;
use crate::error::ConnectError;
use crate::host::HostCommand;
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Credential, Cx, DkimKey, Groupware,
    Inventory, Loss, LossKind, Method, Pacing, Principal, PrincipalKind, RawHash, Reason, Settings,
    SettingsCarrier, Surfaces,
};
use crate::plan::{Cleartext, HostAccessPlan, MasterUser, PlanSecrets, SecretSlot, TlsTrust};
use crate::sogo::Sogo;
use vmail::{Link, Links, Vmail};

const SIEVE_OFF: &str = "Sieve is turned off for this mailbox in iRedMail (enablesieve, or enablesievesecured over TLS, is 0) and ManageSieve refuses it even to the master user; its filters are not read, so recreate them on the target or turn it on for the migration";
const IMAP_PLAIN: &str = "imap";
const SIEVE_PLAIN: &str = "sieve";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub imap: Url,
    pub sieve: Option<Url>,
    pub master: MasterUser,
    pub host: HostAccessPlan,
    #[serde(default)]
    pub sql: Sql,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sogo: Option<SogoPlan>,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SqlFields")]
pub struct Sql {
    engine: Engine,
    database: Database,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlFields {
    #[serde(default)]
    engine: Engine,
    #[serde(default)]
    database: Database,
}

impl Sql {
    pub fn new(engine: Engine, database: Database) -> Result<Sql, SqlError> {
        engine.check(&database)?;
        Ok(Sql { engine, database })
    }

    pub const fn engine(&self) -> Engine {
        self.engine
    }

    pub const fn database(&self) -> &Database {
        &self.database
    }

    pub(crate) fn postgres(database: &'static str) -> Sql {
        Sql {
            engine: Engine::Postgres,
            database: Database::plain(database),
        }
    }
}

impl TryFrom<SqlFields> for Sql {
    type Error = SqlError;

    fn try_from(fields: SqlFields) -> Result<Sql, SqlError> {
        Sql::new(fields.engine, fields.database)
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        let mut secrets: PlanSecrets<'_> =
            smallvec![(SecretSlot::MasterPassword, &self.master.password)];
        if let Some(sogo) = &self.sogo {
            secrets.push((SecretSlot::AccountPassword(&sogo.user), &sogo.password));
        }
        secrets
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.imap)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        Some(&self.host)
    }

    pub fn links(&self) -> Links {
        Links {
            imap: Link::of(&self.imap, IMAP_PLAIN, self.cleartext),
            sieve: self.sieve.as_ref().map_or(Link::Secured, |url| {
                Link::of(url, SIEVE_PLAIN, self.cleartext)
            }),
        }
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.master.resolve_paths(project_root);
        self.host.resolve_paths(project_root);
        if let Some(sogo) = &mut self.sogo {
            sogo.resolve_paths(project_root);
        }
    }
}

pub struct Source {
    plan: Plan,
    users: Vec<User>,
    sieve_off: Vec<EmailAddress>,
    directory: Directory,
    sogo: Option<Sogo>,
}

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let host = cx
            .host
            .ok_or(ConnectError::NeedsHostAccess("the iRedMail vmail database"))?;
        let Sql { engine, database } = &plan.sql;
        let vmail = Vmail::read(*engine, plan.links(), |query| {
            let command = HostCommand::Sql {
                engine: engine.host(),
                database: database.as_str(),
                query: engine.query(query),
            };
            Ok(Zeroizing::new(host.run(&command, cx.cancel)?))
        })?;
        Source::from_vmail(plan, vmail)
    }

    fn from_vmail(plan: &Plan, vmail: Vmail) -> Result<Source, ConnectError> {
        let Vmail {
            users,
            names,
            sieve_off,
            postfix,
            sizes,
        } = vmail;
        let mut directory = Directory::build(&users, Some(postfix), None);
        sizes.fill(&mut directory.inventory.principals);
        for principal in &mut directory.inventory.principals {
            if principal.kind == PrincipalKind::User
                && let Some(Some(name)) =
                    User::position(&users, &principal.address).and_then(|index| names.get(index))
            {
                principal.display = Some(name.clone());
            }
        }
        let source = Source {
            plan: plan.clone(),
            users,
            sieve_off,
            directory,
            sogo: plan.sogo.as_ref().map(SogoPlan::sogo).transpose()?,
        };
        source.mail().validate()?;
        Ok(source)
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.plan.imap,
            sieve: self.plan.sieve.as_ref(),
            master: Some(&self.plan.master),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn user(&self, account: &Principal) -> Result<&User, ConnectError> {
        User::find(&self.users, &account.address)
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))
    }

    fn login<'a>(&'a self, account: &'a Principal) -> Result<(Login<'a>, &'a User), ConnectError> {
        let user = self.user(account)?;
        let login = Login::choose(Some(&self.plan.master), None, &account.address)?;
        Ok((login, user))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let mail = self.mail();
        let sieve = match self.plan.sieve {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        let dav = match self.sogo {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail.probe_imap(cx),
                settings: sieve.clone(),
                sieve,
                calendars: dav.clone(),
                contacts: dav,
                files: Access::No(Reason::NotProvided),
                hashes: Access::Yes(Method::IredmailSql),
                dkim: Access::No(Reason::NotProvided),
                discovery: Access::Yes(Method::IredmailSql),
            },
            settings_carrier: SettingsCarrier::Sieve,
            pacing: Pacing::Unlimited,
            host_connections: mail.host_connections,
        })
    }

    pub fn inventory(&self, _cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        Ok(self.directory.inventory.clone())
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let (login, user) = self.login(account)?;
        if user.disabled {
            let mut access = AccountAccess::disabled(account);
            if cx.groupware == Groupware::Read {
                access.losses.push(match self.sogo {
                    Some(_) => sogo::disabled(&account.address),
                    None => sogo::not_configured(&account.address),
                });
            }
            return Ok(access);
        }
        let mut access = AccountAccess {
            imports: self.mail().imports(login, &user.login, cx)?,
            losses: Vec::new(),
        };
        if cx.groupware == Groupware::Read {
            match &self.sogo {
                Some(sogo) => sogo.access(&account.address, cx, &mut access)?,
                None => access.losses.push(sogo::not_configured(&account.address)),
            }
        }
        Ok(access)
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let (login, user) = self.login(account)?;
        if user.disabled {
            return login.disabled_check(account);
        }
        if let Some(sogo) = &self.sogo
            && cx.groupware == Groupware::Read
        {
            sogo.check(cx)?;
        }
        self.mail().check(login, &user.login, cx)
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
        let forwards = Forward::of(&self.directory.forwards, &account.address);
        let mut losses = Vec::with_capacity(forwards.len() + 1);
        losses.extend(forwards.iter().map(Forward::loss));
        if self.plan.sieve.is_some() && self.sieve_off.binary_search(&account.address).is_ok() {
            losses.push(Loss {
                kind: LossKind::Rule,
                detail: SIEVE_OFF.into(),
            });
        }
        Ok(Settings { rows: None, losses })
    }

    pub fn dkim(
        &self,
        _domain: &DomainName,
        _cx: &Cx<'_>,
    ) -> Result<Option<DkimKey>, ConnectError> {
        Ok(None)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/iredmail/tests.rs"]
mod tests;
