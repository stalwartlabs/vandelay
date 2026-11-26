/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use url::Url;
use vandelay_engine::net::http::TlsPolicy;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

use crate::csv::{AccountRow, MAX_FIELD, RowKind};
use crate::error::ConnectError;
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Credential, Cx, DkimKey, Inventory, Loss,
    LossKind, Method, Pacing, Principal, RawHash, Reason, Settings, SettingsCarrier, Surfaces,
};
use crate::plan::{
    Cleartext, HostAccessPlan, MasterUser, PlanSecrets, PlanValueError, SecretRef, SecretSlot,
    TlsTrust, resolve,
};

const PLAIN_PREFIX: &[u8] = b"{PLAIN}";
const NO_DIRECTORY: &str = "an IMAP server has no directory that vandelay can read: only the accounts in the accounts file are migrated, and they get aliases, display names and quotas only from its aliases, display_name and quota columns; domains come from their addresses, no lists, groups or domain aliases are created, and calendars, contacts, files, DKIM keys and passwords are not read, so every account gets a temporary password";
const NO_DIRECTORY_USER: &str = "an IMAP server has no directory that vandelay can read: the account is migrated without aliases, display name or quota, and its calendars, contacts, files and DKIM key are not read";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PlanTable", into = "PlanTable")]
pub struct Plan {
    pub imap: Url,
    pub sieve: Option<Url>,
    pub accounts: Accounts,
    pub master: Option<MasterUser>,
    pub cleartext: Cleartext,
    pub tls: TlsTrust,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accounts {
    List(PathBuf),
    User(UserLogin),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserLogin {
    pub address: EmailAddress,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<Box<str>>,
    pub password: SecretRef,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanTable {
    imap: Url,
    sieve: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accounts: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    user: Option<UserLogin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    master: Option<MasterUser>,
    #[serde(default)]
    cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    tls: TlsTrust,
}

impl TryFrom<PlanTable> for Plan {
    type Error = PlanValueError;

    fn try_from(table: PlanTable) -> Result<Plan, PlanValueError> {
        let accounts = match (table.accounts, table.user) {
            (Some(path), None) => Accounts::List(path),
            (None, Some(_)) if table.master.is_some() => {
                return Err(PlanValueError::MasterWithUser);
            }
            (None, Some(user)) => Accounts::User(user.checked()?),
            (None, None) | (Some(_), Some(_)) => return Err(PlanValueError::AccountsOrUser),
        };
        Ok(Plan {
            imap: table.imap,
            sieve: table.sieve,
            accounts,
            master: table.master,
            cleartext: table.cleartext,
            tls: table.tls,
        })
    }
}

impl From<Plan> for PlanTable {
    fn from(plan: Plan) -> PlanTable {
        let (accounts, user) = match plan.accounts {
            Accounts::List(path) => (Some(path), None),
            Accounts::User(user) => (None, Some(user)),
        };
        PlanTable {
            imap: plan.imap,
            sieve: plan.sieve,
            accounts,
            user,
            master: plan.master,
            cleartext: plan.cleartext,
            tls: plan.tls,
        }
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        let master = self
            .master
            .iter()
            .map(|master| (SecretSlot::MasterPassword, &master.password));
        let user = match &self.accounts {
            Accounts::List(_) => None,
            Accounts::User(user) => {
                Some((SecretSlot::AccountPassword(&user.address), &user.password))
            }
        };
        master.chain(user).collect()
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.imap)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        None
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        match &mut self.accounts {
            Accounts::List(path) => resolve(project_root, path),
            Accounts::User(user) => user.password.resolve_paths(project_root),
        }
        if let Some(master) = &mut self.master {
            master.resolve_paths(project_root);
        }
    }
}

impl UserLogin {
    fn checked(mut self) -> Result<UserLogin, PlanValueError> {
        match self.login.as_deref() {
            Some("") => self.login = None,
            Some(login)
                if login.len() > MAX_FIELD || login.bytes().any(|byte| byte.is_ascii_control()) =>
            {
                return Err(PlanValueError::UserLogin);
            }
            _ => {}
        }
        Ok(self)
    }

    fn row(&self) -> AccountRow {
        AccountRow {
            line: 0,
            address: self.address.clone(),
            target: None,
            kind: RowKind::User,
            login: self.login.clone(),
            password: Some(self.password.clone()),
            aliases: SmallVec::new(),
            display_name: None,
            quota: None,
        }
    }
}

pub struct Source {
    plan: Plan,
    rows: Vec<AccountRow>,
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let source = Source {
            plan: plan.clone(),
            rows: match &plan.accounts {
                Accounts::List(path) => AccountRow::read_file(path)?,
                Accounts::User(user) => vec![user.row()],
            },
        };
        source.mail().validate()?;
        Ok(source)
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.plan.imap,
            sieve: self.plan.sieve.as_ref(),
            master: self.plan.master.as_ref(),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn row(&self, account: &Principal) -> Result<&AccountRow, ConnectError> {
        AccountRow::find(&self.rows, &account.address)
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))
    }

