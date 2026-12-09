/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use regex::Regex;
use serde::{Deserialize, Serialize};
use url::Url;
use vandelay_engine::import::dav::DavKindArg;
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::http::TlsPolicy;
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::token::registry::{CredentialDigest, TokenKey};
use vandelay_stalwart::provision::desired::DomainName;
use zeroize::Zeroizing;

mod access;
pub mod api;
pub mod error;
pub mod hashes;
pub mod inventory;
pub mod settings;
pub mod sieve;
pub mod soap;

use crate::error::ConnectError;
use crate::host::{HostAccess, HostCommand, HostError, ZmprovQuery};
use crate::mail::MailAccess;
use crate::model::{
    Access, Capabilities, Carrier, Cx, DkimKey, Inventory, Loss, Method, Pacing, Principal,
    PrincipalKind, Reason, Settings, SettingsCarrier, Surfaces,
};
use crate::plan::{
    Cleartext, HostAccessPlan, MasterForm, MasterUser, PlanSecrets, SecretRef, SecretSlot, TlsTrust,
};
use crate::rest::RestClient;
use crate::snapshots::{Pinned, Snapshot};
use api::{
    ALL_RESULTS, AccountAnswer, AccountQuery, BY_ID, BY_NAME, DIRECTORY_ATTRS, DIRECTORY_TYPES,
    DirectoryQuery, Domains, Found, ListAnswer, ListQuery, MAILBOX_SERVICE, MailboxAnswer,
    NoArguments, SETTINGS_ATTRS, SORT_BY_NAME, ServerQuery, Servers, TagAnswer,
};
use error::ZimbraError;
use hashes::{DKIM_ATTRS, DkimEntryError, Hashes};
use inventory::{Directory, List, Listing, MailboxState, Mailboxes, Reach};
use sieve::Tag;
use soap::{
    By, Endpoints, GET_ACCOUNT, GET_ALL_DOMAINS, GET_ALL_MAILBOXES, GET_ALL_SERVERS,
    GET_DISTRIBUTION_LIST, GET_FOLDER, GET_TAG, Op, Route, SEARCH_DIRECTORY, Soap,
};

