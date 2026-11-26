/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::fmt::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use memchr::memmem;
use serde::{Deserialize, Serialize};
use smallvec::{SmallVec, smallvec};
use url::Url;
use vandelay_engine::archive::sources::SourceChange;
use vandelay_engine::dav::client::DavClient;
use vandelay_engine::dav::discover::DavPrincipal;
use vandelay_engine::dav::error::DavError;
use vandelay_engine::dav::xml::Propfind;
use vandelay_engine::error::Error;
use vandelay_engine::import::dav::{DavImport, DavKindArg};
use vandelay_engine::net::auth::Auth;
use vandelay_engine::net::budget::{BudgetKey, BudgetLimits};
use vandelay_engine::net::http::{LoggedUrl, TlsPolicy};
use vandelay_engine::net::retry::RetryPolicy;
use vandelay_engine::rules::RawRules;
use vandelay_stalwart::provision::desired::{DomainName, EmailAddress};
use zeroize::Zeroizing;

pub mod api;
pub mod store;

pub use store::MiabError;

use crate::dovecot::inventory::{Directory, Forward};
use crate::dovecot::opendkim;
use crate::error::ConnectError;
use crate::host::{Absence, HostAccess, HostCommand, HostError, SqlEngine};
use crate::mail::{Login, MailAccess};
use crate::model::{
    Access, AccessCheck, AccountAccess, Capabilities, Carrier, Configured, Credential, Cx, DkimKey,
    Inventory, Loss, Method, Pacing, Principal, PrincipalKind, Reason, Settings, SettingsCarrier,
    SettingsRows, Surfaces,
};
use crate::plan::{
    Cleartext, HostAccessPlan, MasterUser, PlanSecrets, SecretRef, SecretSlot, TlsTrust,
};
use crate::rest::{RestAuth, RestClient, RestError, RestProfile};
use api::{DkimReach, Listing};
use store::{
    DKIM_KEY, DKIM_SELECTOR, HASH_QUERY, Hashes, NEXTCLOUD_DB, NEXTCLOUD_QUERY, NextcloudAccount,
    NextcloudUsers, USERS_DB,
};