    fn login<'a>(&'a self, row: &'a AccountRow) -> Result<Login<'a>, ConnectError> {
        Login::choose(
            self.plan.master.as_ref(),
            row.password.as_ref(),
            &row.address,
        )
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let mail = self.mail();
        let sieve = match self.plan.sieve {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NotConfigured),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail.probe_imap(cx),
                settings: sieve.clone(),
                sieve,
                calendars: Access::No(Reason::NotProvided),
                contacts: Access::No(Reason::NotProvided),
                files: Access::No(Reason::NotProvided),
                hashes: Access::No(Reason::NotProvided),
                dkim: Access::No(Reason::NotProvided),
                discovery: match self.plan.accounts {
                    Accounts::List(_) => Access::Yes(Method::Csv),
                    Accounts::User(_) => Access::No(Reason::NotConfigured),
                },
            },
            settings_carrier: SettingsCarrier::Sieve,
            pacing: Pacing::Unlimited,
            host_connections: self.mail().host_connections,
        })
    }

    pub fn inventory(&self, _cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let unread = match self.plan.accounts {
            Accounts::List(_) => NO_DIRECTORY,
            Accounts::User(_) => NO_DIRECTORY_USER,
        };
        Ok(Inventory {
            domains: AccountRow::domains(&self.rows),
            principals: self.rows.iter().map(AccountRow::principal).collect(),
            memberships: Vec::new(),
            losses: vec![Loss {
                kind: LossKind::Directory,
                detail: unread.into(),
            }],
        })
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let row = self.row(account)?;
        Ok(AccountAccess {
            imports: self.mail().imports(self.login(row)?, row.login(), cx)?,
            losses: Vec::new(),
        })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let row = self.row(account)?;
        self.mail().check(self.login(row)?, row.login(), cx)
    }

    pub fn credential(&self, account: &Principal, cx: &Cx<'_>) -> Result<Credential, ConnectError> {
        let Accounts::User(user) = &self.plan.accounts else {
            return Ok(Credential::None);
        };
        if user.address != account.address {
            return Err(ConnectError::UnknownAccount(
                account.address.as_str().into(),
            ));
        }
        let password = cx.secret(SecretSlot::AccountPassword(&user.address), &user.password)?;
        let password = password.expose().as_bytes();
        let mut value = Zeroizing::new(Vec::with_capacity(PLAIN_PREFIX.len() + password.len()));
        value.extend_from_slice(PLAIN_PREFIX);
        value.extend_from_slice(password);
        Ok(Credential::Hash(RawHash::new(&value)))
    }

    pub fn settings(&self, _account: &Principal, _cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        Ok(Settings::default())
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
#[path = "../../../../../vandelay-tests/unit/connect/src/imap/tests.rs"]
mod tests;
