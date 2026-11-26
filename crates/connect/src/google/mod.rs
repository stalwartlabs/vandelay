/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

pub mod access;
pub mod directory;
pub mod endpoints;
pub mod plan;
mod settings;

use std::sync::Arc;

use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use url::Url;
use vandelay_engine::error::Error;
use vandelay_engine::exchange::oauth::{OAuthError, OAuthFailure};
use vandelay_engine::net::budget::Budget;
use vandelay_engine::net::http::{ClientOptions, TlsPolicy};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::net::token::google::{KeyFileError, SCOPE_IMAP_ADMIN, ServiceAccount};
use vandelay_engine::net::token::registry::{CredentialDigest, TokenKey};
use vandelay_engine::net::token::{Grant, Secret, TokenSource};

use crate::error::ConnectError;
use crate::model::{
    Access, Capabilities, Cx, Inventory, Method, Pacing, Reason, SettingsCarrier, Surfaces,
};
use crate::plan::{PlanValueError, SecretRef, SecretSlot};
use crate::rest::{Call, RestAuth, RestClient, RestError, RestProfile};

pub use endpoints::Endpoints;
pub use plan::{Plan, Route};

use directory::{
    Directory, GoogleDomain, GoogleDomainAlias, GoogleGroup, GoogleMember, GoogleResource,
    GoogleUser, GroupSettings,
};

macro_rules! scopes {
    (
        directory: [$first:literal $(, $rest:literal)* $(,)?],
        settings: [$settings:literal $(, $more:literal)* $(,)?],
        groupware: [$calendar:literal, $contacts:literal $(,)?],
        other_contacts: $other:literal $(,)?
    ) => {
        pub const DIRECTORY_SCOPES: &str = concat!($first $(, " ", $rest)*);
        pub const SETTINGS_SCOPES: &str = concat!($settings $(, " ", $more)*);
        pub const GROUPWARE_SCOPES: &str = concat!($calendar, " ", $contacts);
        pub const GROUPWARE_OTHER_SCOPES: &str = concat!($calendar, " ", $contacts, " ", $other);
        pub const OTHER_CONTACTS_SCOPE: &str = $other;
        pub const DWD_SCOPES: &[&str] =
            &[$first, $($rest,)* $settings, $($more,)* $calendar, $contacts];
    };
}

pub const IMAP_ROUTE_SCOPES: &[&str] = &[SCOPE_IMAP_ADMIN];

scopes!(
    directory: [
        "https://www.googleapis.com/auth/admin.directory.user.readonly",
        "https://www.googleapis.com/auth/admin.directory.group.readonly",
        "https://www.googleapis.com/auth/admin.directory.domain.readonly",
        "https://www.googleapis.com/auth/admin.directory.resource.calendar.readonly",
    ],
    settings: ["https://www.googleapis.com/auth/gmail.readonly"],
    groupware: [
        "https://www.googleapis.com/auth/calendar.readonly",
        "https://www.googleapis.com/auth/contacts.readonly",
    ],
    other_contacts: "https://www.googleapis.com/auth/contacts.other.readonly",
);

pub const GROUPS_SETTINGS_SCOPE: &str = "https://www.googleapis.com/auth/apps.groups.settings";
pub const OPTIONAL_DWD_SCOPES: &[&str] = &[GROUPS_SETTINGS_SCOPE, OTHER_CONTACTS_SCOPE];

pub const DAILY_IMAP_BYTES: u64 = 2_500_000_000;
const CUSTOMER: &str = "my_customer";
const DISCOVERY_RETRIES: u32 = 4;
const MAX_BODY: u64 = 16 << 20;
const MAX_PAGES: usize = 10_000;
const USER_PAGE: &str = "500";
const GROUP_PAGE: &str = "200";
const RESOURCE_PAGE: &str = "500";
const USER_FIELDS: &str = "nextPageToken,users(id,primaryEmail,name/fullName,aliases,nonEditableAliases,suspended,archived,isMailboxSetup)";
const GROUP_FIELDS: &str = "nextPageToken,groups(id,email,name,aliases,nonEditableAliases)";
const MEMBER_FIELDS: &str = "nextPageToken,members(id,email,type,delivery_settings)";
const SETTINGS_FIELDS: &str = "enableCollaborativeInbox,whoCanPostMessage,isArchived";
const ADMIN_FIELDS: &str = "isAdmin";
const RESOURCE_FIELDS: &str =
    "nextPageToken,items(resourceId,resourceEmail,resourceName,resourceCategory,capacity)";
