/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::iter;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use url::Url;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::ews::client::EwsCredential;
use vandelay_engine::exchange::ews::parse::{FindFolderResponse, ResponseMessage};
use vandelay_engine::exchange::ews::types::{DistinguishedFolderId, MailboxKind, ResponseCode};
use vandelay_engine::exchange::ews::xml::{EwsRequest, FolderRef, FolderShape, Traversal};
use vandelay_engine::exchange::ews::{EwsClient, EwsError};
use vandelay_engine::import::ews::coordinator::SessionUrl;
use vandelay_engine::import::ews::{EwsAccess, EwsAuth, EwsImport, ItemEnumeration};
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::http::{LoggedUrl, TlsPolicy};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::token::Secret;
use vandelay_engine::rules::RawRules;
use vandelay_engine::rules::ews::{EwsRules, LegacyDns};
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};

mod directory;
pub mod error;
mod settings;

pub use directory::Directory;
pub use error::ExchangeError;

use crate::csv::{AccountRow, Column, MAX_FIELD, RowKind};
use crate::error::ConnectError;
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Configured, Credential, Cx, DkimKey, Domain,
    Inventory, LoginForm, Loss, LossKind, Method, Pacing, Principal, PrincipalKind, Reason,
    Settings, SettingsCarrier, SettingsRows, Surfaces,
};
use crate::plan::{HostAccessPlan, PlanSecrets, SecretRef, SecretSlot, TlsTrust, resolve};

const CHECK_RETRIES: u32 = 1;
const GET_FOLDER_RESPONSE: &str = "GetFolderResponseMessage";
const EWS_CONNECTIONS: usize = 4;
const GETITEM_BATCH: usize = 20;
const ATTACHMENT_BATCH: usize = 5;
const SETTINGS_RETRIES: u32 = 3;
const LOSSES: [(LossKind, &str); 7] = [
    (
        LossKind::Directory,
        "Exchange FullAccess and Send As permissions (who can open or send as a shared mailbox) are not migrated; grant them again on the target",
    ),
    (
        LossKind::Directory,
        "Exchange folder permissions (calendars, contacts and mail folders shared with others) and delegates (Send on Behalf) are not migrated; share them again on the target",
    ),
    (
        LossKind::Setting,
        "Outlook signatures, junk mail lists (safe and blocked senders) and room booking policies are not migrated",
    ),
    (
        LossKind::Rule,
        "client-only Outlook rules run only in Outlook and cannot be read from the server; they are not migrated",
    ),
    (
        LossKind::Item,
        "archive mailboxes and public folders are not migrated with the server; copy them with vandelay import exchange-ews and vandelay export",
    ),
    (
        LossKind::Item,
        "tasks, notes and journal entries are not migrated; only mail, calendars and contacts are read",
    ),
    (
        LossKind::Item,
        "the archive folder role is not carried; Archive migrates as a plain folder",
    ),
];
const LIST_LOSSES: [(LossKind, &str); 2] = [
    (
        LossKind::Setting,
        "Exchange forwarding is read from Active Directory only; with an account list it is not migrated",
    ),
    (
        LossKind::Directory,
        "Exchange aliases, quotas and disabled accounts are read from Active Directory only; with an account list they are not migrated, apart from the aliases and quotas the list carries",
    ),
];
const GROUP_MEMBERS_LOSS: &str = "the members of Exchange distribution groups are not migrated, because the account list has no members; add them on the target";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "PlanTable", into = "PlanTable")]
pub struct Plan {
    pub ews: Url,
    pub user: Box<str>,
    pub password: SecretRef,
    pub accounts: Accounts,
    pub tls: TlsTrust,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accounts {
    List(PathBuf),
    Directory(Directory),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanTable {
    ews: Url,
    user: Box<str>,
    password: SecretRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    accounts: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ldap: Option<Directory>,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    tls: TlsTrust,
}

impl TryFrom<PlanTable> for Plan {
    type Error = ExchangeError;

    fn try_from(table: PlanTable) -> Result<Plan, ExchangeError> {
        let accounts = match (table.accounts, table.ldap) {
            (Some(path), None) => Accounts::List(path),
            (None, Some(directory)) => Accounts::Directory(directory),
            (None, None) | (Some(_), Some(_)) => return Err(ExchangeError::AccountsOrDirectory),
        };
        Ok(Plan {
            ews: table.ews,
            user: table.user,
            password: table.password,
            accounts,
            tls: table.tls,
        })
    }
}

impl From<Plan> for PlanTable {
    fn from(plan: Plan) -> PlanTable {
        let (accounts, ldap) = match plan.accounts {
            Accounts::List(path) => (Some(path), None),
            Accounts::Directory(directory) => (None, Some(directory)),
        };
        PlanTable {
            ews: plan.ews,
            user: plan.user,
            password: plan.password,
            accounts,
            ldap,
            tls: plan.tls,
        }
    }
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        smallvec![(SecretSlot::MasterPassword, &self.password)]
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.ews)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        None
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        if let Accounts::List(path) = &mut self.accounts {
            resolve(project_root, path);
        }
        self.password.resolve_paths(project_root);
    }
}