pub const DEFAULT_STORAGE_ROOT: &str = "/home/user-data";
const ADMIN_PATH: &str = "admin";
const PROTO: &str = "mail-in-a-box";
const MAX_BODY: u64 = 64 << 20;
const RETRIES: u32 = 3;
const SIEVE_PORT: u16 = 4190;
const FORWARDING_NAME: &str = "Mail-in-a-Box forwarding";
const FORMAT: &str = "format";
const JSON: &str = "json";
const UNAUTHORIZED: u16 = 401;
const TOTP_TOKEN: &[u8] = b"-totp-token";
const TWO_FACTOR: &str = "belongs to an administrator with two-factor authentication on, and vandelay cannot send its code; use an administrator without two-factor authentication";
const HOST_ACCESS_HINT: &str = "reading the Mail-in-a-Box password hashes through host access failed; fix host access (sqlite3 and the storage root on the box), or remove source.host from the plan to migrate without hashes (accounts get temporary passwords) and without the DKIM key";
const NEXTCLOUD_FIELD: &str = "nextcloud.url";
const NEXTCLOUD_PATH: &str = "cloud/remote.php/dav/";
const NEXTCLOUD_NEEDS_HOST: &str = "Nextcloud calendars, contacts and files are not migrated: listing the Nextcloud accounts needs host access (source.host)";
const HTTPS: &str = "https";
const DAV_CONNECTIONS: usize = 4;
const MULTIGET_BATCH: usize = 50;
const NEXTCLOUD_HOMES: [(DavKindArg, &[&str], &[&str]); 3] = [
    (DavKindArg::Caldav, &["calendars"], &["contact_birthdays"]),
    (
        DavKindArg::Carddav,
        &["addressbooks", "users"],
        &["z-app-generated--contactsinteraction--recent"],
    ),
    (DavKindArg::Webdav, &["files"], &[]),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NextcloudPlan {
    pub url: Option<Url>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub url: Url,
    pub admin: EmailAddress,
    pub admin_password: SecretRef,
    pub master: MasterUser,
    pub host: Option<HostAccessPlan>,
    pub imap: Option<Url>,
    pub sieve: Option<Url>,
    pub nextcloud: Option<NextcloudPlan>,
    pub storage_root: Option<PathBuf>,
    #[serde(default)]
    pub cleartext: Cleartext,
    #[serde(default, skip_serializing_if = "TlsTrust::is_verify")]
    pub tls: TlsTrust,
}

impl Plan {
    pub fn secrets(&self) -> PlanSecrets<'_> {
        smallvec![
            (
                SecretSlot::AccountPassword(&self.admin),
                &self.admin_password
            ),
            (SecretSlot::MasterPassword, &self.master.password),
        ]
    }

    pub fn tls_policy(&self) -> TlsPolicy {
        self.tls.policy(&self.url)
    }

    pub fn host(&self) -> Option<&HostAccessPlan> {
        self.host.as_ref()
    }

    pub fn resolve_paths(&mut self, project_root: &Path) {
        self.admin_password.resolve_paths(project_root);
        self.master.resolve_paths(project_root);
        if let Some(host) = &mut self.host {
            host.resolve_paths(project_root);
        }
    }

    pub fn storage_root(&self) -> &Path {
        self.storage_root
            .as_deref()
            .unwrap_or(Path::new(DEFAULT_STORAGE_ROOT))
    }

    pub fn imap_url(&self) -> Result<Url, ConnectError> {
        self.endpoint("imap", self.imap.as_ref(), "imaps", None)
    }

    pub fn sieve_url(&self) -> Result<Url, ConnectError> {
        self.endpoint("sieve", self.sieve.as_ref(), "sieve", Some(SIEVE_PORT))
    }

    pub fn api_url(&self) -> Url {
        let mut url = self.url.clone();
        let mut path = String::with_capacity(url.path().len() + 1 + ADMIN_PATH.len());
        path.push_str(url.path().trim_end_matches('/'));
        path.push('/');
        path.push_str(ADMIN_PATH);
        url.set_path(&path);
        url.set_query(None);
        url.set_fragment(None);
        url
    }

    fn endpoint(
        &self,
        field: &'static str,
        explicit: Option<&Url>,
        scheme: &str,
        port: Option<u16>,
    ) -> Result<Url, ConnectError> {
        if let Some(url) = explicit {
            return Ok(url.clone());
        }
        let refused = || ConnectError::SourceUrl {
            field,
            url: self.url.as_str().into(),
        };
        let host = self.url.host_str().ok_or_else(refused)?;
        let mut text = String::with_capacity(scheme.len() + host.len() + 9);
        text.push_str(scheme);
        text.push_str("://");
        text.push_str(host);
        if let Some(port) = port {
            let _ = write!(text, ":{port}");
        }
        Url::parse(&text).map_err(|_| refused())
    }

    pub fn nextcloud_url(&self) -> Result<Option<Url>, ConnectError> {
        let Some(nextcloud) = &self.nextcloud else {
            return Ok(None);
        };
        let mut url = match &nextcloud.url {
            Some(url) => url.clone(),
            None => {
                let mut url = self.url.clone();
                let mut path = String::with_capacity(url.path().len() + 1 + NEXTCLOUD_PATH.len());
                path.push_str(url.path().trim_end_matches('/'));
                path.push('/');
                path.push_str(NEXTCLOUD_PATH);
                url.set_path(&path);
                url.set_query(None);
                url.set_fragment(None);
                url
            }
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err(ConnectError::UrlCredentials(NEXTCLOUD_FIELD));
        }
        if url.scheme() != HTTPS
            || url.host_str() != self.url.host_str()
            || url.port_or_known_default() != self.url.port_or_known_default()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(ConnectError::SourceUrl {
                field: NEXTCLOUD_FIELD,
                url: url.as_str().into(),
            });
        }
        if !url.path().ends_with('/') {
            let mut path = String::with_capacity(url.path().len() + 1);
            path.push_str(url.path());
            path.push('/');
            url.set_path(&path);
        }
        Ok(Some(url))
    }
}