const RETRIES: u32 = 3;
const ADMIN_SCOPE: &str = "zimbra-admin";
const MAX_BODY: u64 = 64 << 20;
const PAGE: u32 = 1000;
const MAX_ENTRIES: usize = 10_000_000;
const DELEGATED_SECONDS: u64 = 43_200;
const MILLIS: u64 = 1000;
const REUSE_SHARE: u64 = 2;
const DELEGATE_SCOPE: &str = "zimbra-delegate";
const SHORT_DELEGATION: &str = "Zimbra grants delegated calendar and contacts sign-ins a shorter lifetime than asked (zimbraAuthTokenLifetime); calendars and contacts reached after it has run out fail for that run:";
const COOKIE: &str = "Cookie";
const AUTH_COOKIE: &str = "ZM_AUTH_TOKEN=";
const DAV_ROOT: &str = "dav";
const PRINCIPALS: [&str; 2] = ["principals", "users"];
const DAV_HOMES: [DavKindArg; 2] = [DavKindArg::Caldav, DavKindArg::Carddav];
const DAV_CONNECTIONS: usize = 4;
const MULTIGET_BATCH: usize = 50;
const REST_CONNECTIONS: usize = 4;
const HASHES_UNREAD: &str = "the Zimbra password hashes could not be read on the host, so its accounts get temporary passwords; domain";
const HASH_AMBIGUOUS: &str = "the account list names this account more than once or with more than one userPassword, so its hash is not trusted";
const DKIM_HOST_REASON: &str = "its DKIMSelector and DKIMKey could not be read on the host";
const DKIM_ENTRY_REASON: &str = "its DKIMSelector and DKIMKey do not form a key";
const DKIM_HOST_FIX: &str = "an account-scope project carries no DKIM key and generates none, so this matters only in a server-scope project; there, to keep the current key and its DNS record, make `/opt/zimbra/bin/zmprov -l getDomain` run for the host access user (usually zimbra) and discover again, otherwise replace the DKIM record in DNS with the public key of the new key";
const DKIM_ENTRY_FIX: &str = "an account-scope project carries no DKIM key and generates none, so this matters only in a server-scope project; there, to keep the current key and its DNS record, set both attributes to the key it signs with and discover again, otherwise replace the DKIM record in DNS with the public key of the new key";
const SSH_FAILED: i32 = 255;
const IMAPS: &str = "imaps://";
const MAIL_FIELD: &str = "mail";
const URL_FIELD: &str = "url";
const INBOX: &str = "Inbox";
const IMAP_INBOX: &str = "(?i:INBOX)";
const SUBTREE: &str = "(?:/|$)";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub url: Url,
    pub admin: Box<str>,
    pub password: SecretRef,
    pub imap: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<Url>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostAccessPlan>,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        let mut secrets = PlanSecrets::new();
        secrets.push((SecretSlot::MasterPassword, &self.password));
        secrets
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.url)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        self.host.as_ref()
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.password.resolve_paths(project_root);
        if let Some(host) = &mut self.host {
            host.resolve_paths(project_root);
        }
    }

    pub fn imap_url(&self) -> Result<Url, ConnectError> {
        if let Some(url) = &self.imap {
            return Ok(url.clone());
        }
        let refused = || ConnectError::SourceUrl {
            field: "imap",
            url: self.url.as_str().into(),
        };
        let host = self.url.host_str().ok_or_else(refused)?;
        let mut text = String::with_capacity(IMAPS.len() + host.len());
        text.push_str(IMAPS);
        text.push_str(host);
        Url::parse(&text).map_err(|_| refused())
    }

    pub fn mail_url(&self) -> Result<Url, ConnectError> {
        let refused = |url: &Url| ConnectError::SourceUrl {
            field: MAIL_FIELD,
            url: url.as_str().into(),
        };
        let url = match &self.mail {
            Some(url) => url.clone(),
            None => {
                let mut url = self.url.clone();
                url.set_port(None).map_err(|()| refused(&self.url))?;
                url.set_path("");
                url.set_query(None);
                url.set_fragment(None);
                url
            }
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ConnectError::UrlCredentials(MAIL_FIELD));
        }
        if !RestClient::encrypted(&url) || url.query().is_some() || url.fragment().is_some() {
            return Err(refused(&url));
        }
        Ok(url)
    }
}

pub struct Source {
    plan: Plan,
    imap: Url,
    mail_soap: Url,
    master: MasterUser,
    snapshot: Snapshot,
    hashes: Mutex<HashMap<DomainName, Result<Hashes, Box<str>>>>,
}