const DIRECTORY_PROTO: &str = "Google Directory";
const GROUPS_SETTINGS_PROTO: &str = "Google Groups Settings";
const GMAIL_PROTO: &str = "Gmail";
const ERROR_MEMBER: &str = "error";

struct Answer<T>(T);

impl<'de, T: DeserializeOwned> Deserialize<'de> for Answer<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let answer = Map::<String, Value>::deserialize(deserializer)?;
        if answer.contains_key(ERROR_MEMBER) {
            return Err(D::Error::custom("the answer carries an error"));
        }
        T::deserialize(Value::Object(answer))
            .map(Answer)
            .map_err(D::Error::custom)
    }
}

struct AskedSettings(GroupSettings);

impl<'de> Deserialize<'de> for AskedSettings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let settings = GroupSettings::deserialize(deserializer)?;
        if settings.enable_collaborative_inbox.is_none()
            && settings.who_can_post_message.is_none()
            && settings.is_archived.is_none()
        {
            return Err(D::Error::custom(
                "the answer carries none of the settings asked for",
            ));
        }
        Ok(AskedSettings(settings))
    }
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct Page<T> {
    #[serde(
        default,
        deserialize_with = "present",
        rename = "items",
        alias = "users",
        alias = "groups",
        alias = "members",
        alias = "domains",
        alias = "domainAliases"
    )]
    entries: Option<Vec<T>>,
    #[serde(default, rename = "nextPageToken")]
    next: Option<Box<str>>,
}

#[derive(Clone, Copy)]
enum EmptyList {
    Omitted,
    Impossible(&'static str),
}

#[derive(Deserialize)]
struct AdminFlag {
    #[serde(default, rename = "isAdmin")]
    is_admin: bool,
}

#[derive(Deserialize)]
struct KeyIdentity {
    client_email: Box<str>,
}

pub struct Source {
    plan: Plan,
    endpoints: Endpoints,
}

struct ServiceKey {
    json: Secret,
    client_email: Box<str>,
}

struct Session {
    directory: RestClient,
    groups_settings: Option<RestClient>,
}

impl Session {
    fn verify_groups_settings(&self) -> Result<(), ConnectError> {
        let Some(groups_settings) = &self.groups_settings else {
            return Ok(());
        };
        let Answer(page): Answer<Page<GoogleGroup>> = self
            .directory
            .get("groups")
            .query("customer", CUSTOMER)
            .query("maxResults", "1")
            .query("fields", GROUP_FIELDS)
            .fetch()?;
        if let Some(group) = page.entries.iter().flatten().next() {
            groups_settings
                .get("")
                .segment(&group.email)
                .query("alt", "json")
                .query("fields", SETTINGS_FIELDS)
                .fetch::<Answer<AskedSettings>>()?;
        }
        Ok(())
    }
}

impl Source {
    pub fn from_plan(plan: &Plan, _cx: &Cx<'_>) -> Result<Source, ConnectError> {
        Ok(Source {
            plan: plan.clone(),
            endpoints: Endpoints::resolve()?,
        })
    }

    #[cfg(vandelay_tests)]
    pub fn with_test_origin(
        plan: &Plan,
        http: Url,
        imap: Option<Url>,
    ) -> Result<Source, ConnectError> {
        let endpoints = endpoints::test_origin::derive(Some(http), imap)?.ok_or_else(|| {
            ConnectError::Engine(Error::Usage("the Google test origin is required".into()))
        })?;
        Ok(Source {
            plan: plan.clone(),
            endpoints,
        })
    }

    fn options(cx: &Cx<'_>) -> ClientOptions {
        ClientOptions {
            retry: RetryPolicy::new(DISCOVERY_RETRIES),
            tls: TlsPolicy::Verify,
            logger: cx.logger.clone(),
            budget: Budget::default(),
            cancel: cx.cancel.clone(),
        }
    }

    fn key(&self, cx: &Cx<'_>) -> Result<ServiceKey, ConnectError> {
        if self.plan.service_account == SecretRef::Ask {
            return Err(ConnectError::ServiceAccount(
                PlanValueError::ServiceAccountAsk.to_string().into(),
            ));
        }
        let json = cx.secret(SecretSlot::ServiceAccountKey, &self.plan.service_account)?;
        let identity: KeyIdentity = serde_json::from_slice(json.expose().as_bytes())
            .map_err(|error| key_error(KeyFileError::Json(error)))?;
        Ok(ServiceKey {
            json,
            client_email: identity.client_email,
        })
    }