fn nextcloud_home(base: &Url, segments: &[&str], uid: &str) -> Result<Url, ConnectError> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|()| ConnectError::SourceUrl {
            field: NEXTCLOUD_FIELD,
            url: base.as_str().into(),
        })?
        .pop_if_empty()
        .extend(segments)
        .push(uid)
        .push("");
    Ok(url)
}

struct NextcloudRefusal<'a> {
    base: &'a Url,
    error: DavError,
}

impl fmt::Display for NextcloudRefusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.error {
            DavError::Refused(target) => write!(
                f,
                "the master password was withheld from the sign-in check ({target})"
            ),
            error => write!(
                f,
                "Nextcloud did not accept the master password, or redirected the sign-in off {} ({error})",
                LoggedUrl(self.base.as_str())
            ),
        }
    }
}

struct Snapshot {
    directory: Directory,
    hashes: Option<Hashes>,
    dkim_absence: Option<Absence>,
}

impl Snapshot {
    fn is_user(&self, address: &EmailAddress) -> bool {
        Principal::find(&self.directory.inventory.principals, address)
            .is_some_and(|principal| principal.kind == PrincipalKind::User)
    }
}

pub struct Source {
    plan: Plan,
    imap: Url,
    sieve: Url,
    nextcloud: Option<Url>,
    api: RestClient,
    listing: OnceLock<Listing>,
    snapshot: OnceLock<Snapshot>,
    nextcloud_users: OnceLock<NextcloudUsers>,
    dkim: OnceLock<DkimKey>,
}

impl Source {
    pub fn from_plan(plan: &Plan, cx: &Cx<'_>) -> Result<Source, ConnectError> {
        let password = cx.secret(
            SecretSlot::AccountPassword(&plan.admin),
            &plan.admin_password,
        )?;
        if password.expose().trim().is_empty() {
            return Err(ConnectError::Secret(
                "the Mail-in-a-Box admin password is empty".into(),
            ));
        }
        let api = RestClient::new(
            &plan.api_url(),
            RestAuth::basic(plan.admin.as_str(), &password)?,
            cx.client_options(RetryPolicy::new(RETRIES)),
            RestProfile {
                proto: PROTO,
                max_body: MAX_BODY,
            },
        )?;
        let source = Source {
            imap: plan.imap_url()?,
            sieve: plan.sieve_url()?,
            nextcloud: plan.nextcloud_url()?,
            plan: plan.clone(),
            api,
            listing: OnceLock::new(),
            snapshot: OnceLock::new(),
            nextcloud_users: OnceLock::new(),
            dkim: OnceLock::new(),
        };
        source.mail().validate()?;
        Ok(source)
    }

    pub fn sieve_url(&self) -> &Url {
        &self.sieve
    }