#[derive(Debug, thiserror::Error)]
enum DkimUnread {
    #[error(transparent)]
    Host(HostError),
    #[error(transparent)]
    Entry(DkimEntryError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Issued {
    Fresh,
    Cached,
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        if plan.admin.trim().is_empty() {
            return Err(ZimbraError::NoAdmin.into());
        }
        let source = Source {
            imap: plan.imap_url()?,
            mail_soap: plan.mail_url()?,
            master: MasterUser {
                name: plan.admin.clone(),
                password: plan.password.clone(),
                form: MasterForm::Authzid,
            },
            plan: plan.clone(),
            snapshot: Snapshot::default(),
            hashes: Mutex::default(),
        };
        source.mail().validate()?;
        Ok(source)
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.imap,
            sieve: None,
            master: Some(&self.master),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    pub fn share(&mut self, snapshots: &Pinned) {
        self.snapshot = snapshots.handle();
    }

    #[cfg(vandelay_tests)]
    pub fn is_pinned_to(&self, snapshots: &Pinned) -> bool {
        self.snapshot.is_pinned_to(snapshots)
    }

    fn snapshot(&self, cx: &Cx<'_>) -> Result<Arc<Directory>, ConnectError> {
        self.snapshot.zimbra(|| self.directory(cx))
    }

    fn snapshot_of(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<Arc<Directory>, ConnectError> {
        let directory = self.snapshot(cx)?;
        match directory.reach(&account.address) {
            Some((MailboxState::Present { .. }, Reach::Imap)) => Ok(directory),
            _ if holds_no_mailbox(account) => Ok(directory),
            _ => self.snapshot.fresh_zimbra(|| self.directory(cx)),
        }
    }

    fn session(&self, cx: &Cx<'_>) -> Result<Soap, ConnectError> {
        let password = cx.secret(SecretSlot::MasterPassword, &self.plan.password)?;
        let session = cx.tokens.session(TokenKey::new(
            self.plan.url.as_str(),
            &self.plan.admin,
            ADMIN_SCOPE,
            None,
            CredentialDigest::secret(&password),
        ));
        Soap::open(
            Endpoints {
                admin: &self.plan.url,
                mail: &self.mail_soap,
            },
            &self.plan.admin,
            password,
            session,
            cx.client_options(RetryPolicy::new(RETRIES)),
            MAX_BODY,
        )
    }

    pub fn listing(&self, cx: &Cx<'_>) -> Result<Listing, ConnectError> {
        let soap = self.session(cx)?;
        let domains: Domains = soap.call(GET_ALL_DOMAINS, &NoArguments {}, Route::Any)?;
        let found = Found::search(&soap)?;
        let mut lists = Vec::with_capacity(found.lists.len());
        for entry in found.lists {
            let answer: ListAnswer = soap.call(
                GET_DISTRIBUTION_LIST,
                &ListQuery {
                    dl: By {
                        by: BY_ID,
                        value: &entry.id,
                    },
                    limit: ALL_RESULTS,
                },
                Route::Any,
            )?;
            let list = match answer.lists.into_iter().next() {
                Some(list) if !answer.more => list,
                _ => return Err(unexpected(GET_DISTRIBUTION_LIST, "not one complete list")),
            };
            lists.push(List {
                entry,
                dynamic: list.dynamic,
                members: list
                    .members
                    .into_iter()
                    .map(|member| member.address)
                    .collect(),
            });
        }
        Ok(Listing {
            domains: domains.domains,
            accounts: found.accounts,
            resources: found.resources,
            lists,
            mailboxes: Mailboxes::read(&soap)?,
        })
    }

    pub fn directory(&self, cx: &Cx<'_>) -> Result<Directory, ConnectError> {
        Ok(Directory::build(&self.listing(cx)?))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let soap = self.session(cx)?;
        soap.ready()?;
        let discovery = match soap.call::<_, Servers>(
            GET_ALL_SERVERS,
            &ServerQuery {
                service: MAILBOX_SERVICE,
            },
            Route::Any,
        ) {
            Ok(_) => Access::Yes(Method::ZimbraAdmin),
            Err(error @ ConnectError::Zimbra(ZimbraError::PermissionDenied { .. })) => {
                return Err(error);
            }
            Err(error) if error.is_cancelled() => return Err(error),
            Err(error) => Access::failed(error),
        };
        let host = match cx.host {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NeedsHostAccess),
        };
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: self.mail().probe_imap(cx),
                sieve: Access::No(Reason::NotProvided),
                calendars: Access::Untested,
                contacts: Access::Untested,
                files: Access::No(Reason::NotProvided),
                settings: Access::Untested,
                hashes: host.clone(),
                dkim: host,
                discovery,
            },
            settings_carrier: SettingsCarrier::Mixed {
                vacation: Carrier::Api,
                forwarding: Carrier::Api,
            },
            pacing: Pacing::Unlimited,
            host_connections: None,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let mut inventory = self.snapshot(cx)?.inventory.clone();
        let Some(host) = cx.host else {
            return Ok(inventory);
        };
        for domain in &mut inventory.domains {
            let loss = match Self::read_dkim(host, &domain.name, cx) {
                Ok(Some(key)) => {
                    domain.dkim_selectors.push(key.selector);
                    continue;
                }
                Ok(None) => continue,
                Err(DkimUnread::Host(error @ HostError::Failed { status, .. }))
                    if status.code().is_some_and(|code| code != SSH_FAILED) =>
                {
                    Loss::dkim_unread(
                        &domain.name,
                        format_args!("{DKIM_HOST_REASON}: {error}"),
                        DKIM_HOST_FIX,
                    )
                }
                Err(DkimUnread::Host(error)) => return Err(error.into()),
                Err(DkimUnread::Entry(error)) => match error.selector() {
                    Some(selector) => Loss::dkim_uncarried(
                        &domain.name,
                        selector,
                        format_args!("{DKIM_ENTRY_REASON}: {error}"),
                        DKIM_ENTRY_FIX,
                    ),
                    None => Loss::dkim_unread(
                        &domain.name,
                        format_args!("{DKIM_ENTRY_REASON}: {error}"),
                        DKIM_ENTRY_FIX,
                    ),
                },
            };
            inventory.losses.push(loss);
        }
        Ok(inventory)
    }

    pub fn settings(&self, account: &Principal, cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        if !matches!(
            account.kind,
            PrincipalKind::User | PrincipalKind::Shared | PrincipalKind::Resource { .. }
        ) {
            return Ok(Settings::default());
        }
        let soap = self.session(cx)?;
        let mut names = SETTINGS_ATTRS.to_vec();
        let answer: AccountAnswer = loop {
            let attrs = names.join(",");
            let error = match soap.call(
                GET_ACCOUNT,
                &AccountQuery {
                    account: By {
                        by: BY_NAME,
                        value: account.address.as_str(),
                    },
                    attrs: &attrs,
                },
                Route::Any,
            ) {
                Ok(answer) => break answer,
                Err(ConnectError::Zimbra(error)) => error,
                Err(error) => return Err(error),
            };
            let before = names.len();
            if let Some(unknown) = error.unknown_account_attribute() {
                names.retain(|name| *name != unknown);
            }
            if names.len() == before {
                return Err(error.into());
            }
        };
        let entry = answer
            .accounts
            .into_iter()
            .next()
            .ok_or_else(|| ConnectError::UnknownAccount(account.address.as_str().into()))?;
        let tags = match entry.attrs.sieve.as_deref() {
            Some(script) if sieve::needs_tag_ids(script.as_bytes()) => {
                self.tags(&soap, account, cx)?
            }
            _ => Vec::new(),
        };
        Ok(settings::convert(
            &account.address,
            &entry.attrs,
            &tags,
            self.imap.as_str(),
        ))
    }

    fn tags(
        &self,
        soap: &Soap,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<Vec<Tag>, ConnectError> {
        let address = &account.address;
        match self.snapshot_of(account, cx)?.reach(address) {
            Some((MailboxState::Present { .. }, reach)) if reach != Reach::Closed => {}
            _ => return Ok(Vec::new()),
        }
        let answer: TagAnswer =
            soap.call(GET_TAG, &NoArguments {}, Route::Account(address.as_str()))?;
        Ok(answer
            .tags
            .into_iter()
            .filter_map(|tag| {
                let id = tag.id.rsplit_once(':').map_or(&*tag.id, |(_, id)| id);
                Some(Tag {
                    id: id.parse().ok()?,
                    name: tag.name,
                })
            })
            .collect())
    }

    pub fn dkim(&self, domain: &DomainName, cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        let Some(host) = cx.host else {
            return Ok(None);
        };
        match Self::read_dkim(host, domain, cx) {
            Err(DkimUnread::Host(error @ HostError::Cancelled { .. })) => Err(error.into()),
            Err(unread) => Err(ZimbraError::DkimUnread {
                domain: domain.as_str().into(),
                reason: unread.to_string().into(),
            }
            .into()),
            Ok(key) => Ok(key),
        }
    }

    fn read_dkim(
        host: &HostAccess,
        domain: &DomainName,
        cx: &Cx<'_>,
    ) -> Result<Option<DkimKey>, DkimUnread> {
        let query = HostCommand::Zmprov(ZmprovQuery::Domain {
            domain,
            attrs: DKIM_ATTRS,
        });
        let output = Zeroizing::new(host.run(&query, cx.cancel).map_err(DkimUnread::Host)?);
        hashes::dkim_key(&output).map_err(DkimUnread::Entry)
    }
}

fn unexpected(op: Op, error: &str) -> ConnectError {
    ZimbraError::Malformed {
        request: op.request,
        error: error.into(),
    }
    .into()
}

fn origin(url: &Url, field: &'static str) -> Result<(BudgetKey, BudgetLimits), ConnectError> {
    match (url.host_str(), url.port_or_known_default()) {
        (Some(host), Some(port)) => Ok((
            BudgetKey::origin(url.scheme(), host, port),
            BudgetLimits::default(),
        )),
        _ => Err(ConnectError::SourceUrl {
            field,
            url: url.as_str().into(),
        }),
    }
}

fn holds_no_mailbox(account: &Principal) -> bool {
    matches!(
        account.kind,
        PrincipalKind::List { .. } | PrincipalKind::Group { .. } | PrincipalKind::Contact
    )
}

fn mountpoint_pattern(path: &str) -> Result<Regex, ConnectError> {
    let path = path.trim_start_matches('/');
    let (first, rest) = match path.split_once('/') {
        Some((first, rest)) => (first, Some(rest)),
        None => (path, None),
    };
    if first.is_empty() {
        return Err(unexpected(GET_FOLDER, "a mountpoint without a path"));
    }
    let mut pattern = String::with_capacity(2 * path.len() + IMAP_INBOX.len() + SUBTREE.len());
    pattern.push('^');
    if first.eq_ignore_ascii_case(INBOX) {
        pattern.push_str(IMAP_INBOX);
    } else {
        pattern.push_str(&regex::escape(first));
    }
    if let Some(rest) = rest {
        pattern.push('/');
        pattern.push_str(&regex::escape(rest));
    }
    pattern.push_str(SUBTREE);
    Regex::new(&pattern).map_err(|_| unexpected(GET_FOLDER, "a mountpoint path too long to match"))
}

impl Found {
    fn search(soap: &Soap) -> Result<Found, ConnectError> {
        let attrs = DIRECTORY_ATTRS.join(",");
        let mut found = Found::default();
        let mut offset = 0;
        loop {
            let page: Found = soap.call(
                SEARCH_DIRECTORY,
                &DirectoryQuery {
                    query: "",
                    types: DIRECTORY_TYPES,
                    attrs: &attrs,
                    max_results: ALL_RESULTS,
                    limit: PAGE,
                    offset,
                    sort_by: SORT_BY_NAME,
                },
                Route::Any,
            )?;
            let count = page.accounts.len() + page.resources.len() + page.lists.len();
            found.accounts.extend(page.accounts);
            found.resources.extend(page.resources);
            found.lists.extend(page.lists);
            offset += count;
            if !page.more && count < PAGE as usize {
                return Ok(found);
            }
            if count == 0 || offset > MAX_ENTRIES {
                return Err(unexpected(
                    SEARCH_DIRECTORY,
                    "more entries announced, none returned",
                ));
            }
        }
    }
}

impl Mailboxes {
    fn read(soap: &Soap) -> Result<Mailboxes, ConnectError> {
        let servers: Servers = soap.call(
            GET_ALL_SERVERS,
            &ServerQuery {
                service: MAILBOX_SERVICE,
            },
            Route::Any,
        )?;
        if servers.servers.is_empty() {
            return Err(unexpected(GET_ALL_SERVERS, "no mailbox server"));
        }
        let mut owners = Vec::new();
        for server in &servers.servers {
            let answer: MailboxAnswer = soap.call(
                GET_ALL_MAILBOXES,
                &NoArguments {},
                Route::Server(&server.id),
            )?;
            if answer.more {
                return Err(unexpected(GET_ALL_MAILBOXES, "a partial mailbox list"));
            }
            owners.extend(
                answer
                    .mailboxes
                    .into_iter()
                    .map(|mailbox| (mailbox.account, mailbox.size)),
            );
        }
        Ok(Mailboxes::new(
            servers
                .servers
                .into_iter()
                .map(|server| server.name)
                .collect(),
            owners,
        ))
    }
}


#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/zimbra/tests.rs"]
mod tests;
