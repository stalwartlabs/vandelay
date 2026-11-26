/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod directory;
pub mod endpoints;
pub mod plan;
mod settings;

use std::fmt::Write as _;
use std::fs;
use std::panic;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use smallvec::{SmallVec, smallvec};
#[cfg(vandelay_tests)]
use url::Url;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::graph::client::GraphClient;
use vandelay_engine::exchange::graph::error::GraphError;
use vandelay_engine::exchange::graph::oauth::APP_SCOPE;
use vandelay_engine::exchange::graph::types::{
    EventBodyFormat, MailboxKind, Surfaces as GraphSurfaces,
};
use vandelay_engine::exchange::oauth::{Authority, Dialect, app_roles};
use vandelay_engine::import::graph::{ContactPhotos, EventAttachments, GraphAuth, GraphImport};
use vandelay_engine::net::budget::{Budget, BudgetKey, BudgetLimits};
use vandelay_engine::net::encode::{Percent, SafeSet};
use vandelay_engine::net::http::{ClientOptions, TlsPolicy};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::token::entra::AppCertificate;
use vandelay_engine::net::token::registry::{CredentialDigest, TokenKey};
use vandelay_engine::net::token::{EntraApp, Grant, TokenSource};
use vandelay_engine::sync::cancel::Cancelled;
use vandelay_stalwart::provision::desired::DomainName;

use crate::error::ConnectError;
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Configured, Credential, Cx, DkimKey,
    Inventory, LoginForm, Loss, LossKind, Method, Pacing, Principal, Reason, Settings,
    SettingsCarrier, SettingsRows, Surfaces,
};
use crate::plan::SecretSlot;

pub use endpoints::Endpoints;
pub use plan::{AppCredentialRef, CertificateRef, ClientId, Plan, Tenant};

use directory::{
    Directory, GraphDomain, GraphGroup, GraphMember, GraphRoom, GraphUser, GroupKind, Purpose,
};

pub const MAILBOX_CONNECTIONS: usize = 4;
pub const MAILBOX_LIMITS: BudgetLimits = BudgetLimits {
    requests: 4,
    connections: 4,
};
pub const TENANT_LIMITS: BudgetLimits = BudgetLimits {
    requests: 32,
    connections: 32,
};
const DISCOVERY_RETRIES: u32 = 4;
const DISCOVERY_WORKERS: usize = 8;
const PAGE: usize = 999;
const ROOM_PAGE: usize = 100;
const FOLDER_PAGE: usize = 250;
const DEFAULT_TOP: usize = 100;
const EXCEPTION_WINDOW_YEARS: i32 = 5;
const FORWARDING_LOSS: &str = "mailbox-level forwarding (Exchange ForwardingSmtpAddress) cannot be read through Microsoft Graph and is not migrated; inbox rules that forward are migrated; check with 'Get-Mailbox | Where ForwardingSmtpAddress' and set it on Stalwart";
const ACCESS_LOSS: &str = "Microsoft 365 FullAccess and Send As permissions (who can open or send as a shared mailbox) are not migrated; grant them again on the target";
const PERMISSIONS_LOSS: &str = "Microsoft 365 folder permissions (calendars, contacts and mail folders shared with others) and delegates (Send on Behalf) are not migrated; share them again on the target";
const ITEM_ATTACHMENT_LOSS: &str = "an Outlook item attached to a message keeps its content but not the attachment name Outlook shows, because Graph's MIME does not carry it: an attached message or event arrives as an unnamed message/rfc822 part (an event as a message holding its iCalendar), an attached contact as a vCard file named after the contact";
const LOSSES: [(LossKind, &str); 4] = [
    (LossKind::Setting, FORWARDING_LOSS),
    (LossKind::Directory, ACCESS_LOSS),
    (LossKind::Directory, PERMISSIONS_LOSS),
    (LossKind::Item, ITEM_ATTACHMENT_LOSS),
];
const FORBIDDEN: u16 = 403;
const ROLES_UNREADABLE: &str = "the access token's roles could not be read";
const USERS: &str = "/users?$select=id,userPrincipalName,mail,displayName,proxyAddresses,accountEnabled,userType&$top=";
const GROUPS: &str = "/groups?$select=id,displayName,mail,mailEnabled,securityEnabled,groupTypes,proxyAddresses&$top=";
const DOMAINS: &str = "/domains?$select=id,isVerified";
const USER_BY_MAIL: &str = "/users?$select=id";
const GROUP_BY_MAIL: &str = "/groups?$select=id,mail,mailEnabled,securityEnabled,groupTypes";
const ROOMS: &str = "/places/microsoft.graph.room?$select=emailAddress,capacity&$top=";
const VALUE: &str = "value";
const ERROR: &str = "error";
const NEXT_LINK: &str = "@odata.nextLink";
const USER_PURPOSE: &str = "userPurpose";
const ID: &str = "id";