    fn mail(&self) -> MailAccess<'_> {
        MailAccess {
            imap: &self.imap,
            sieve: Some(&self.sieve),
            master: Some(&self.plan.master),
            cleartext: self.plan.cleartext,
            host_connections: None,
        }
    }

    fn login<'a>(&'a self, account: &'a Principal) -> Result<Login<'a>, ConnectError> {
        Login::choose(Some(&self.plan.master), None, &account.address)
    }

    fn listing(&self) -> Result<&Listing, ConnectError> {
        if let Some(listing) = self.listing.get() {
            return Ok(listing);
        }
        let users = self
            .api
            .get(api::USERS)
            .query(FORMAT, JSON)
            .accept(UNAUTHORIZED)
            .send()?;
        if users.status() == UNAUTHORIZED {
            return Err(if memmem::find(users.body(), TOTP_TOKEN).is_some() {
                RestError::Credential(TWO_FACTOR)
            } else {
                RestError::Unauthorized {
                    request: users.label(),
                    status: UNAUTHORIZED,
                }
            }
            .into());
        }
        let users = users.json()?;
        let aliases = self.api.get(api::ALIASES).query(FORMAT, JSON).fetch()?;
        let domains = self.api.get(api::DOMAINS).send()?;
        let listing = Listing::parse(users, aliases, domains.body());
        Ok(self.listing.get_or_init(|| listing))
    }

    fn hashes(&self, host: &HostAccess, cx: &Cx<'_>) -> Result<Hashes, ConnectError> {
        let database = self.plan.storage_root().join(USERS_DB);
        let database = database
            .to_str()
            .ok_or_else(|| HostError::NonUtf8Path(database.clone()))?;
        let output = Zeroizing::new(host.run(
            &HostCommand::Sql {
                engine: SqlEngine::Sqlite,
                database,
                query: HASH_QUERY,
            },
            cx.cancel,
        )?);
        Ok(Hashes::parse(&output)?)
    }

    fn snapshot(&self, cx: &Cx<'_>) -> Result<&Snapshot, ConnectError> {
        if let Some(snapshot) = self.snapshot.get() {
            return Ok(snapshot);
        }
        let listing = self.listing()?;
        let key = self.plan.storage_root().join(DKIM_KEY);
        let (hashes, reach) = match cx.host {
            Some(host) => {
                let hashes = self.hashes(host, cx);
                if hashes.is_err() {
                    cx.logger.warn(format_args!("{HOST_ACCESS_HINT}"));
                }
                let hashes = hashes?;
                let reach = match host.read_key(&key, cx.cancel)? {
                    Ok(pem) => match opendkim::private_key(&pem) {
                        Ok(_) => DkimReach::Readable,
                        Err(error) => DkimReach::Unusable(&key, error),
                    },
                    Err(absence) => DkimReach::Absent(&key, absence),
                };
                (Some(hashes), reach)
            }
            None => (None, DkimReach::NoHost),
        };
        let dkim_absence = match &reach {
            DkimReach::Absent(_, absence) => Some(*absence),
            DkimReach::NoHost | DkimReach::Readable | DkimReach::Unusable(..) => None,
        };
        let directory = listing.directory(hashes.as_ref(), reach);
        Ok(self.snapshot.get_or_init(|| Snapshot {
            directory,
            hashes,
            dkim_absence,
        }))
    }

    pub fn probe(&self, cx: &Cx<'_>) -> Result<Capabilities, ConnectError> {
        let discovery = match self.listing() {
            Ok(_) => Access::Yes(Method::RestApi),
            Err(ConnectError::Rest(error))
                if !error.is_auth_failed() && !matches!(error, RestError::Cancelled) =>
            {
                Access::failed(error)
            }
            Err(error) => return Err(error),
        };
        let host = match cx.host {
            Some(_) => Access::Untested,
            None => Access::No(Reason::NeedsHostAccess),
        };
        let nextcloud = match (&self.nextcloud, cx.host) {
            (None, _) => Access::No(Reason::NotConfigured),
            (Some(_), None) => Access::No(Reason::NeedsHostAccess),
            (Some(_), Some(_)) => Access::Untested,
        };
        let mail = self.mail();
        Ok(Capabilities {
            surfaces: Surfaces {
                mail: mail.probe_imap(cx),
                sieve: Access::Untested,
                calendars: nextcloud.clone(),
                contacts: nextcloud.clone(),
                files: nextcloud,
                settings: discovery.clone(),
                hashes: host.clone(),
                dkim: host,
                discovery,
            },
            settings_carrier: SettingsCarrier::Mixed {
                vacation: Carrier::Sieve,
                forwarding: Carrier::Api,
            },
            pacing: Pacing::Unlimited,
            host_connections: mail.host_connections,
        })
    }

    pub fn inventory(&self, cx: &Cx<'_>) -> Result<Inventory, ConnectError> {
        Ok(self.snapshot(cx)?.directory.inventory.clone())
    }

    pub fn access(&self, account: &Principal, cx: &Cx<'_>) -> Result<AccountAccess, ConnectError> {
        let mut access = AccountAccess {
            imports: self
                .mail()
                .imports(self.login(account)?, account.address.as_str(), cx)?,
            losses: Vec::new(),
        };
        if let Some(base) = &self.nextcloud {
            self.nextcloud_access(base, account, cx, &mut access)?;
        }
        Ok(access)
    }

    fn nextcloud_users(
        &self,
        host: &HostAccess,
        cx: &Cx<'_>,
    ) -> Result<&NextcloudUsers, ConnectError> {
        if let Some(users) = self.nextcloud_users.get() {
            return Ok(users);
        }
        let database = self.plan.storage_root().join(NEXTCLOUD_DB);
        let database = database
            .to_str()
            .ok_or_else(|| HostError::NonUtf8Path(database.clone()))?;
        let output = host.run(
            &HostCommand::Sql {
                engine: SqlEngine::Sqlite,
                database,
                query: NEXTCLOUD_QUERY,
            },
            cx.cancel,
        )?;
        let users = NextcloudUsers::parse(&output)?;
        Ok(self.nextcloud_users.get_or_init(|| users))
    }

    fn nextcloud_access(
        &self,
        base: &Url,
        account: &Principal,
        cx: &Cx<'_>,
        access: &mut AccountAccess,
    ) -> Result<(), ConnectError> {
        let Some(host) = cx.host else {
            access
                .losses
                .push(Loss::item(format_args!("{NEXTCLOUD_NEEDS_HOST}")));
            return Ok(());
        };
        let address = account.address.as_str();
        let users = match self.nextcloud_users(host, cx) {
            Ok(users) => users,
            Err(error) if !error.is_cancelled() => {
                access.losses.push(Loss::item(format_args!(
                    "Nextcloud calendars, contacts and files of {address} are not migrated: the Nextcloud accounts could not be listed ({error}); fix host access or remove nextcloud from the plan"
                )));
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        match users.account(&account.address) {
            NextcloudAccount::Absent => return Ok(()),
            NextcloudAccount::Exact => {}
            NextcloudAccount::CaseDiffers(uid) => {
                access.losses.push(Loss::item(format_args!(
                    "Nextcloud calendars, contacts and files of {address} are not migrated: its Nextcloud account is named {uid}, which differs in case, and signing in under another name would create a new Nextcloud account"
                )));
                return Ok(());
            }
        }
        let auth = match self.nextcloud_sign_in(base, address, cx)? {
            Ok(auth) => auth,
            Err(error) => {
                access.losses.push(Loss::item(format_args!(
                    "Nextcloud calendars, contacts and files of {address} are not migrated: {}",
                    NextcloudRefusal { base, error }
                )));
                return Ok(());
            }
        };
        let (Some(origin), Some(port)) = (base.host_str(), base.port_or_known_default()) else {
            return Err(ConnectError::SourceUrl {
                field: NEXTCLOUD_FIELD,
                url: base.as_str().into(),
            });
        };
        let budgets: SmallVec<[(BudgetKey, BudgetLimits); 2]> = smallvec![(
            BudgetKey::origin(base.scheme(), origin, port),
            BudgetLimits::default(),
        )];
        for (kind, segments, skip) in NEXTCLOUD_HOMES {
            access.imports.push(Configured {
                import: DavImport {
                    kind,
                    url: nextcloud_home(base, segments, address)?.into(),
                    auth: auth.clone(),
                    allow_cleartext: false,
                    dav_connections: DAV_CONNECTIONS,
                    multiget_batch: MULTIGET_BATCH,
                    source_change: SourceChange::Reject,
                    skip,
                    principal: DavPrincipal::Discover,
                }
                .into(),
                budgets: budgets.clone(),
            });
        }
        Ok(())
    }

    fn nextcloud_sign_in(
        &self,
        base: &Url,
        user: &str,
        cx: &Cx<'_>,
    ) -> Result<Result<Auth, DavError>, ConnectError> {
        let password = cx.secret(SecretSlot::MasterPassword, &self.plan.master.password)?;
        let auth = Auth::Basic {
            user: user.to_owned(),
            password: password.expose().to_owned(),
        };
        let client = DavClient::new(auth.clone(), cx.client_options(RetryPolicy::new(RETRIES)));
        match client.propfind(base.as_str(), 0, Propfind::CurrentUserPrincipal.body()) {
            Ok(_) => Ok(Ok(auth)),
            Err(error @ (DavError::Auth(_) | DavError::Refused(_))) => Ok(Err(error)),
            Err(error) => Err(Error::from(error).into()),
        }
    }

    pub fn check_access(
        &self,
        account: &Principal,
        cx: &Cx<'_>,
    ) -> Result<AccessCheck, ConnectError> {
        self.check_nextcloud(account, cx)?;
        self.mail()
            .check(self.login(account)?, account.address.as_str(), cx)
    }

    fn check_nextcloud(&self, account: &Principal, cx: &Cx<'_>) -> Result<(), ConnectError> {
        let (Some(base), Some(host)) = (&self.nextcloud, cx.host) else {
            return Ok(());
        };
        let users = match self.nextcloud_users(host, cx) {
            Ok(users) => users,
            Err(error) if !error.is_cancelled() => return Ok(()),
            Err(error) => return Err(error),
        };
        let user = match users.account(&account.address) {
            NextcloudAccount::Exact => Some(account.address.as_str()),
            NextcloudAccount::Absent | NextcloudAccount::CaseDiffers(_) => {
                let snapshot = self.snapshot(cx)?;
                users.addresses().find(|uid| {
                    EmailAddress::parse(uid).is_ok_and(|address| snapshot.is_user(&address))
                })
            }
        };
        let Some(user) = user else {
            return Ok(());
        };
        match self.nextcloud_sign_in(base, user, cx)? {
            Ok(_) => Ok(()),
            Err(error) => Err(MiabError::NextcloudRefused {
                user: user.into(),
                reason: NextcloudRefusal { base, error }.to_string().into(),
            }
            .into()),
        }
    }

    pub fn credential(&self, account: &Principal, cx: &Cx<'_>) -> Result<Credential, ConnectError> {
        let snapshot = self.snapshot(cx)?;
        if !snapshot.is_user(&account.address) {
            return Err(ConnectError::UnknownAccount(
                account.address.as_str().into(),
            ));
        }
        Ok(snapshot
            .hashes
            .as_ref()
            .and_then(|hashes| hashes.get(&account.address))
            .map_or(Credential::None, |hash| Credential::Hash(hash.clone())))
    }

    pub fn settings(&self, account: &Principal, cx: &Cx<'_>) -> Result<Settings, ConnectError> {
        let snapshot = self.snapshot(cx)?;
        let forwards = Forward::of(&snapshot.directory.forwards, &account.address);
        let user = snapshot.is_user(&account.address);
        let mut losses = Vec::new();
        let forwarding = match forwards {
            [forward] if user => forward.rules(FORWARDING_NAME, &mut losses),
            _ => {
                losses.extend(forwards.iter().map(Forward::loss));
                Vec::new()
            }
        };
        Ok(Settings {
            rows: user.then(|| SettingsRows {
                url: self.imap.as_str().into(),
                identities: None,
                vacation: None,
                rules: Some(RawRules::Empty),
                forwarding: Some(forwarding),
                sieve: None,
            }),
            losses,
        })
    }

    pub fn dkim(&self, domain: &DomainName, cx: &Cx<'_>) -> Result<Option<DkimKey>, ConnectError> {
        let Some(host) = cx.host else {
            return Ok(None);
        };
        let snapshot = self.snapshot(cx)?;
        let domains = &snapshot.directory.inventory.domains;
        let Some(entry) = domains
            .binary_search_by(|entry| entry.name.cmp(domain))
            .ok()
            .and_then(|index| domains.get(index))
        else {
            return Ok(None);
        };
        if entry.dkim_selectors.is_empty() {
            if let Some(absence) = snapshot.dkim_absence {
                let path = self.plan.storage_root().join(DKIM_KEY);
                absence.warn_dkim(cx.logger, domain, &path);
            }
            return Ok(None);
        }
        if let Some(key) = self.dkim.get() {
            return Ok(Some(key.clone()));
        }
        let path = self.plan.storage_root().join(DKIM_KEY);
        let pem = match host.read_key(&path, cx.cancel)? {
            Ok(pem) => pem,
            Err(absence) => {
                absence.warn_dkim(cx.logger, domain, &path);
                return Ok(None);
            }
        };
        let (algorithm, private_key) =
            opendkim::private_key(&pem).map_err(|error| ConnectError::Opendkim { path, error })?;
        Ok(Some(
            self.dkim
                .get_or_init(|| DkimKey {
                    selector: DKIM_SELECTOR.into(),
                    algorithm,
                    private_key,
                })
                .clone(),
        ))
    }
}