pub struct Source {
    plan: Plan,
    rows: Vec<AccountRow>,
    budget: BudgetKey,
    url: SessionUrl,
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let url = plan.ews.as_str();
        let refused = || ExchangeError::Url(LoggedUrl(url).to_string().into());
        let session = SessionUrl::explicit(url).map_err(|_| refused())?;
        let (Some(host), Some(port)) = (plan.ews.host_str(), plan.ews.port_or_known_default())
        else {
            return Err(refused().into());
        };
        if plan.user.is_empty()
            || plan.user.len() > MAX_FIELD
            || plan
                .user
                .bytes()
                .any(|byte| byte == b':' || byte.is_ascii_control())
        {
            return Err(ExchangeError::ServiceUser.into());
        }
        let rows = match &plan.accounts {
            Accounts::List(path) => {
                let rows = AccountRow::read_file(path)?;
                if let Some((row, column)) = rows.iter().find_map(|row| {
                    let column = if row.password.is_some() {
                        Column::Password
                    } else if row.login.is_some() {
                        Column::Login
                    } else {
                        return None;
                    };
                    Some((row, column))
                }) {
                    return Err(ExchangeError::AccountColumn {
                        path: path.clone(),
                        line: row.line,
                        column: column.name(),
                    }
                    .into());
                }
                rows
            }
            Accounts::Directory(directory) => {
                directory.checked()?;
                Vec::new()
            }
        };
        Ok(Source {
            budget: BudgetKey::origin(plan.ews.scheme(), host, port),
            url: session,
            plan: plan.clone(),
            rows,
        })
    }

    fn mailbox<'a>(&'a self, account: &'a Principal) -> Result<Option<&'a str>, ConnectError> {
        if let Accounts::Directory(_) = self.plan.accounts {
            return Ok(match account.kind {
                PrincipalKind::Group { .. }
                | PrincipalKind::List { .. }
                | PrincipalKind::Contact => None,
                _ => Some(account.address.as_str()),
            });
        }
        let row = AccountRow::find(&self.rows, &account.address)
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))?;
        Ok((row.kind != RowKind::Group).then_some(row.address.as_str()))
    }

    fn password(&self, cx: &Cx<'_>) -> Result<Secret, ConnectError> {
        let password = cx.secret(SecretSlot::MasterPassword, &self.plan.password)?;
        if password.expose().is_empty() {
            return Err(ExchangeError::EmptyPassword.into());
        }
        Ok(password)
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let mailbox = self.mailbox(account)?;
        let mut check = AccessCheck {
            login: LoginForm::Impersonation,
            inbox: false,
            folders: 0,
            sieve: Access::No(Reason::NotProvided),
            dav: Access::No(Reason::NotProvided),
            settings: Access::No(Reason::NotProvided),
        };
        let Some(address) = mailbox else {
            return Ok(check);
        };
        let client = self.client(address, &self.password(cx)?, CHECK_RETRIES, cx);
        let refused = |error: EwsError| refused(address, error);
        let url = self.url.as_str();
        let inbox = client
            .call(
                url,
                &EwsRequest::GetFolder {
                    folders: &[FolderRef::Distinguished(DistinguishedFolderId::Inbox)],
                    shape: FolderShape::IdOnly,
                },
            )
            .map_err(refused)?;
        let messages =
            ResponseMessage::parse_all(&inbox.body, GET_FOLDER_RESPONSE).map_err(refused)?;
        check.inbox = match messages.iter().find_map(ResponseMessage::failure) {
            None if messages.is_empty() => {
                return Err(refused(EwsError::Malformed(
                    "GetFolder answered without a GetFolderResponseMessage".to_owned(),
                )));
            }
            None => true,
            Some(EwsError::Response { code, .. }) if code.names_no_folder() => false,
            Some(error) => return Err(refused(error)),
        };
        let folders = client
            .call(
                url,
                &EwsRequest::FindFolder {
                    parent: FolderRef::Distinguished(DistinguishedFolderId::MsgFolderRoot),
                    traversal: Traversal::Deep,
                    offset: 0,
                    page_size: 1,
                },
            )
            .and_then(|answer| FindFolderResponse::parse(&answer.body))
            .map_err(refused)?;
        check.folders = folders.total_in_view.unwrap_or(0);
        Ok(check)
    }

    fn client(&self, address: &str, password: &Secret, retries: u32, cx: &Cx<'_>) -> EwsClient {
        let client = EwsClient::new(
            EwsCredential::basic(&self.plan.user, password),
            cx.client_options(RetryPolicy::new(retries)),
        );
        client.set_anchor_mailbox(Some(address.to_owned()));
        client.set_impersonation(Some(address.to_owned()));
        client
    }

    pub fn probe(&self, _cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: Access::Untested,
                sieve: Access::No(Reason::NotProvided),
                calendars: Access::Untested,
                contacts: Access::Untested,
                files: Access::No(Reason::NotProvided),
                settings: Access::Untested,
                hashes: Access::No(Reason::NotProvided),
                dkim: Access::No(Reason::NotProvided),
                discovery: Access::Yes(match self.plan.accounts {
                    Accounts::List(_) => Method::Csv,
                    Accounts::Directory(_) => Method::Ldap,
                }),
            },
            settings_carrier: SettingsCarrier::Separate,
            pacing: Pacing::Unlimited,
            host_connections: None,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let Accounts::Directory(directory) = &self.plan.accounts else {
            return Ok(self.listed());
        };
        let mut losses: Vec<Loss> = LOSSES
            .iter()
            .map(|&(kind, detail)| Loss {
                kind,
                detail: detail.into(),
            })
            .collect();
        let listing = directory.read(&self.plan.user, &self.password(cx)?, cx, &mut losses)?;
        let (principals, memberships) = listing.principals(&mut losses);
        Ok(Inventory {
            domains: Domain::from_names(
                principals
                    .iter()
                    .flat_map(|principal| iter::once(&principal.address).chain(&principal.aliases))
                    .map(EmailAddress::domain)
                    .collect(),
            ),
            principals,
            memberships,
            losses,
        })
    }

    fn listed(&self) -> Inventory {
        let mut losses = Vec::with_capacity(LOSSES.len() + LIST_LOSSES.len() + 1);
        losses.extend(
            LOSSES
                .into_iter()
                .chain(LIST_LOSSES)
                .map(|(kind, detail)| Loss {
                    kind,
                    detail: detail.into(),
                }),
        );
        if self.rows.iter().any(|row| row.kind == RowKind::Group) {
            losses.push(Loss {
                kind: LossKind::Directory,
                detail: GROUP_MEMBERS_LOSS.into(),
            });
        }
        Inventory {
            domains: AccountRow::domains(&self.rows),
            principals: self
                .rows
                .iter()
                .map(|row| {
                    let mut principal = row.principal();
                    if row.kind == RowKind::Group {
                        principal.kind = PrincipalKind::Group { has_mailbox: false };
                    }
                    principal
                })
                .collect(),
            memberships: Vec::new(),
            losses,
        }
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let Some(address) = self.mailbox(account)? else {
            return Ok(AccountAccess {
                imports: SmallVec::new(),
                losses: Vec::new(),
            });
        };
        let password = self.password(cx)?;
        let import = EwsImport {
            url: Some(self.plan.ews.as_str().to_owned()),
            access: EwsAccess::Impersonate(address.into()),
            mailbox_kind: MailboxKind::Primary,
            auth: EwsAuth::Basic {
                user: self.plan.user.as_ref().to_owned(),
                password,
            },
            ews_connections: EWS_CONNECTIONS,
            getitem_batch: GETITEM_BATCH,
            attachment_batch: ATTACHMENT_BATCH,
            enumeration: ItemEnumeration::SyncFolderItems,
            source_change: SourceChange::Reject,
        };
        Ok(AccountAccess {
            imports: smallvec![Configured {
                import: import.into(),
                budgets: smallvec![(self.budget.clone(), BudgetLimits::default())],
            }],
            losses: Vec::new(),
        })
    }

    pub fn credential(
        &self,
        _account: &Principal,
        _cx: &Cx<'_>,
    ) -> Result<Credential, ConnectError> {
        Ok(Credential::None)
    }

    pub fn settings(&self, account: &Principal, cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        let Some(address) = self.mailbox(account)? else {
            return Ok(Settings::default());
        };
        let password = self.password(cx)?;
        let client = self.client(address, &password, SETTINGS_RETRIES, cx);
        let url = self.url.as_str();
        let mut losses = Vec::new();
        let vacation = settings::vacation(&client, url, address, &mut losses)?;
        let parsed = settings::inbox_rules(&client, url, address, &mut losses)?;
        let dns = parsed
            .as_deref()
            .map(settings::legacy_recipients)
            .unwrap_or_default();
        let (legacy, forwarding) = match &self.plan.accounts {
            Accounts::Directory(directory) => {
                let found =
                    directory.lookup(&self.plan.user, &password, address, &dns, cx, &mut losses)?;
                let forwarding = found
                    .forward
                    .as_ref()
                    .map(|forward| forward.rules(&mut losses))
                    .unwrap_or_default();
                (found.legacy, forwarding)
            }
            Accounts::List(_) => {
                if !dns.is_empty() {
                    losses.push(settings::no_directory());
                }
                (LegacyDns::default(), Vec::new())
            }
        };
        drop(dns);
        let rules = match parsed {
            Some(parsed) => Some(RawRules::Ews(EwsRules::adapt(parsed, &legacy))),
            None if !forwarding.is_empty() => Some(RawRules::Empty),
            None => None,
        };
        Ok(Settings {
            rows: Some(SettingsRows {
                url: self.plan.ews.as_str().into(),
                identities: None,
                vacation: Some(vacation),
                rules,
                forwarding: Some(forwarding),
                sieve: None,
            }),
            losses,
        })
    }

    pub fn dkim(
        &self,
        _domain: &DomainName,
        _cx: &Cx<'_>,
    ) -> Result<Option<DkimKey>, ConnectError> {
        Ok(None)
    }
}

fn refused(address: &str, error: EwsError) -> ConnectError {
    match &error {
        EwsError::SoapFault { code, .. } | EwsError::Response { code, .. }
            if *code == ResponseCode::ImpersonateUserDenied =>
        {
            ExchangeError::ImpersonationRefused(address.into()).into()
        }
        _ => ConnectError::Engine(Error::from(error)),
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/exchange/tests.rs"]
mod tests;