macro_rules! permissions {
    ($($surface:ident => [$($role:literal),+] needs $name:literal;)+) => {
        pub const REQUIRED_PERMISSIONS: &[&str] = &[$($name),+];

        struct Granted {
            roles_read: bool,
            $($surface: bool,)+
        }

        impl Granted {
            fn of(roles: Option<&[Box<str>]>) -> Granted {
                let roles_read = roles.is_some();
                let roles = roles.unwrap_or_default();
                Granted {
                    roles_read,
                    $($surface: roles.iter().any(|role| hashify::set!(role.as_bytes(), $($role),+)),)+
                }
            }

            $(
                fn $surface(&self) -> Access {
                    if self.$surface {
                        Access::Yes(Method::Graph)
                    } else if self.roles_read {
                        Access::No(Reason::MissingPermission($name))
                    } else {
                        Access::No(Reason::Failed(ROLES_UNREADABLE.into()))
                    }
                }
            )+
        }
    };
}

permissions! {
    directory => ["User.Read.All", "User.ReadWrite.All", "Directory.Read.All", "Directory.ReadWrite.All"] needs "User.Read.All";
    domains => ["Domain.Read.All", "Domain.ReadWrite.All", "Directory.Read.All", "Directory.ReadWrite.All"] needs "Domain.Read.All";
    groups => ["GroupMember.Read.All", "Group.Read.All", "Group.ReadWrite.All", "Directory.Read.All", "Directory.ReadWrite.All"] needs "GroupMember.Read.All";
    mail => ["Mail.Read", "Mail.ReadWrite"] needs "Mail.Read";
    settings => ["MailboxSettings.Read", "MailboxSettings.ReadWrite"] needs "MailboxSettings.Read";
    calendars => ["Calendars.Read", "Calendars.ReadWrite"] needs "Calendars.Read";
    contacts => ["Contacts.Read", "Contacts.ReadWrite"] needs "Contacts.Read";
    files => ["Files.Read.All", "Files.ReadWrite.All", "Sites.Read.All", "Sites.ReadWrite.All"] needs "Files.Read.All";
}

impl Granted {
    fn discovery(&self) -> Access {
        [
            self.directory(),
            self.domains(),
            self.groups(),
            self.settings(),
        ]
        .into_iter()
        .find(|access| !matches!(access, Access::Yes(_)))
        .unwrap_or(Access::Yes(Method::Graph))
    }
}

#[derive(Deserialize)]
struct Page<T> {
    value: Vec<T>,
}