    fn grant(
        &self,
        key: &ServiceKey,
        subject: &str,
        scope: &str,
        cx: &Cx<'_>,
    ) -> Result<TokenSource, ConnectError> {
        let json = key.json.expose().as_bytes();
        let token_url = self.endpoints.token.as_ref();
        cx.tokens.source(
            TokenKey::new(
                token_url,
                &key.client_email,
                scope,
                Some(subject),
                CredentialDigest::key_file(json),
            ),
            cx.cancel,
            || {
                let account = ServiceAccount::from_json(json).map_err(key_error)?;
                Ok(Grant::GoogleJwt {
                    account: Arc::new(account.with_token_url(token_url)),
                    subject: subject.into(),
                    scope: scope.into(),
                })
            },
        )
    }

    fn token(
        &self,
        key: &ServiceKey,
        subject: &str,
        scope: &str,
        cx: &Cx<'_>,
    ) -> Result<TokenSource, ConnectError> {
        cx.cancel.check()?;
        let token = self.grant(key, subject, scope, cx)?;
        token.prepare().map_err(token_error)?;
        Ok(token)
    }

    fn session(&self, key: &ServiceKey, cx: &Cx<'_>) -> Result<Session, ConnectError> {
        let options = Source::options(cx);
        let admin = self.plan.admin.as_str();
        let token = self.token(key, admin, DIRECTORY_SCOPES, cx)?;
        let settings = self.grant(key, admin, GROUPS_SETTINGS_SCOPE, cx)?;
        let groups_settings = match settings.prepare() {
            Ok(()) => Some(rest(
                &self.endpoints.groups_settings,
                GROUPS_SETTINGS_PROTO,
                settings,
                &options,
            )?),
            Err(OAuthError(text, OAuthFailure::Refused)) => {
                cx.logger.warn(format_args!(
                    "Group settings are not read, each group is reported as a loss: {text}"
                ));
                None
            }
            Err(error) => return Err(token_error(error)),
        };
        Ok(Session {
            directory: rest(&self.endpoints.directory, DIRECTORY_PROTO, token, &options)?,
            groups_settings,
        })
    }