impl<T: DeserializeOwned> Page<T> {
    fn read(page: Value) -> Result<Page<T>, GraphError> {
        let reason = if page.get(ERROR).is_some() {
            "list page carries an error"
        } else if !page.get(VALUE).is_some_and(Value::is_array) {
            "list page has no value array"
        } else if page.get(NEXT_LINK).is_some_and(|next| !next.is_string()) {
            "list page has an unusable nextLink"
        } else {
            return serde_json::from_value(page)
                .map_err(|error| GraphError::Malformed(error.to_string()));
        };
        Err(GraphError::Malformed(reason.to_owned()))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MailboxSettings {
    user_purpose: Option<Box<str>>,
}

#[derive(Deserialize)]
struct Resolved {
    id: Box<str>,
}

enum Mailbox {
    User(Box<str>),
    Group,
}

pub struct Source {
    plan: Plan,
    endpoints: Endpoints,
}

struct Session {
    client: GraphClient,
    token: TokenSource,
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        Ok(Source {
            plan: plan.clone(),
            endpoints: Endpoints::resolve()?,
        })
    }

    #[cfg(vandelay_tests)]
    pub fn retarget(&mut self, origin: &Url) {
        self.endpoints = Endpoints::at(origin);
    }

    fn authority(&self) -> Authority {
        self.endpoints.authority(&self.plan.tenant)
    }

    fn url(&self, path: &str, top: Option<usize>) -> String {
        let graph = &self.endpoints.graph;
        match top {
            Some(top) => format!("{graph}{path}{top}"),
            None => format!("{graph}{path}"),
        }
    }

    fn user_path(&self, id: &str) -> String {
        self.object_path("/users/", id)
    }

    fn object_path(&self, collection: &str, id: &str) -> String {
        let graph = &self.endpoints.graph;
        let mut path = String::with_capacity(graph.len() + collection.len() + id.len() + 64);
        path.push_str(graph);
        path.push_str(collection);
        Percent::encode_into(&mut path, id, SafeSet::Unreserved);
        path
    }

    fn mailbox_purpose(&self, client: &GraphClient, id: &str) -> Result<Purpose, GraphError> {
        let mut url = self.user_path(id);
        url.push_str("/mailboxSettings?$select=userPurpose");
        let answer = answered(client.get_json(&url)?, USER_PURPOSE, &url)?;
        let settings: MailboxSettings = serde_json::from_value(answer)
            .map_err(|error| GraphError::Malformed(error.to_string()))?;
        Ok(Purpose::parse(settings.user_purpose.as_deref()))
    }

    fn purposes(
        &self,
        client: &GraphClient,
        users: &[GraphUser],
    ) -> Vec<Result<Purpose, GraphError>> {
        let stop = AtomicBool::new(false);
        let chunk = users.len().div_ceil(DISCOVERY_WORKERS).max(1);
        thread::scope(|scope| {
            let workers: Vec<_> = users
                .chunks(chunk)
                .map(|part| {
                    let stop = &stop;
                    scope.spawn(move || {
                        let mut out = Vec::with_capacity(part.len());
                        for user in part {
                            if stop.load(Ordering::Relaxed) {
                                out.push(Err(GraphError::Cancelled(Cancelled)));
                                continue;
                            }
                            let purpose = self.mailbox_purpose(client, &user.id);
                            if matches!(
                                purpose,
                                Err(ref error) if !matches!(error, GraphError::Vanished) && !forbidden(error)
                            ) {
                                stop.store(true, Ordering::Relaxed);
                            }
                            out.push(purpose);
                        }
                        out
                    })
                })
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|payload| panic::resume_unwind(payload))
                })
                .collect()
        })
    }

    fn token(&self, cx: &Cx<'_>) -> Result<TokenSource, ConnectError> {
        let authority = self.authority();
        let key = |credential| {
            TokenKey::new(
                authority.as_str(),
                self.plan.client_id.as_str(),
                APP_SCOPE,
                None,
                credential,
            )
        };
        let app = || EntraApp {
            authority: authority.clone(),
            client_id: self.plan.client_id.as_str().into(),
            scope: APP_SCOPE,
            dialect: Dialect::Graph,
        };
        match &self.plan.credential {
            AppCredentialRef::Secret(secret) => {
                let secret = cx.secret(SecretSlot::ClientSecret, secret)?;
                cx.tokens
                    .source(key(CredentialDigest::secret(&secret)), cx.cancel, || {
                        Ok(Grant::ClientSecret { app: app(), secret })
                    })
            }
            AppCredentialRef::Certificate(CertificateRef {
                certificate,
                key: pem_key,
            }) => {
                let pem =
                    fs::read(certificate).map_err(|error| ConnectError::io(certificate, &error))?;
                let secret = cx.secret(SecretSlot::CertificateKey, pem_key)?;
                cx.tokens.source(
                    key(CredentialDigest::certificate(&pem, &secret)),
                    cx.cancel,
                    || {
                        AppCertificate::from_pem(secret.expose().as_bytes(), &pem)
                            .map(|parsed| Grant::ClientCertificate {
                                app: app(),
                                certificate: Arc::new(parsed),
                            })
                            .map_err(|error| ConnectError::Certificate {
                                path: certificate.clone(),
                                error: error.to_string().into(),
                            })
                    },
                )
            }
        }
    }

    fn session(&self, cx: &Cx<'_>) -> Result<Session, ConnectError> {
        let token = self.token(cx)?;
        let options = ClientOptions {
            retry: RetryPolicy::new(DISCOVERY_RETRIES),
            tls: TlsPolicy::Verify,
            logger: cx.logger.clone(),
            budget: Budget::default(),
            cancel: cx.cancel.clone(),
        };
        Ok(Session {
            client: GraphClient::new(token.clone(), options),
            token,
        })
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let session = self.session(cx)?;
        let token = session.token.token().map_err(graph_error)?;
        let roles = app_roles(token.expose());
        let granted = Granted::of(roles.as_deref());
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: granted.mail(),
                sieve: Access::No(Reason::NotProvided),
                calendars: granted.calendars(),
                contacts: granted.contacts(),
                files: granted.files(),
                settings: granted.settings(),
                hashes: Access::No(Reason::NotProvided),
                dkim: Access::No(Reason::NotProvided),
                discovery: granted.discovery(),
            },
            settings_carrier: SettingsCarrier::Separate,
            pacing: Pacing::Unlimited,
            host_connections: None,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let session = self.session(cx)?;
        let client = &session.client;
        let mut directory = Directory {
            domains: collect::<GraphDomain>(client, &self.url(DOMAINS, None))?,
            ..Directory::default()
        };
        let mut losses = Vec::new();
        let mut readable = false;
        let mut refused = None;
        let mut failed = None;
        let mut users = collect::<GraphUser>(client, &self.url(USERS, Some(PAGE)))?;
        users.retain(GraphUser::may_have_mailbox);
        let purposes = self.purposes(client, &users);
        for (user, purpose) in users.into_iter().zip(purposes) {
            match purpose {
                Ok(purpose) => {
                    readable = true;
                    directory.users.push((user, purpose));
                }
                Err(GraphError::Vanished) => losses.push(Loss::directory(format_args!(
                    "the account {} has no mailbox Microsoft Graph can read (not licensed for Exchange, a mail user, hosted on-premises, inactive, or still being provisioned); the account is not migrated; if Exchange is still provisioning it, run again once it is created",
                    user.mail.as_deref().unwrap_or(&user.id)
                ))),
                Err(error) if forbidden(&error) => {
                    losses.push(Loss::directory(format_args!(
                        "the mailbox of {} is not readable by the app; check application access policies",
                        user.mail.as_deref().unwrap_or(&user.id)
                    )));
                    refused = Some(error);
                }
                Err(error) => {
                    if failed
                        .as_ref()
                        .is_none_or(|first| matches!(first, GraphError::Cancelled(_)))
                    {
                        failed = Some(error);
                    }
                }
            }
        }
        if let Some(error) = failed {
            return Err(graph_error(error));
        }
        if let (false, Some(error)) = (readable, refused) {
            return Err(graph_error(error));
        }
        if directory
            .users
            .iter()
            .any(|(_, purpose)| matches!(purpose, Purpose::Room))
        {
            match collect::<GraphRoom>(client, &self.url(ROOMS, Some(ROOM_PAGE))) {
                Ok(rooms) => directory.rooms = rooms,
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => cx.logger.warn(format_args!(
                    "room capacities are not available ({error}); rooms are migrated without a capacity"
                )),
            }
        }
        for group in collect::<GraphGroup>(client, &self.url(GROUPS, Some(PAGE)))? {
            if group.kind().is_none() {
                continue;
            }
            let mut members = self.object_path("/groups/", &group.id);
            let _ = write!(members, "/members?$select=id,mail&$top={PAGE}");
            let members = match collect_graph::<GraphMember>(client, &members) {
                Ok(members) => members,
                Err(error) if forbidden(&error) => {
                    losses.push(Loss::directory(format_args!(
                        "the members of group {} are hidden from the app (Member.Read.Hidden); its memberships are not migrated",
                        group.mail.as_deref().unwrap_or(&group.id)
                    )));
                    Vec::new()
                }
                Err(error) => return Err(graph_error(error)),
            };
            directory.groups.push((group, members));
        }
        let mut inventory = directory.inventory();
        inventory.losses.append(&mut losses);
        inventory
            .losses
            .extend(LOSSES.into_iter().map(|(kind, detail)| Loss {
                kind,
                detail: detail.into(),
            }));
        Ok(inventory)
    }

    fn by_mail(&self, select: &str, address: &str) -> String {
        let graph = &self.endpoints.graph;
        let mut query = String::with_capacity(graph.len() + select.len() + address.len() + 32);
        query.push_str(graph);
        query.push_str(select);
        query.push_str("&$filter=mail%20eq%20%27");
        for (at, part) in address.split('\'').enumerate() {
            if at > 0 {
                query.push_str("%27%27");
            }
            Percent::encode_into(&mut query, part, SafeSet::Unreserved);
        }
        query.push_str("%27");
        query
    }

    fn resolve(&self, client: &GraphClient, account: &Principal) -> Result<Mailbox, ConnectError> {
        let address = account.address.as_str();
        let users = client
            .get_json(&self.by_mail(USER_BY_MAIL, address))
            .and_then(Page::<Resolved>::read)
            .map_err(graph_error)?;
        if let Ok([user]) = <[Resolved; 1]>::try_from(users.value) {
            return Ok(Mailbox::User(user.id));
        }
        let groups = client
            .get_json(&self.by_mail(GROUP_BY_MAIL, address))
            .and_then(Page::<GraphGroup>::read)
            .map_err(graph_error)?;
        match <[GraphGroup; 1]>::try_from(groups.value) {
            Ok([group]) if matches!(group.kind(), Some(GroupKind::Unified)) => Ok(Mailbox::Group),
            _ => Err(ConnectError::NoMailbox(address.into())),
        }
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let session = self.session(cx)?;
        let Mailbox::User(id) = self.resolve(&session.client, account)? else {
            return Ok(AccountAccess {
                imports: SmallVec::new(),
                losses: Vec::new(),
            });
        };
        let tenant: Box<str> = self.plan.tenant.as_str().into();
        let budgets = smallvec![
            (BudgetKey::Tenant(tenant.clone()), TENANT_LIMITS),
            (
                BudgetKey::GraphMailbox {
                    tenant,
                    mailbox: id.clone(),
                },
                MAILBOX_LIMITS,
            ),
        ];
        let import = GraphImport {
            auth: GraphAuth::Shared {
                authority: self.authority().into_string(),
                token: session.token,
            },
            api_base: self.endpoints.graph.as_ref().to_owned(),
            user_target: Some(id.into_string()),
            mailbox_kind: MailboxKind::Primary,
            surfaces: GraphSurfaces::ALL,
            event_body_format: EventBodyFormat::Text,
            graph_connections: MAILBOX_CONNECTIONS,
            top: DEFAULT_TOP,
            exception_window_years: EXCEPTION_WINDOW_YEARS,
            contact_photos: ContactPhotos::Fetch,
            event_attachments: EventAttachments::Fetch,
            source_change: SourceChange::Reject,
        };
        Ok(AccountAccess {
            losses: Vec::new(),
            imports: smallvec![Configured {
                import: import.into(),
                budgets,
            }],
        })
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        let session = self.session(cx)?;
        let client = &session.client;
        let Mailbox::User(id) = self.resolve(client, account)? else {
            return Ok(AccessCheck {
                login: LoginForm::Token,
                inbox: false,
                folders: 0,
                sieve: Access::No(Reason::NotProvided),
                dav: Access::No(Reason::NotProvided),
                settings: Access::No(Reason::NotProvided),
            });
        };
        let user = self.user_path(&id);
        let inbox_url = format!("{user}/mailFolders/inbox?$select=id");
        let inbox = match client
            .get_json(&inbox_url)
            .and_then(|answer| answered(answer, ID, &inbox_url))
        {
            Ok(_) => true,
            Err(GraphError::Vanished) => false,
            Err(error) => return Err(graph_error(error)),
        };
        let folders = if inbox {
            collect::<Resolved>(
                client,
                &format!("{user}/mailFolders?$select=id&$top={FOLDER_PAGE}"),
            )?
            .len()
        } else {
            0
        };
        let settings = match self.mailbox_purpose(client, &id) {
            Ok(_) => Access::Yes(Method::Graph),
            Err(error) if forbidden(&error) || matches!(error, GraphError::Vanished) => {
                Access::failed(error)
            }
            Err(error) => return Err(graph_error(error)),
        };
        Ok(AccessCheck {
            login: LoginForm::Token,
            inbox,
            folders: u32::try_from(folders).unwrap_or(u32::MAX),
            sieve: Access::No(Reason::NotProvided),
            dav: Access::No(Reason::NotProvided),
            settings,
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
        let session = self.session(cx)?;
        let client = &session.client;
        let Mailbox::User(id) = self.resolve(client, account)? else {
            return Ok(Settings::default());
        };
        let user = self.user_path(&id);
        let mut losses = Vec::new();
        let vacation = settings::vacation(client, &user, &mut losses)?;
        let rules = settings::rules(client, &user, &mut losses)?;
        Ok(Settings {
            rows: Some(SettingsRows {
                url: self.endpoints.graph.clone(),
                identities: None,
                vacation,
                rules,
                forwarding: Some(Vec::new()),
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

fn collect<T: DeserializeOwned>(client: &GraphClient, url: &str) -> Result<Vec<T>, ConnectError> {
    collect_graph(client, url).map_err(graph_error)
}

fn collect_graph<T: DeserializeOwned>(
    client: &GraphClient,
    url: &str,
) -> Result<Vec<T>, GraphError> {
    let mut out = Vec::new();
    client.paged_collect(url, &[], |page| {
        out.extend(Page::read(page)?.value);
        Ok(())
    })?;
    Ok(out)
}

fn answered(answer: Value, member: &str, url: &str) -> Result<Value, GraphError> {
    let reason = if answer.get(ERROR).is_some() {
        "carries an error"
    } else if answer.get(member).is_none() {
        "lacks it"
    } else {
        return Ok(answer);
    };
    Err(GraphError::Malformed(format!(
        "the answer to {url} for {member} {reason}"
    )))
}

fn forbidden(error: &GraphError) -> bool {
    matches!(
        error,
        GraphError::Auth {
            status: FORBIDDEN,
            ..
        }
    )
}

fn parse<T: DeserializeOwned>(value: Value) -> Result<T, ConnectError> {
    serde_json::from_value(value)
        .map_err(|error| graph_error(GraphError::Malformed(error.to_string())))
}

fn graph_error(error: impl Into<GraphError>) -> ConnectError {
    ConnectError::Engine(Error::from(error.into()))
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/microsoft/tests.rs"]
mod tests;