    fn verify_admin(&self, directory: &RestClient) -> Result<(), ConnectError> {
        let admin: AdminFlag = directory
            .get("users")
            .segment(self.plan.admin.as_str())
            .query("fields", ADMIN_FIELDS)
            .fetch()?;
        if admin.is_admin {
            return Ok(());
        }
        Err(ConnectError::Engine(Error::Usage(format!(
            "{} is not a super administrator; a delegated admin sees only part of the directory",
            self.plan.admin
        ))))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let key = self.key(cx)?;
        let session = self.session(&key, cx)?;
        let discovery = match self
            .verify_admin(&session.directory)
            .and_then(|()| session.verify_groups_settings())
        {
            Ok(()) => Access::Yes(Method::GoogleDirectory),
            Err(ConnectError::Rest(error))
                if !matches!(error, RestError::Cancelled) && !error.is_unreachable() =>
            {
                Access::failed(error)
            }
            Err(error @ ConnectError::Engine(Error::Usage(_))) => Access::failed(error),
            Err(error) => return Err(error),
        };
        let mail = self.probe_mail(&key, cx)?;
        let groupware = self.probe_grant(&key, GROUPWARE_SCOPES, Method::RestApi, cx)?;
        Ok(Capabilities {
            surfaces: Surfaces {
                mail,
                sieve: Access::No(Reason::NotProvided),
                calendars: groupware.clone(),
                contacts: groupware,
                files: Access::No(Reason::NotProvided),
                settings: Access::Untested,
                hashes: Access::No(Reason::NotProvided),
                dkim: Access::No(Reason::NotProvided),
                discovery,
            },
            settings_carrier: SettingsCarrier::Separate,
            pacing: Pacing::DailyBytes(DAILY_IMAP_BYTES),
            host_connections: None,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        let session = self.session(&self.key(cx)?, cx)?;
        let client = &session.directory;
        self.verify_admin(client)?;
        let customer = || client.get("customer").segment(CUSTOMER);
        let mut directory = Directory {
            domains: collect::<GoogleDomain>(EmptyList::Impossible("domains"), || {
                customer().segment("domains")
            })?,
            domain_aliases: collect::<GoogleDomainAlias>(EmptyList::Omitted, || {
                customer().segment("domainaliases")
            })?,
            users: collect::<GoogleUser>(EmptyList::Impossible("users"), || {
                client
                    .get("users")
                    .query("customer", CUSTOMER)
                    .query("maxResults", USER_PAGE)
                    .query("projection", "basic")
                    .query("fields", USER_FIELDS)
            })?,
            resources: collect::<GoogleResource>(EmptyList::Omitted, || {
                customer()
                    .segment("resources")
                    .segment("calendars")
                    .query("maxResults", RESOURCE_PAGE)
                    .query("fields", RESOURCE_FIELDS)
            })?,
            ..Directory::default()
        };
        let groups = collect::<GoogleGroup>(EmptyList::Omitted, || {
            client
                .get("groups")
                .query("customer", CUSTOMER)
                .query("maxResults", GROUP_PAGE)
                .query("fields", GROUP_FIELDS)
        })?;
        directory.groups.reserve(groups.len());
        for group in groups {
            let members = collect::<GoogleMember>(EmptyList::Omitted, || {
                client
                    .get("groups")
                    .segment(&group.id)
                    .segment("members")
                    .query("maxResults", GROUP_PAGE)
                    .query("fields", MEMBER_FIELDS)
            });
            let settings = members.and_then(|members| {
                let Some(groups_settings) = &session.groups_settings else {
                    return Ok((None, members));
                };
                groups_settings
                    .get("")
                    .segment(&group.email)
                    .query("alt", "json")
                    .query("fields", SETTINGS_FIELDS)
                    .fetch::<Answer<AskedSettings>>()
                    .map(|Answer(AskedSettings(settings))| (Some(settings), members))
                    .map_err(ConnectError::from)
            });
            match settings {
                Ok((settings, members)) => directory.groups.push((group, settings, members)),
                Err(ConnectError::Rest(RestError::NotFound { .. })) => {
                    directory.vanished.push(group.email);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(directory.inventory())
    }
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<Vec<T>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

fn collect<'a, T: DeserializeOwned>(
    empty: EmptyList,
    call: impl Fn() -> Call<'a>,
) -> Result<Vec<T>, ConnectError> {
    let mut out = Vec::new();
    let mut token: Option<Box<str>> = None;
    for _ in 0..MAX_PAGES {
        let Answer(page): Answer<Page<T>> = match &token {
            Some(token) => call().query("pageToken", token).fetch()?,
            None => call().fetch()?,
        };
        if let (None, None, EmptyList::Impossible(list)) = (&token, &page.entries, empty) {
            return Err(ConnectError::Engine(Error::Partial(format!(
                "malformed: Google Directory omitted the {list} list, which is never empty"
            ))));
        }
        out.extend(page.entries.into_iter().flatten());
        match page.next {
            Some(next) if !next.is_empty() => token = Some(next),
            _ => return Ok(out),
        }
    }
    Err(ConnectError::Engine(Error::Connection(format!(
        "Google Directory returned more than {MAX_PAGES} pages for one list"
    ))))
}

fn rest(
    base: &str,
    proto: &'static str,
    token: TokenSource,
    options: &ClientOptions,
) -> Result<RestClient, ConnectError> {
    let url = Url::parse(base).map_err(|_| RestError::Url(base.into()))?;
    Ok(RestClient::new(
        &url,
        RestAuth::bearer(token),
        options.clone(),
        RestProfile {
            proto,
            max_body: MAX_BODY,
        },
    )?)
}

fn key_error(error: KeyFileError) -> ConnectError {
    ConnectError::ServiceAccount(
        match error {
            KeyFileError::Json(error) => format!(
                "the service account key is not a Google JSON key file ({:?} error at line {} column {})",
                error.classify(),
                error.line(),
                error.column()
            ),
            error => error.to_string(),
        }
        .into(),
    )
}

fn token_error(error: OAuthError) -> ConnectError {
    match error.1 {
        OAuthFailure::Cancelled => ConnectError::Engine(Error::Cancelled),
        OAuthFailure::Refused | OAuthFailure::Transient { .. } => {
            ConnectError::Engine(Error::Connection(error.0))
        }
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/connect/src/google/tests.rs"]
mod tests;
